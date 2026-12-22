use crate::ClientConfig;
use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use futures::{stream::FuturesUnordered, StreamExt};
use hashtree_core::{store::slice_blob_range, Hash, Store, StoreError};
use hashtree_fs::FsBlobStore;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    error::Error,
    io::ErrorKind,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{watch, Notify};

const MAX_BLOCK: usize = 4 * 1024 * 1024;
const HEDGE_HEADER_DELAY: Duration = Duration::from_millis(150);
const HEDGE_BODY_STALL_DELAY: Duration = Duration::from_secs(3);
const DAEMON_DOWN_COOLDOWN: Duration = Duration::from_secs(5);
const MAX_BATCH_GET_CONCURRENCY: usize = 16;

struct StreamingLease {
    active: Arc<AtomicUsize>,
    hedge_now: Arc<AtomicBool>,
    changed: Arc<Notify>,
    held: bool,
}

impl StreamingLease {
    fn new(active: Arc<AtomicUsize>, hedge_now: Arc<AtomicBool>, changed: Arc<Notify>) -> Self {
        Self {
            active,
            hedge_now,
            changed,
            held: false,
        }
    }

    fn acquire(&mut self) {
        if !self.held {
            self.held = true;
            self.active.fetch_add(1, Ordering::AcqRel);
            self.changed.notify_one();
        }
    }

    fn release(&mut self) {
        if self.held {
            self.held = false;
            self.active.fetch_sub(1, Ordering::AcqRel);
            self.changed.notify_one();
        }
    }

    /// Signal the hedge coordinator to launch the next fallback immediately
    /// (for example when this source failed and entered retry backoff).
    fn trigger_hedge(&mut self) {
        self.release();
        self.hedge_now.store(true, Ordering::Release);
        self.changed.notify_one();
    }
}

impl Drop for StreamingLease {
    fn drop(&mut self) {
        self.release();
    }
}

type InFlightGetOutcome = Result<Option<Arc<Vec<u8>>>, String>;
type InFlightGetMap = Mutex<HashMap<Hash, watch::Receiver<Option<InFlightGetOutcome>>>>;

struct InFlightGuard {
    map: Arc<InFlightGetMap>,
    hash: Hash,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.hash);
        }
    }
}

pub struct BlobStore {
    cache: Arc<FsBlobStore>,
    config: ClientConfig,
    pub(crate) http: reqwest::Client,
    daemon_down_until: Arc<Mutex<Option<Instant>>>,
    in_flight_gets: Arc<InFlightGetMap>,
}

fn verify(hash: &Hash, bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() <= MAX_BLOCK && Sha256::digest(bytes).as_slice() == hash,
        "invalid Hashtree block hash or size"
    );
    Ok(())
}

fn is_connection_refused(error: &reqwest::Error) -> bool {
    let mut cause = error.source();
    while let Some(err) = cause {
        if err
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == ErrorKind::ConnectionRefused)
        {
            return true;
        }
        cause = err.source();
    }
    false
}

fn transient_http_error(error: &reqwest::Error) -> bool {
    if error.is_connect()
        || error.is_timeout()
        || error.is_body()
        || error.is_decode()
        || error.status().is_some_and(|status| {
            status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        })
    {
        return true;
    }
    // A connection can reset after connecting but before response headers.
    // reqwest reports this as a request error, not necessarily is_connect().
    // Inspect typed causes rather than retrying all request/protocol failures.
    let mut cause = error.source();
    while let Some(error) = cause {
        if error.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe
            )
        }) {
            return true;
        }
        cause = error.source();
    }
    false
}

fn redacted_origin(server: &str) -> String {
    // Keep credentials, query strings and private URL paths out of diagnostics.
    reqwest::Url::parse(server)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|_| "invalid source URL".into())
}

impl BlobStore {
    pub fn new(cache: &Path, config: ClientConfig) -> Result<Self> {
        Self::with_max_bytes(cache, config, 0)
    }

