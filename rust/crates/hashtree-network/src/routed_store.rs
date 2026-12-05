//! Normal `Store` facade for application-owned writes and routed reads.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hashtree_core::store::{slice_blob_range, StoreStats};
use hashtree_core::{Hash, Store, StoreError};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::BlobRouter;

const MAX_ROUTED_BATCH_CONCURRENCY: usize = 16;

type InFlightOutcome = Result<Option<Arc<Vec<u8>>>, String>;
type InFlightMap = Mutex<HashMap<Hash, watch::Receiver<Option<InFlightOutcome>>>>;

struct InFlightGuard {
    map: Arc<InFlightMap>,
    hash: Hash,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.hash);
        }
    }
}

/// A store whose reads use one hash-verifying [`BlobRouter`] while every
/// mutation remains explicitly owned by the application's primary store.
///
/// The primary store should normally also be a route and cache configured on
/// the router. This adapter never discovers a write destination and does not
/// route writes.
pub struct RoutedStore<S: Store + ?Sized> {
    primary: Arc<S>,
    router: Arc<BlobRouter>,
    in_flight: Arc<InFlightMap>,
}

impl<S: Store + ?Sized> RoutedStore<S> {
    pub fn new(primary: Arc<S>, router: Arc<BlobRouter>) -> Self {
        Self {
            primary,
            router,
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn primary(&self) -> &Arc<S> {
        &self.primary
    }

    pub fn router(&self) -> &Arc<BlobRouter> {
        &self.router
    }

    async fn get_routed_coalesced(&self, hash: Hash) -> Result<Option<Arc<Vec<u8>>>, StoreError> {
        fetch_routed_coalesced(&self.in_flight, &self.router, hash).await
    }
}

async fn fetch_routed_coalesced(
    in_flight: &Arc<InFlightMap>,
    router: &Arc<BlobRouter>,
    hash: Hash,
) -> Result<Option<Arc<Vec<u8>>>, StoreError> {
    enum Role {
        Leader(watch::Sender<Option<InFlightOutcome>>),
        Waiter(watch::Receiver<Option<InFlightOutcome>>),
    }

    let role = {
        let mut map = in_flight.lock().unwrap();
        if let Some(rx) = map.get(&hash) {
            Role::Waiter(rx.clone())
        } else {
            let (tx, rx) = watch::channel(None);
            map.insert(hash, rx);
            Role::Leader(tx)
        }
    };

    match role {
        Role::Leader(tx) => {
            let _guard = InFlightGuard {
                map: Arc::clone(in_flight),
                hash,
            };
            let shared: InFlightOutcome = match router.get(&hash, None).await {
                Ok(Some(bytes)) => Ok(Some(Arc::new(bytes))),
                Ok(None) => Ok(None),
                Err(err) => Err(err.to_string()),
            };
            let _ = tx.send(Some(shared.clone()));
            shared.map_err(StoreError::Other)
        }
        Role::Waiter(mut rx) => {
            let waited = match rx.wait_for(|v| v.is_some()).await {
                Ok(guard) => guard.as_ref().cloned(),
                Err(_) => None,
            };
            match waited {
                Some(outcome) => outcome.map_err(StoreError::Other),
                None => router.get(&hash, None).await.map(|opt| opt.map(Arc::new)),
            }
        }
    }
}

#[async_trait]
impl<S: Store + ?Sized + 'static> Store for RoutedStore<S> {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.primary.put(hash, data).await
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.primary.put_many(items).await
    }

    async fn put_many_optimistic(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.primary.put_many_optimistic(items).await
    }

    async fn flush_pending(&self) -> Result<usize, StoreError> {
        self.primary.flush_pending().await
    }

