use super::*;
use hashtree_core::{sha256, MemoryStore};
use hashtree_nostr::{stored_event_from_nostr_sdk_event, NostrEventStore, NostrEventStoreOptions};
use nostr::{EventBuilder, Keys, Kind, Timestamp};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

// Explicit diagnostic feature: cold admission requires a real Linux filesystem
// and a dedicated resource window, outside the ordinary parallel test suite.
#[cfg(all(feature = "lmdb", feature = "archive-io-diagnostics"))]
mod append_io;

#[derive(Default)]
struct CountedStore {
    store: MemoryStore,
    reads: AtomicUsize,
    fail_reads: AtomicBool,
    fail_writes: AtomicBool,
    optimistic_calls: AtomicUsize,
    flushes: AtomicUsize,
    corrupt_read: Mutex<Option<Vec<u8>>>,
}
#[async_trait]
impl Store for CountedStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        if self.fail_writes.load(Ordering::Relaxed) {
            return Err(StoreError::Other("write guard".into()));
        }
        self.store.put(hash, data).await
    }
    async fn put_many_optimistic(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.optimistic_calls.fetch_add(1, Ordering::Relaxed);
        self.put_many(items).await
    }
    async fn flush_pending(&self) -> Result<usize, StoreError> {
        self.flushes.fetch_add(1, Ordering::Relaxed);
        Ok(7)
    }
    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        if self.fail_reads.load(Ordering::Relaxed) {
            return Err(StoreError::Other("transient read failure".into()));
        }
        if let Some(bytes) = self.corrupt_read.lock().unwrap().as_ref() {
            return Ok(Some(bytes.clone()));
        }
        self.store.get(hash).await
    }
    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.store.has(hash).await
    }
    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.store.delete(hash).await
    }
}

#[tokio::test]
async fn failures_and_unverified_bytes_are_not_reused_and_writes_keep_their_guards() {
    let base = Arc::new(CountedStore::default());
    let cache = CatchupReadCache::new(base.clone(), 1024);
    let bytes = vec![1, 2, 3];
    let hash = sha256(&bytes);
    base.fail_reads.store(true, Ordering::Relaxed);
    assert!(cache.get(&hash).await.is_err());
    base.fail_reads.store(false, Ordering::Relaxed);
    *base.corrupt_read.lock().unwrap() = Some(vec![9]);
    assert_eq!(cache.get(&hash).await.unwrap(), Some(vec![9]));
    assert_eq!(
        cache.read_stats().2,
        0,
        "invalid bytes must not enter the cache"
    );
    *base.corrupt_read.lock().unwrap() = None;
    base.fail_writes.store(true, Ordering::Relaxed);
    assert!(cache
        .put_many_optimistic(vec![(hash, bytes.clone())])
        .await
        .is_err());
    assert_eq!(base.optimistic_calls.load(Ordering::Relaxed), 1);
    assert!(cache.get(&hash).await.unwrap().is_none());
    assert_eq!(
        base.reads.load(Ordering::Relaxed),
        3,
        "errors, invalid bytes, and misses after failed write each require a new read"
    );
    base.fail_writes.store(false, Ordering::Relaxed);
    cache
        .put_many_optimistic(vec![(hash, bytes.clone())])
        .await
        .unwrap();
    assert_eq!(cache.flush_pending().await.unwrap(), 7);
    assert_eq!(base.flushes.load(Ordering::Relaxed), 1);
    assert_eq!(cache.get(&hash).await.unwrap(), Some(bytes));
    assert_eq!(
        base.reads.load(Ordering::Relaxed),
        3,
        "committed verified batch writes warm the positive read cache"
    );
    // Unverified payload bytes passed through put_many_optimistic must never enter cache.
    let bad_hash = sha256(&[9, 9, 9]);
    cache
        .put_many_optimistic(vec![(bad_hash, vec![1, 2, 3])])
        .await
        .unwrap();
    assert_eq!(cache.get(&bad_hash).await.unwrap(), Some(vec![1, 2, 3]));
    assert_eq!(
        base.reads.load(Ordering::Relaxed),
        4,
        "unverified bytes written to base must not be served from cache"
    );
}

