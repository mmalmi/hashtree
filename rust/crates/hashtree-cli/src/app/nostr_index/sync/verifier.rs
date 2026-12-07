//! Public HTTP read-back verifier for synced Nostr event indexes.
//!
//! Uses `POST /blob/batch` (`HTBDV1\0\0`) with micro-batch coalescing for concurrent
//! reads and transparent fallback to `GET /<hash>.bin` on omitted blobs or plain
//! Blossom endpoints (`404`/`405`/`501`/`413`). Every blob's SHA-256 is verified
//! before entering the read cache.

use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use futures::{stream, StreamExt};
use hashtree_core::{sha256, to_hex, Cid, Hash, Store, StoreError};
use hashtree_nostr::{NostrEventStore, StoredNostrEvent, VerifiedStoredNostrEvent};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};

const DEFAULT_BATCH_SIZE: usize = 32;
const DEFAULT_BATCH_WAIT: Duration = Duration::from_millis(2);
const DEFAULT_REQUEST_BUDGET: u64 = 16_384;
const DEFAULT_BYTE_BUDGET: u64 = 128 * 1024 * 1024;
const DEFAULT_MAX_BLOCK_BYTES: usize = 2 * 1024 * 1024;
const VERIFY_READ_CONCURRENCY: usize = 32;
const HTTP_RETRY_BACKOFF_MS: [u64; 3] = [0, 300, 1_000];

fn is_retryable_http_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
}

#[derive(Debug, Clone, Serialize)]
pub(in crate::app::nostr_index) struct VerifyReport {
    pub(in crate::app::nostr_index) elapsed_ms: u64,
    pub(in crate::app::nostr_index) sampled_events: usize,
    pub(in crate::app::nostr_index) canaries_checked: usize,
    pub(in crate::app::nostr_index) http_requests: u64,
    pub(in crate::app::nostr_index) batch_requests: u64,
    pub(in crate::app::nostr_index) bytes_read: u64,
}

type PendingGet = (Hash, oneshot::Sender<Result<Option<Vec<u8>>, StoreError>>);

struct HttpVerifyInner {
    base_url: String,
    client: reqwest::Client,
    cache: Mutex<HashMap<Hash, Vec<u8>>>,
    batch_supported: AtomicBool,
    http_requests: AtomicU64,
    batch_requests: AtomicU64,
    bytes_read: AtomicU64,
    request_budget: u64,
    byte_budget: u64,
    max_block_bytes: usize,
}

impl HttpVerifyInner {
    fn check_request_budget(&self) -> Result<(), StoreError> {
        let count = self.http_requests.fetch_add(1, Ordering::Relaxed) + 1;
        if count > self.request_budget {
            return Err(StoreError::Other(
                "public verify HTTP request budget exceeded".into(),
            ));
        }
        Ok(())
    }

    fn record_bytes(&self, added: usize) -> Result<(), StoreError> {
        let total = self.bytes_read.fetch_add(added as u64, Ordering::Relaxed) + added as u64;
        if total > self.byte_budget {
            return Err(StoreError::Other(
                "public verify HTTP byte budget exceeded".into(),
            ));
        }
        Ok(())
    }