    async fn flush_pending_if_needed(&self) -> Result<usize, StoreError> {
        self.primary.flush_pending_if_needed().await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(data) = self.primary.get(hash).await? {
            return Ok(Some(data));
        }
        Ok(self
            .get_routed_coalesced(*hash)
            .await?
            .map(|shared| Arc::try_unwrap(shared).unwrap_or_else(|arc| (*arc).clone())))
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = self.primary.get_many(hashes).await?;
        let mut missing_by_hash: HashMap<Hash, Vec<usize>> = HashMap::new();
        for (idx, (hash, slot)) in hashes.iter().zip(&results).enumerate() {
            if slot.is_none() {
                missing_by_hash.entry(*hash).or_default().push(idx);
            }
        }
        if missing_by_hash.is_empty() {
            return Ok(results);
        }

        let unique_missing: Vec<Hash> = missing_by_hash.keys().copied().collect();
        let mut iter = unique_missing.into_iter();
        let mut join_set: JoinSet<(Hash, Result<Option<Arc<Vec<u8>>>, StoreError>)> =
            JoinSet::new();

        let spawn_one = |join_set: &mut JoinSet<_>, hash: Hash| {
            let in_flight = Arc::clone(&self.in_flight);
            let router = Arc::clone(&self.router);
            join_set.spawn(async move {
                let outcome = fetch_routed_coalesced(&in_flight, &router, hash).await;
                (hash, outcome)
            });
        };

        for _ in 0..MAX_ROUTED_BATCH_CONCURRENCY {
            if let Some(hash) = iter.next() {
                spawn_one(&mut join_set, hash);
            } else {
                break;
            }
        }

        let mut fetched: HashMap<Hash, Arc<Vec<u8>>> = HashMap::new();
        while let Some(joined) = join_set.join_next().await {
            if let Some(next_hash) = iter.next() {
                spawn_one(&mut join_set, next_hash);
            }
            let (hash, outcome) = joined.map_err(|err| StoreError::Other(err.to_string()))?;
            if let Some(shared) = outcome? {
                fetched.insert(hash, shared);
            }
        }

        for (hash, indices) in missing_by_hash {
            if let Some(shared) = fetched.remove(&hash) {
                let mut idx_iter = indices.into_iter().peekable();
                while let Some(idx) = idx_iter.next() {
                    if idx_iter.peek().is_none() {
                        results[idx] =
                            Some(Arc::try_unwrap(shared).unwrap_or_else(|arc| (*arc).clone()));
                        break;
                    } else {
                        results[idx] = Some((*shared).clone());
                    }
                }
            }
        }

        Ok(results)
    }