    pub fn with_max_bytes(cache: &Path, config: ClientConfig, max_bytes: u64) -> Result<Self> {
        let cache = if max_bytes > 0 {
            FsBlobStore::with_max_bytes(cache, max_bytes)?
        } else {
            FsBlobStore::new(cache)?
        };
        Ok(Self {
            cache: Arc::new(cache),
            http: reqwest::Client::builder()
                .timeout(config.request_timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            config,
            daemon_down_until: Arc::new(Mutex::new(None)),
            in_flight_gets: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub async fn evict_if_needed(&self) -> Result<u64> {
        Ok(self.cache.evict_if_needed().await?)
    }

    /// Return a scoped view of this store that also tries additional read-only Blossom servers
    /// after the configured servers, without mutating shared config or leaking across authors.
    pub fn with_additional_read_servers(&self, extra_servers: &[String]) -> Self {
        let mut config = self.config.clone();
        if !extra_servers.is_empty() {
            config.read_servers = hashtree_resolver::nostr::merge_read_blossom_servers(
                &config.read_servers,
                extra_servers,
            );
        }
        Self {
            cache: Arc::clone(&self.cache),
            config,
            http: self.http.clone(),
            daemon_down_until: Arc::clone(&self.daemon_down_until),
            in_flight_gets: Arc::clone(&self.in_flight_gets),
        }
    }

    fn active_servers(&self) -> Vec<(&str, bool)> {
        let has_remote = !self.config.local_only && !self.config.read_servers.is_empty();
        let skip_daemon = has_remote
            && self
                .daemon_down_until
                .lock()
                .ok()
                .and_then(|g| *g)
                .is_some_and(|until| Instant::now() < until);

        let mut servers: Vec<(&str, bool)> = Vec::new();
        if !skip_daemon {
            if let Some(daemon) = self.config.daemon_url.as_deref() {
                servers.push((daemon, true));
            }
        }
        if has_remote {
            servers.extend(self.config.read_servers.iter().map(|s| (s.as_str(), false)));
        }
        servers
    }

    fn mark_daemon_down(&self) {
        if let Ok(mut guard) = self.daemon_down_until.lock() {
            *guard = Some(Instant::now() + DAEMON_DOWN_COOLDOWN);
        }
    }

    async fn fetch(
        &self,
        server: &str,
        is_daemon: bool,
        has_fallbacks: bool,
        hash: &Hash,
        hash_hex: &str,
        mut lease: StreamingLease,
    ) -> Result<Option<Vec<u8>>> {
        let context = || format!("Hashtree block {hash_hex} from {}", redacted_origin(server));
        match self.fetch_once(server, hash, hash_hex, &mut lease).await {
            Err(error)
                if is_daemon
                    && has_fallbacks
                    && error
                        .downcast_ref::<reqwest::Error>()
                        .is_some_and(is_connection_refused) =>
            {
                // Local daemon is not listening; cool it down and fail fast so
                // read_servers launch immediately instead of stalling 150ms.
                self.mark_daemon_down();
                lease.trigger_hedge();
                Err(error).with_context(context)
            }
            Err(error)
                if error
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(transient_http_error) =>
            {
                // Trigger an immediate hedge onto a healthy fallback while this
                // source waits out its single retry backoff.
                lease.trigger_hedge();
                // A partial response is never cached. Retry just this source once;
                // the other hedged sources remain free to finish first.
                tokio::time::sleep(Duration::from_millis(250)).await;
                self.fetch_once(server, hash, hash_hex, &mut lease)
                    .await
                    .with_context(context)
            }
            result => result.with_context(context),
        }
    }

    async fn fetch_once(
        &self,
        server: &str,
        hash: &Hash,
        hash_hex: &str,
        lease: &mut StreamingLease,
    ) -> Result<Option<Vec<u8>>> {
        let response = self
            .http
            .get(format!("{}/{hash_hex}.bin", server.trim_end_matches('/')))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response
            .error_for_status()
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            response.status().is_success(),
            "unexpected Hashtree HTTP status: {}",
            response.status()
        );
        let declared_len = response.content_length();
        ensure!(
            declared_len.is_none_or(|n| n <= MAX_BLOCK as u64),
            "oversized Hashtree block"
        );
        // Response headers confirmed this source has the block; suppress blind
        // hedging onto duplicate origins while body chunks keep arriving.
        lease.acquire();
        let mut body = response.bytes_stream();
        let mut bytes = declared_len
            .and_then(|n| usize::try_from(n).ok())
            .map(|n| Vec::with_capacity(n.min(MAX_BLOCK)))
            .unwrap_or_default();
        loop {
            let next_part = match tokio::time::timeout(HEDGE_BODY_STALL_DELAY, body.next()).await {
                Ok(part) => part,
                Err(_) => {
                    // No body bytes arrived within the stall window; allow hedging
                    // to the next source while still letting this stream finish if it recovers.
                    lease.release();
                    body.next().await
                }
            };
            let Some(part) = next_part else {
                break;
            };
            lease.acquire();
            let part = part.map_err(reqwest::Error::without_url)?;
            ensure!(
                bytes.len().saturating_add(part.len()) <= MAX_BLOCK,
                "oversized Hashtree block"
            );
            bytes.extend_from_slice(&part);
        }
        verify(hash, &bytes)?;
        Ok(Some(bytes))
    }

    async fn retrieve_remote(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        let servers = self.active_servers();
        ensure!(
            !servers.is_empty(),
            "no Hashtree content sources configured"
        );
        let has_fallbacks = servers.len() > 1;
        let hash_hex = hex::encode(hash);
        let active_streams = Arc::new(AtomicUsize::new(0));
        let hedge_now = Arc::new(AtomicBool::new(false));
        let stream_changed = Arc::new(Notify::new());
        let mut pending = FuturesUnordered::new();
        let mut next = 0usize;
        let mut errors = Vec::new();
        let mut hedge_deadline: Option<tokio::time::Instant> = None;

        macro_rules! launch_next {
            () => {{
                let (server, is_daemon) = servers[next];
                next += 1;
                pending.push(self.fetch(
                    server,
                    is_daemon,
                    has_fallbacks,
                    hash,
                    &hash_hex,
                    StreamingLease::new(
                        active_streams.clone(),
                        hedge_now.clone(),
                        stream_changed.clone(),
                    ),
                ));
                hedge_deadline = (next < servers.len())
                    .then(|| tokio::time::Instant::now() + HEDGE_HEADER_DELAY);
            }};
        }

        while !pending.is_empty() || next < servers.len() {
            if pending.is_empty() {
                launch_next!();
                continue;
            }
            if hedge_now.swap(false, Ordering::AcqRel)
                && active_streams.load(Ordering::Acquire) == 0
                && next < servers.len()
            {
                launch_next!();
                continue;
            }

            let notified = stream_changed.notified();
            tokio::pin!(notified);
            let outcome = if next < servers.len() && active_streams.load(Ordering::Acquire) == 0 {
                let deadline = *hedge_deadline
                    .get_or_insert_with(|| tokio::time::Instant::now() + HEDGE_HEADER_DELAY);
                tokio::select! {
                    outcome = pending.next() => outcome,
                    _ = tokio::time::sleep_until(deadline) => {
                        if active_streams.load(Ordering::Acquire) == 0 {
                            launch_next!();
                        }
                        continue;
                    }
                    _ = &mut notified => {
                        if active_streams.load(Ordering::Acquire) > 0 {
                            hedge_deadline = None;
                        } else if hedge_now.swap(false, Ordering::AcqRel) && next < servers.len() {
                            launch_next!();
                        }
                        continue;
                    }
                }
            } else {
                hedge_deadline = None;
                tokio::select! {
                    outcome = pending.next() => outcome,
                    _ = &mut notified, if next < servers.len() => continue,
                }
            };

            match outcome {
                Some(Ok(Some(bytes))) => return Ok(Some(bytes)),
                Some(Ok(None)) => {
                    if active_streams.load(Ordering::Acquire) == 0 && next < servers.len() {
                        launch_next!();
                    }
                }
                Some(Err(error)) => {
                    errors.push(format!("{error:#}"));
                    if active_streams.load(Ordering::Acquire) == 0 && next < servers.len() {
                        launch_next!();
                    }
                }
                None => break,
            }
        }
        if !errors.is_empty() {
            bail!("all Hashtree content sources failed: {}", errors.join("; "));
        }
        Ok(None)
    }

    async fn retrieve_remote_coalesced(&self, hash: Hash) -> Result<(Option<Arc<Vec<u8>>>, bool)> {
        enum Role {
            Leader(watch::Sender<Option<InFlightGetOutcome>>),
            Waiter(watch::Receiver<Option<InFlightGetOutcome>>),
        }

        let role = {
            let mut map = self.in_flight_gets.lock().unwrap();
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
                    map: Arc::clone(&self.in_flight_gets),
                    hash,
                };
                let shared: InFlightGetOutcome = match self.retrieve_remote(&hash).await {
                    Ok(Some(bytes)) => Ok(Some(Arc::new(bytes))),
                    Ok(None) => Ok(None),
                    Err(err) => Err(format!("{err:#}")),
                };
                let _ = tx.send(Some(shared.clone()));
                shared
                    .map(|v| (v, true))
                    .map_err(|msg| anyhow::anyhow!(msg))
            }
            Role::Waiter(mut rx) => {
                let waited = match rx.wait_for(|v| v.is_some()).await {
                    Ok(guard) => guard.as_ref().cloned(),
                    Err(_) => None,
                };
                match waited {
                    Some(outcome) => outcome
                        .map(|v| (v, false))
                        .map_err(|msg| anyhow::anyhow!(msg)),
                    None => self
                        .retrieve_remote(&hash)
                        .await
                        .map(|opt| (opt.map(Arc::new), true)),
                }
            }
        }
    }

    async fn retrieve(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        if let Some(bytes) = self.cache.get_sync(hash)? {
            verify(hash, &bytes)?;
            return Ok(Some(bytes));
        }
        let (shared, is_leader) = self.retrieve_remote_coalesced(*hash).await?;
        let Some(shared) = shared else {
            return Ok(None);
        };
        if is_leader {
            self.cache.put_sync(*hash, &shared)?;
        }
        Ok(Some(
            Arc::try_unwrap(shared).unwrap_or_else(|arc| (*arc).clone()),
        ))
    }

    async fn head_remote_size(&self, hash: &Hash) -> Result<Option<u64>> {
        let servers = self.active_servers();
        ensure!(
            !servers.is_empty(),
            "no Hashtree content sources configured"
        );
        let has_fallbacks = servers.len() > 1;
        let hash_hex = hex::encode(hash);
        let mut errors = Vec::new();
        let mut saw_method_not_allowed = false;

        for (server, is_daemon) in servers {
            let url = format!("{}/{hash_hex}.bin", server.trim_end_matches('/'));
            match self.http.head(&url).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status == reqwest::StatusCode::NOT_FOUND {
                        continue;
                    }
                    if status == reqwest::StatusCode::METHOD_NOT_ALLOWED
                        || status == reqwest::StatusCode::NOT_IMPLEMENTED
                    {
                        saw_method_not_allowed = true;
                        continue;
                    }
                    if status.is_success() {
                        if let Some(len) = resp.content_length() {
                            if len <= MAX_BLOCK as u64 {
                                return Ok(Some(len));
                            }
                            errors.push(format!(
                                "oversized Hashtree block from {}",
                                redacted_origin(server)
                            ));
                            continue;
                        }
                        // Missing Content-Length on 200 HEAD: fall back to verified GET.
                        saw_method_not_allowed = true;
                        continue;
                    }
                    errors.push(format!(
                        "HEAD {hash_hex} from {} returned {status}",
                        redacted_origin(server)
                    ));
                }
                Err(err) => {
                    if is_daemon && has_fallbacks && is_connection_refused(&err) {
                        self.mark_daemon_down();
                    }
                    errors.push(format!(
                        "HEAD {hash_hex} from {}: {}",
                        redacted_origin(server),
                        err.without_url()
                    ));
                }
            }
        }