#[tokio::test]
async fn many_small_blobs_cannot_grow_cache_metadata_without_bound() {
    let base = Arc::new(CountedStore::default());
    let limit = 4096usize;
    let cache = CatchupReadCache::with_max_entries(base.clone(), 64 * 1024 * 1024, limit);
    for value in 0..limit + 2 {
        let bytes = (value as u64).to_le_bytes().to_vec();
        let hash = sha256(&bytes);
        base.put(hash, bytes).await.unwrap();
        cache.get(&hash).await.unwrap();
    }
    let (_, _, bytes, entries) = cache.read_stats();
    assert_eq!(entries, limit);
    assert_eq!(bytes, limit * 8);
    assert!(!cache
        .cache
        .lock()
        .unwrap()
        .entries
        .contains(&sha256(&0u64.to_le_bytes())));
}

#[tokio::test]
async fn bounded_positive_reads_do_not_cache_absence_or_hide_deletion() {
    let base = Arc::new(CountedStore::default());
    let cache = CatchupReadCache::new(base.clone(), 8);
    let first = vec![1; 4];
    let hash = sha256(&first);
    assert!(cache.get(&hash).await.unwrap().is_none());
    base.put(hash, first.clone()).await.unwrap();
    assert_eq!(cache.get(&hash).await.unwrap(), Some(first.clone()));
    let reads = base.reads.load(Ordering::Relaxed);
    assert_eq!(cache.get(&hash).await.unwrap(), Some(first));
    assert_eq!(base.reads.load(Ordering::Relaxed), reads);
    for byte in 2..6 {
        let bytes = vec![byte; 4];
        let hash = sha256(&bytes);
        base.put(hash, bytes).await.unwrap();
        cache.get(&hash).await.unwrap();
        assert!(cache.cache.lock().unwrap().bytes <= 8);
    }
    cache.get(&hash).await.unwrap();
    cache.delete(&hash).await.unwrap();
    assert!(cache.get(&hash).await.unwrap().is_none());
    let huge = vec![7; 9];
    let hash = sha256(&huge);
    base.put(hash, huge).await.unwrap();
    cache.get(&hash).await.unwrap();
    assert!(!cache.cache.lock().unwrap().entries.contains(&hash));
}

#[tokio::test]
async fn repeated_archive_appends_reuse_reads_without_changing_roots_or_history() {
    let keys = Keys::parse(&format!("{:064x}", 17)).unwrap();
    let events = (0..256)
        .map(|i| {
            stored_event_from_nostr_sdk_event(
                &EventBuilder::new(Kind::TextNote, format!("cache fixture {i}"))
                    .custom_created_at(Timestamp::from_secs(1000 + i))
                    .sign_with_keys(&keys)
                    .unwrap(),
            )
        })
        .collect::<Vec<_>>();
    let mut measurements = Vec::new();
    let mut roots = Vec::new();
    for budget in [0, 64 * 1024 * 1024] {
        let base = Arc::new(CountedStore::default());
        let cached = Arc::new(CatchupReadCache::new(base.clone(), budget));
        let store = NostrEventStore::with_options(
            cached.clone(),
            NostrEventStoreOptions {
                btree_order: Some(8),
                index_commit_batch_size: Some(16),
                ..Default::default()
            },
        );
        let original = store
            .build(None, events[..128].to_vec())
            .await
            .unwrap()
            .unwrap();
        base.reads.store(0, Ordering::Relaxed);
        let mut root = original.clone();
        for batch in events[128..].chunks(16) {
            root = store
                .build(Some(&root), batch.to_vec())
                .await
                .unwrap()
                .unwrap();
        }
        let reads = base.reads.load(Ordering::Relaxed);
        measurements.push(reads);
        roots.push(root.clone());
        for event in &events[..128] {
            assert!(store
                .get_by_id(Some(&original), &event.id)
                .await
                .unwrap()
                .is_some());
        }
        for event in &events {
            assert!(store
                .get_by_id(Some(&root), &event.id)
                .await
                .unwrap()
                .is_some());
        }
        assert!(cached.cache.lock().unwrap().bytes <= budget);
    }
    assert_eq!(
        roots[0], roots[1],
        "all content-addressed projections must remain identical"
    );
    eprintln!(
        "catchup-read-cache base_reads={} cached_reads={}",
        measurements[0], measurements[1]
    );
    assert!(
        measurements[1] * 3 < measurements[0] * 2,
        "must avoid at least one third of backing reads"
    );
}