    async fn get_range(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(data) = self.primary.get_range(hash, start, end_inclusive).await? {
            return Ok(Some(data));
        }
        let Some(shared) = self.get_routed_coalesced(*hash).await? else {
            return Ok(None);
        };
        Ok(Some(slice_blob_range(&shared, start, end_inclusive)?))
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        if let Some(size) = self.primary.blob_size(hash).await? {
            return Ok(Some(size));
        }
        Ok(self
            .get_routed_coalesced(*hash)
            .await?
            .map(|shared| shared.len() as u64))
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        if self.primary.has(hash).await? {
            return Ok(true);
        }
        Ok(self.get_routed_coalesced(*hash).await?.is_some())
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        self.primary.has_committed_many(hashes).await
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.primary.delete(hash).await
    }

    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        let mut seen = HashSet::with_capacity(hashes.len());
        let unique: Vec<Hash> = hashes.into_iter().filter(|h| seen.insert(*h)).collect();
        self.primary.delete_many(unique).await
    }

    fn set_max_bytes(&self, max: u64) {
        self.primary.set_max_bytes(max);
    }

    fn max_bytes(&self) -> Option<u64> {
        self.primary.max_bytes()
    }

    async fn stats(&self) -> StoreStats {
        self.primary.stats().await
    }

    async fn evict_if_needed(&self) -> Result<u64, StoreError> {
        self.primary.evict_if_needed().await
    }

    async fn pin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.primary.pin(hash).await
    }

    async fn unpin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.primary.unpin(hash).await
    }

    fn pin_count(&self, hash: &Hash) -> u32 {
        self.primary.pin_count(hash)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::{BlobRouteEntry, BlobRouterConfig};
    use hashtree_core::{sha256, BlobReply, BlobRequest, BlobRoute, MemoryStore};

    struct DataRoute {
        data: Vec<u8>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl BlobRoute for DataRoute {
        async fn route(&self, _request: BlobRequest) -> Result<BlobReply, StoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(BlobReply::Data(self.data.clone()))
        }
    }

    fn router(route: Arc<dyn BlobRoute>, cache: Arc<MemoryStore>) -> Arc<BlobRouter> {
        Arc::new(
            BlobRouter::new(
                vec![BlobRouteEntry::new("remote", route)],
                Some(cache),
                BlobRouterConfig {
                    request_timeout: Duration::from_secs(1),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn reads_use_the_router_and_its_verified_primary_cache() {
        let data = b"routed store data".to_vec();
        let hash = sha256(&data);
        let primary = Arc::new(MemoryStore::new());
        let remote = Arc::new(DataRoute {
            data: data.clone(),
            calls: AtomicUsize::new(0),
        });
        let store = RoutedStore::new(primary.clone(), router(remote.clone(), primary.clone()));

        assert_eq!(store.get(&hash).await.unwrap(), Some(data.clone()));
        assert_eq!(primary.get(&hash).await.unwrap(), Some(data));
        assert_eq!(remote.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mutations_only_touch_the_explicit_primary_store() {
        let remote_data = b"remote".to_vec();
        let remote = Arc::new(DataRoute {
            data: remote_data.clone(),
            calls: AtomicUsize::new(0),
        });
        let primary = Arc::new(MemoryStore::new());
        let store = RoutedStore::new(primary.clone(), router(remote.clone(), primary.clone()));
        let local_data = b"local write".to_vec();
        let hash = sha256(&local_data);

        assert!(store.put(hash, local_data.clone()).await.unwrap());
        assert_eq!(primary.get(&hash).await.unwrap(), Some(local_data));
        store.pin(&hash).await.unwrap();
        assert_eq!(store.pin_count(&hash), 1);
        assert!(store.delete(&hash).await.unwrap());
        assert_eq!(remote.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[ignore = "benchmark for RoutedStore local hits, has(), and get_many()"]
    async fn bench_routed_store_hot_local_and_batch() {
        use hashtree_core::StoreBlobRoute;

        let primary = Arc::new(MemoryStore::new());
        let mut hashes = Vec::with_capacity(512);
        for i in 0..512usize {
            let mut data = vec![(i & 0xff) as u8; 16 * 1024];
            data[..8].copy_from_slice(&(i as u64).to_le_bytes());
            let hash = sha256(&data);
            primary.put(hash, data).await.unwrap();
            hashes.push(hash);
        }

        let remote_calls = Arc::new(AtomicUsize::new(0));
        struct SlowMissRoute(Arc<AtomicUsize>);
        #[async_trait]
        impl BlobRoute for SlowMissRoute {
            async fn route(&self, _request: BlobRequest) -> Result<BlobReply, StoreError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                Ok(BlobReply::NoResult)
            }
        }

        let router = Arc::new(
            BlobRouter::new(
                vec![
                    BlobRouteEntry::new("local", Arc::new(StoreBlobRoute::new(primary.clone()))),
                    BlobRouteEntry::new("remote", Arc::new(SlowMissRoute(remote_calls.clone()))),
                ],
                Some(primary.clone()),
                BlobRouterConfig {
                    request_timeout: Duration::from_secs(2),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let store = RoutedStore::new(primary.clone(), router);

        let t0 = std::time::Instant::now();
        for h in &hashes {
            assert!(store.get(h).await.unwrap().is_some());
        }
        let local_get_512_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let remote_probes_on_local = remote_calls.load(Ordering::SeqCst);

        let t1 = std::time::Instant::now();
        for h in &hashes {
            assert!(store.has(h).await.unwrap());
        }
        let local_has_512_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let t2 = std::time::Instant::now();
        let got = store.get_many(&hashes).await.unwrap();
        let local_get_many_512_ms = t2.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(got.len(), hashes.len());

        println!(
            "BENCH_ROUTED local_get_512_ms={local_get_512_ms:.2} local_has_512_ms={local_has_512_ms:.2} \
             local_get_many_512_ms={local_get_many_512_ms:.2} remote_probes_on_local={remote_probes_on_local}"
        );
    }
}