        if saw_method_not_allowed {
            return Ok(self.retrieve(hash).await?.map(|b| b.len() as u64));
        }
        if !errors.is_empty() {
            bail!("all Hashtree content sources failed: {}", errors.join("; "));
        }
        Ok(None)
    }
}

#[async_trait]
impl Store for BlobStore {
    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.retrieve(hash)
            .await
            .map_err(|e| StoreError::Other(format!("{e:#}")))
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = self.cache.get_many_sync(hashes)?;
        let mut missing_by_hash: HashMap<Hash, Vec<usize>> = HashMap::new();
        for (idx, (hash, slot)) in hashes.iter().zip(results.iter_mut()).enumerate() {
            if let Some(bytes) = slot.as_ref() {
                verify(hash, bytes).map_err(|e| StoreError::Other(format!("{e:#}")))?;
            } else {
                missing_by_hash.entry(*hash).or_default().push(idx);
            }
        }
        if missing_by_hash.is_empty() {
            return Ok(results);
        }

        let unique_missing: Vec<Hash> = missing_by_hash.keys().copied().collect();
        let mut fetched_for_cache: Vec<(Hash, Vec<u8>)> = Vec::new();
        let mut fetched_map: HashMap<Hash, Arc<Vec<u8>>> = HashMap::new();