    async fn fetch_single(&self, hash: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Ok(guard) = self.cache.lock() {
            if let Some(cached) = guard.get(&hash) {
                return Ok(Some(cached.clone()));
            }
        }
        let hex = to_hex(&hash);
        let url = format!("{}/{}.bin", self.base_url, hex);
        let mut last_err = None;
        for delay_ms in HTTP_RETRY_BACKOFF_MS {
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            self.check_request_budget()?;
            let resp = match self.client.get(&url).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    last_err = Some(StoreError::Other(format!("GET {hex}.bin failed: {err}")));
                    continue;
                }
            };
            let status = resp.status();
            if status == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if is_retryable_http_status(status) {
                last_err = Some(StoreError::Other(format!(
                    "GET {hex}.bin HTTP {}",
                    status.as_u16()
                )));
                continue;
            }
            if !status.is_success() {
                return Err(StoreError::Other(format!(
                    "GET {hex}.bin HTTP {}",
                    status.as_u16()
                )));
            }
            let bytes = match resp.bytes().await {
                Ok(bytes) => bytes,
                Err(err) => {
                    last_err = Some(StoreError::Other(format!(
                        "read GET {hex}.bin body: {err}"
                    )));
                    continue;
                }
            };
            if bytes.len() > self.max_block_bytes {
                return Err(StoreError::Other(
                    "public verify single blob exceeded block byte budget".into(),
                ));
            }
            self.record_bytes(bytes.len())?;
            if sha256(&bytes) != hash {
                return Err(StoreError::Other(format!(
                    "public verify hash mismatch for {hex}"
                )));
            }
            let owned = bytes.to_vec();
            if let Ok(mut guard) = self.cache.lock() {
                guard.insert(hash, owned.clone());
            }
            return Ok(Some(owned));
        }
        Err(last_err.unwrap_or_else(|| StoreError::Other(format!("GET {hex}.bin failed"))))
    }

    async fn fetch_batch(&self, hashes: &[Hash]) -> Result<HashMap<Hash, Vec<u8>>, StoreError> {
        let mut out = HashMap::with_capacity(hashes.len());
        let mut missing = Vec::new();
        {
            let guard = self
                .cache
                .lock()
                .map_err(|_| StoreError::Other("verify cache lock poisoned".into()))?;
            let mut seen = HashSet::with_capacity(hashes.len());
            for &hash in hashes {
                if !seen.insert(hash) {
                    continue;
                }
                if let Some(cached) = guard.get(&hash) {
                    out.insert(hash, cached.clone());
                } else {
                    missing.push(hash);
                }
            }
        }
        if missing.is_empty() {
            return Ok(out);
        }
        if missing.len() == 1 || !self.batch_supported.load(Ordering::Relaxed) {
            for hash in missing {
                if let Some(bytes) = self.fetch_single(hash).await? {
                    out.insert(hash, bytes);
                }
            }
            return Ok(out);
        }

        #[derive(Serialize)]
        struct BatchReq {
            hashes: Vec<String>,
        }

        for chunk in missing.chunks(64) {
            if !self.batch_supported.load(Ordering::Relaxed) || chunk.len() == 1 {
                for &hash in chunk {
                    if let Some(bytes) = self.fetch_single(hash).await? {
                        out.insert(hash, bytes);
                    }
                }
                continue;
            }
            let req = BatchReq {
                hashes: chunk.iter().map(to_hex).collect(),
            };
            let mut batch_body = None;
            let mut fallback_single = false;
            let mut last_err = None;
            for delay_ms in HTTP_RETRY_BACKOFF_MS {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                self.check_request_budget()?;
                self.batch_requests.fetch_add(1, Ordering::Relaxed);
                let resp = match self
                    .client
                    .post(format!("{}/blob/batch", self.base_url))
                    .json(&req)
                    .send()
                    .await
                {
                    Ok(resp) => resp,
                    Err(err) => {
                        last_err = Some(StoreError::Other(format!(
                            "POST /blob/batch failed: {err}"
                        )));
                        continue;
                    }
                };
                let status = resp.status();
                if matches!(status.as_u16(), 404 | 405 | 501 | 413) {
                    if status.as_u16() != 413 {
                        self.batch_supported.store(false, Ordering::Relaxed);
                    }
                    fallback_single = true;
                    break;
                }
                if is_retryable_http_status(status) {
                    last_err = Some(StoreError::Other(format!(
                        "POST /blob/batch HTTP {}",
                        status.as_u16()
                    )));
                    continue;
                }
                if !status.is_success() {
                    return Err(StoreError::Other(format!(
                        "POST /blob/batch HTTP {}",
                        status.as_u16()
                    )));
                }
                match resp.bytes().await {
                    Ok(body) => {
                        batch_body = Some(body);
                        break;
                    }
                    Err(err) => {
                        last_err = Some(StoreError::Other(format!(
                            "read /blob/batch body: {err}"
                        )));
                        continue;
                    }
                }
            }
            if fallback_single {
                for &hash in chunk {
                    if let Some(bytes) = self.fetch_single(hash).await? {
                        out.insert(hash, bytes);
                    }
                }
                continue;
            }
            let body = match batch_body {
                Some(body) => body,
                None => {
                    return Err(last_err.unwrap_or_else(|| {
                        StoreError::Other("POST /blob/batch failed".into())
                    }))
                }
            };
            self.record_bytes(body.len())?;
            let decoded = hashtree_blossom::decode_binary_batch_download(&body)
                .map_err(|err| StoreError::Other(format!("decode /blob/batch: {err}")))?;
            let mut returned = HashMap::with_capacity(decoded.len());
            for (hash, data) in decoded {
                if data.len() > self.max_block_bytes {
                    return Err(StoreError::Other(
                        "public verify batch blob exceeded block byte budget".into(),
                    ));
                }
                if sha256(&data) != hash {
                    return Err(StoreError::Other(format!(
                        "public verify batch hash mismatch for {}",
                        to_hex(&hash)
                    )));
                }
                returned.insert(hash, data);
            }
            if !returned.is_empty() {
                if let Ok(mut guard) = self.cache.lock() {
                    for (&hash, data) in &returned {
                        guard.insert(hash, data.clone());
                    }
                }
            }
            let mut omitted = Vec::new();
            for &hash in chunk {
                if let Some(data) = returned.remove(&hash) {
                    out.insert(hash, data);
                } else {
                    omitted.push(hash);
                }
            }
            for hash in omitted {
                if let Some(data) = self.fetch_single(hash).await? {
                    out.insert(hash, data);
                }
            }
        }
        Ok(out)
    }
}