#[derive(Default)]
struct BatchCountedStore {
    store: MemoryStore,
    batch_calls: AtomicUsize,
    batch_items: AtomicUsize,
    corrupt_hash: Mutex<Option<Hash>>,
}

#[async_trait]
impl Store for BatchCountedStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.store.put(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.store.get(hash).await
    }
    fn supports_batch_get(&self) -> bool {
        true
    }
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.batch_calls.fetch_add(1, Ordering::Relaxed);
        self.batch_items.fetch_add(hashes.len(), Ordering::Relaxed);
        let corrupt = *self.corrupt_hash.lock().unwrap();
        let mut out = self.store.get_many(hashes).await?;
        for (h, slot) in hashes.iter().zip(&mut out) {
            if Some(*h) == corrupt {
                *slot = Some(vec![0xDE, 0xAD]);
            }
        }
        Ok(out)
    }
    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.store.has(hash).await
    }
    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.store.delete(hash).await
    }
}

#[tokio::test]
async fn get_many_batches_only_cache_misses_and_caches_verified_results() {
    let base = Arc::new(BatchCountedStore::default());
    let cache = CatchupReadCache::new(base.clone(), 4096);
    assert!(cache.supports_batch_get());

    let b1 = b"alpha".to_vec();
    let b2 = b"beta".to_vec();
    let b3 = b"gamma".to_vec();
    let h1 = sha256(&b1);
    let h2 = sha256(&b2);
    let h3 = sha256(&b3);
    let missing = sha256(b"absent");

    base.put(h1, b1.clone()).await.unwrap();
    base.put(h2, b2.clone()).await.unwrap();
    base.put(h3, b3.clone()).await.unwrap();

    // Seed h1 via single get so it is already cached.
    assert_eq!(cache.get(&h1).await.unwrap(), Some(b1.clone()));
    *base.corrupt_hash.lock().unwrap() = Some(h3);

    // Mixed query: h1 (hit), missing (miss), h2 (miss->cache), h3 (corrupt->not cached), h1 (hit).
    let got = cache.get_many(&[h1, missing, h2, h3, h1]).await.unwrap();
    assert_eq!(
        got,
        vec![
            Some(b1.clone()),
            None,
            Some(b2.clone()),
            Some(vec![0xDE, 0xAD]),
            Some(b1.clone()),
        ]
    );
    assert_eq!(base.batch_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        base.batch_items.load(Ordering::Relaxed),
        3,
        "only the 3 misses should hit base.get_many"
    );
    let (hits, misses, _, entries) = cache.read_stats();
    assert_eq!(hits, 2);
    assert_eq!(misses, 4); // 1 initial h1 + 3 batch misses
    assert_eq!(entries, 2, "corrupt h3 must not enter cache");

    // Second batch: h1 and h2 must serve purely from cache with zero base calls.
    *base.corrupt_hash.lock().unwrap() = None;
    let cached_only = cache.get_many(&[h2, h1]).await.unwrap();
    assert_eq!(cached_only, vec![Some(b2.clone()), Some(b1.clone())]);
    assert_eq!(base.batch_calls.load(Ordering::Relaxed), 1);

    // Querying h3 again now fetches the valid bytes from base and caches them.
    let repaired = cache.get_many(&[h3]).await.unwrap();
    assert_eq!(repaired, vec![Some(b3)]);
    assert_eq!(base.batch_calls.load(Ordering::Relaxed), 2);
}