        let mut stream = futures::stream::iter(
            unique_missing
                .into_iter()
                .map(|hash| async move { (hash, self.retrieve_remote_coalesced(hash).await) }),
        )
        .buffer_unordered(MAX_BATCH_GET_CONCURRENCY);

        while let Some((hash, outcome)) = stream.next().await {
            let (shared, is_leader) = outcome.map_err(|e| StoreError::Other(format!("{e:#}")))?;
            if let Some(shared) = shared {
                if is_leader {
                    fetched_for_cache.push((hash, (*shared).clone()));
                }
                fetched_map.insert(hash, shared);
            }
        }

        if !fetched_for_cache.is_empty() {
            self.cache.put_many_sync(&fetched_for_cache)?;
        }

        for (hash, indices) in missing_by_hash {
            if let Some(shared) = fetched_map.remove(&hash) {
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
        if let Some(slice) = self.cache.get_range_sync(hash, start, end_inclusive)? {
            return Ok(Some(slice));
        }
        let Some(data) = self
            .retrieve(hash)
            .await
            .map_err(|e| StoreError::Other(format!("{e:#}")))?
        else {
            return Ok(None);
        };
        Ok(Some(slice_blob_range(&data, start, end_inclusive)?))
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        if let Some(size) = self.cache.blob_size_sync(hash)? {
            return Ok(Some(size));
        }
        self.head_remote_size(hash)
            .await
            .map_err(|e| StoreError::Other(format!("{e:#}")))
    }

    async fn put(&self, hash: Hash, bytes: Vec<u8>) -> Result<bool, StoreError> {
        verify(&hash, &bytes).map_err(|e| StoreError::Other(e.to_string()))?;
        self.cache.put_sync(hash, &bytes)
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        for (hash, bytes) in &items {
            verify(hash, bytes).map_err(|e| StoreError::Other(e.to_string()))?;
        }
        self.cache.put_many_sync(&items)
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        if self.cache.exists(hash) {
            return Ok(true);
        }
        Ok(self
            .head_remote_size(hash)
            .await
            .map_err(|e| StoreError::Other(format!("{e:#}")))?
            .is_some())
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        self.cache.has_many_sync(hashes)
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.cache.delete_sync(hash)
    }

    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        let mut seen = HashSet::with_capacity(hashes.len());
        let unique: Vec<Hash> = hashes.into_iter().filter(|h| seen.insert(*h)).collect();
        self.cache.delete_many_sync(&unique)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::sha256;
    use tempfile::TempDir;

    #[tokio::test]
    async fn with_max_bytes_evicts_oldest_cached_blobs() {
        let dir = TempDir::new().unwrap();
        let config = ClientConfig {
            daemon_url: None,
            local_only: true,
            relays: Vec::new(),
            read_servers: Vec::new(),
            discover_author_servers: false,
            resolve_window: Duration::from_secs(1),
            request_timeout: Duration::from_secs(1),
        };
        let store = BlobStore::with_max_bytes(dir.path(), config, 2048).unwrap();

        let b1 = vec![0x11u8; 1024];
        let b2 = vec![0x22u8; 1024];
        let b3 = vec![0x33u8; 1024];
        let h1 = sha256(&b1);
        let h2 = sha256(&b2);
        let h3 = sha256(&b3);

        store.put(h1, b1).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        store.put(h2, b2).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        store.put(h3, b3).await.unwrap();

        let freed = store.evict_if_needed().await.unwrap();
        assert!(freed >= 1024, "expected eviction, freed {freed}");
        assert!(store.cache.stats().unwrap().total_bytes <= 2048);
        assert!(store.cache.exists(&h3), "newest blob should remain");
    }
}