pub(in crate::app::nostr_index) struct HttpVerifyStore {
    inner: Arc<HttpVerifyInner>,
    batch_tx: mpsc::UnboundedSender<PendingGet>,
}

impl HttpVerifyStore {
    pub(in crate::app::nostr_index) fn new(endpoint: &str) -> Result<Self> {
        let parsed = reqwest::Url::parse(endpoint).context("parse verify endpoint URL")?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            bail!("invalid verify endpoint URL");
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(32)
            .build()
            .context("build verify HTTP client")?;
        let inner = Arc::new(HttpVerifyInner {
            base_url: endpoint.trim_end_matches('/').to_owned(),
            client,
            cache: Mutex::new(HashMap::new()),
            batch_supported: AtomicBool::new(true),
            http_requests: AtomicU64::new(0),
            batch_requests: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            request_budget: DEFAULT_REQUEST_BUDGET,
            byte_budget: DEFAULT_BYTE_BUDGET,
            max_block_bytes: DEFAULT_MAX_BLOCK_BYTES,
        });
        let (batch_tx, mut batch_rx) = mpsc::unbounded_channel::<PendingGet>();
        let worker_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            while let Some(first) = batch_rx.recv().await {
                let mut pending = vec![first];
                let deadline = tokio::time::Instant::now() + DEFAULT_BATCH_WAIT;
                while pending.len() < DEFAULT_BATCH_SIZE {
                    match tokio::time::timeout_at(deadline, batch_rx.recv()).await {
                        Ok(Some(next)) => pending.push(next),
                        Ok(None) | Err(_) => break,
                    }
                }
                let inner = Arc::clone(&worker_inner);
                tokio::spawn(async move {
                    let hashes: Vec<Hash> = pending.iter().map(|(h, _)| *h).collect();
                    match inner.fetch_batch(&hashes).await {
                        Ok(map) => {
                            for (hash, tx) in pending {
                                let _ = tx.send(Ok(map.get(&hash).cloned()));
                            }
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            for (_, tx) in pending {
                                let _ = tx.send(Err(StoreError::Other(msg.clone())));
                            }
                        }
                    }
                });
            }
        });
        Ok(Self { inner, batch_tx })
    }

    pub(super) fn stats(&self) -> (u64, u64, u64) {
        (
            self.inner.http_requests.load(Ordering::Relaxed),
            self.inner.batch_requests.load(Ordering::Relaxed),
            self.inner.bytes_read.load(Ordering::Relaxed),
        )
    }
}

#[async_trait]
impl Store for HttpVerifyStore {
    async fn put(&self, _hash: Hash, _data: Vec<u8>) -> Result<bool, StoreError> {
        Err(StoreError::Other("HttpVerifyStore is read-only".into()))
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Ok(guard) = self.inner.cache.lock() {
            if let Some(cached) = guard.get(hash) {
                return Ok(Some(cached.clone()));
            }
        }
        let (tx, rx) = oneshot::channel();
        self.batch_tx
            .send((*hash, tx))
            .map_err(|_| StoreError::Other("verify batch worker closed".into()))?;
        rx.await
            .map_err(|_| StoreError::Other("verify batch worker dropped response".into()))?
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let map = self.inner.fetch_batch(hashes).await?;
        Ok(hashes.iter().map(|h| map.get(h).cloned()).collect())
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        Ok(self.get(hash).await?.is_some())
    }

    async fn delete(&self, _hash: &Hash) -> Result<bool, StoreError> {
        Err(StoreError::Other("HttpVerifyStore is read-only".into()))
    }
}

/// Deterministic boundary-preserving sample of event IDs keyed on `candidate_root_text`.
pub(super) fn select_sample_events<'a>(
    events: &'a [StoredNostrEvent],
    candidate_root_text: &str,
    max_events: usize,
) -> Vec<&'a StoredNostrEvent> {
    let limit = max_events.max(1);
    if events.len() <= limit {
        return events.iter().collect();
    }
    if limit == 1 {
        return vec![&events[0]];
    }
    let mut interior: Vec<(usize, [u8; 32])> = events[1..events.len() - 1]
        .iter()
        .enumerate()
        .map(|(offset, event)| {
            let mut hasher = Sha256::new();
            hasher.update(candidate_root_text.as_bytes());
            hasher.update(b"\0");
            hasher.update(event.id.as_bytes());
            let rank: [u8; 32] = hasher.finalize().into();
            (offset + 1, rank)
        })
        .collect();
    interior.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    let mut indices = Vec::with_capacity(limit);
    indices.push(0);
    indices.push(events.len() - 1);
    indices.extend(interior.into_iter().take(limit - 2).map(|(idx, _)| idx));
    indices.sort_unstable();
    indices.into_iter().map(|idx| &events[idx]).collect()
}

/// Verify that `candidate_root` is publicly readable via `endpoint`:
/// 1. Full `NostrEventManifest` loads and has no missing index roots.
/// 2. Deterministic sample of newly committed events matches local disposition
///    (retained events read back with exact ID + valid signature; superseded/deleted
///    events stay absent).
/// 3. All configured `canary_ids` read back with valid signatures.
pub(in crate::app::nostr_index) async fn verify_published_root<S: Store>(
    local_event_store: &NostrEventStore<S>,
    endpoint: &str,
    candidate_root: &Cid,
    candidate_root_text: &str,
    committed_events: &[StoredNostrEvent],
    canary_ids: &[String],
    sample_limit: usize,
) -> Result<VerifyReport> {
    let started = Instant::now();
    let http_store = Arc::new(HttpVerifyStore::new(endpoint)?);
    let remote_store = NostrEventStore::new(Arc::clone(&http_store));

    // 1. Manifest completeness over public HTTP.
    let manifest = remote_store
        .get_manifest(Some(candidate_root))
        .await
        .context("public HTTP verify failed to read archive manifest")?;
    if manifest.by_id.is_none() || manifest.by_author_time.is_none() || manifest.by_time.is_none() {
        bail!("public HTTP verify found incomplete archive manifest");
    }

    // 2. Sample newly committed events and determine expected disposition locally.
    let sampled = select_sample_events(committed_events, candidate_root_text, sample_limit);
    let mut expected_reads: Vec<(String, bool)> = Vec::with_capacity(sampled.len() + canary_ids.len());
    let mut seen_ids = HashSet::new();
    for event in &sampled {
        if !seen_ids.insert(event.id.clone()) {
            continue;
        }
        let retained = local_event_store
            .get_by_id(Some(candidate_root), &event.id)
            .await
            .with_context(|| format!("local readback check for {}", event.id))?
            .is_some();
        expected_reads.push((event.id.clone(), retained));
    }
    let sampled_events = expected_reads.len();

    let mut canaries_checked = 0usize;
    for canary in canary_ids {
        if seen_ids.insert(canary.clone()) {
            expected_reads.push((canary.clone(), true));
        }
        canaries_checked += 1;
    }

    // 3. Verify all sampled events + canaries concurrently over public HTTP (/blob/batch).
    let root_clone = candidate_root.clone();
    let remote_ref = &remote_store;
    let results: Vec<Result<()>> = stream::iter(expected_reads)
        .map(|(event_id, expect_present)| {
            let root = root_clone.clone();
            async move {
                let loaded = remote_ref
                    .get_by_id(Some(&root), &event_id)
                    .await
                    .with_context(|| format!("public HTTP get_by_id failed for {event_id}"))?;
                match (expect_present, loaded) {
                    (true, Some(event)) => {
                        if event.id != event_id {
                            bail!("public HTTP returned mismatched event id");
                        }
                        VerifiedStoredNostrEvent::try_from(event)
                            .map_err(|err| anyhow!("public HTTP event failed verification: {err}"))?;
                        Ok(())
                    }
                    (true, None) => bail!("public HTTP missing committed event {event_id}"),
                    (false, Some(_)) => {
                        bail!("public HTTP retained superseded/deleted event {event_id}")
                    }
                    (false, None) => Ok(()),
                }
            }
        })
        .buffer_unordered(VERIFY_READ_CONCURRENCY)
        .collect()
        .await;
    for res in results {
        res?;
    }

    let (http_requests, batch_requests, bytes_read) = http_store.stats();
    Ok(VerifyReport {
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        sampled_events,
        canaries_checked,
        http_requests,
        batch_requests,
        bytes_read,
    })
}
