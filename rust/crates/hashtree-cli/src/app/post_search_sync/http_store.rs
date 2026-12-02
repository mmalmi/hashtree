//! High-throughput loopback HTTP block store + batched upload (`/__iris/store/check` + `batch`),
//! `POST /api/pin-tree`, daemon Nostr publish (`POST /api/nostr/events`), and direct relay broadcast.

use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use hashtree_core::{sha256, to_hex, Hash, Store, StoreError};
use lru::LruCache;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::Message;

const BINARY_BATCH_UPLOAD_MAGIC: &[u8; 8] = b"HTBBV1\0\0";
const MAX_CACHEABLE_BLOCK_BYTES: usize = 131_072;
pub const CHECK_CHUNK_SIZE: usize = 2_048;
pub const BATCH_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const BATCH_MAX_ITEMS: usize = 512;

#[derive(Debug, Clone)]
pub struct DaemonCredentials {
    pub username: String,
    pub password: String,
}

impl DaemonCredentials {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let (username, password) = trimmed
            .split_once(':')
            .ok_or_else(|| anyhow!("daemon auth file must be formatted as user:pass"))?;
        if username.is_empty() || password.is_empty() {
            return Err(anyhow!("daemon auth file has empty username or password"));
        }
        Ok(Self {
            username: username.to_owned(),
            password: password.to_owned(),
        })
    }

    pub fn basic_header(&self) -> String {
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", self.username, self.password));
        format!("Basic {encoded}")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PinTreeResponse {
    pub indexed_hashes: u64,
    pub total_size: u64,
    pub already_pinned: bool,
}

pub struct HttpDaemonStore {
    base_url: String,
    client: reqwest::Client,
    pin_client: reqwest::Client,
    cache: Mutex<LruCache<Hash, Vec<u8>>>,
}

impl HttpDaemonStore {
    pub fn new(
        base_url: String,
        credentials: &DaemonCredentials,
        cache_blocks: usize,
    ) -> Result<Self> {
        let base_url = base_url.trim_end_matches('/').to_owned();
        let auth_header = credentials.basic_header();
        let mut default_headers = HeaderMap::new();
        default_headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&auth_header).context("invalid auth header")?,
        );
        let client = reqwest::Client::builder()
            .default_headers(default_headers.clone())
            .timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(64)
            .build()?;
        let pin_client = reqwest::Client::builder()
            .default_headers(default_headers)
            .timeout(Duration::from_secs(600))
            .build()?;
        let cap = NonZeroUsize::new(cache_blocks.max(64)).unwrap();
        Ok(Self {
            base_url,
            client,
            pin_client,
            cache: Mutex::new(LruCache::new(cap)),
        })
    }

    /// Batch-fetch up to `256` blobs per request (up to 4 concurrent batch requests)
    /// via `POST /blob/batch` and populate the local LRU cache.
    pub async fn prefetch_many(&self, hashes: &[Hash]) {
        if hashes.len() < 2 {
            return;
        }
        let missing: Vec<Hash> = {
            let Ok(guard) = self.cache.lock() else {
                return;
            };
            hashes
                .iter()
                .copied()
                .filter(|h| !guard.contains(h))
                .collect()
        };
        if missing.is_empty() {
            return;
        }
        #[derive(Serialize)]
        struct BatchGetReq {
            hashes: Vec<String>,
        }
        let chunks: Vec<Vec<String>> = missing
            .chunks(256)
            .map(|c| c.iter().map(to_hex).collect())
            .collect();
        let results: Vec<Vec<(Hash, Vec<u8>)>> = futures::stream::iter(chunks)
            .map(|chunk| async move {
                let req = BatchGetReq { hashes: chunk };
                let Ok(resp) = self
                    .client
                    .post(format!("{}/blob/batch", self.base_url))
                    .json(&req)
                    .send()
                    .await
                else {
                    return Vec::new();
                };
                if !resp.status().is_success() {
                    return Vec::new();
                }
                let Ok(bytes) = resp.bytes().await else {
                    return Vec::new();
                };
                hashtree_blossom::decode_binary_batch_download(&bytes).unwrap_or_default()
            })
            .buffer_unordered(4)
            .collect()
            .await;

        if let Ok(mut guard) = self.cache.lock() {
            for items in results {
                for (hash, data) in items {
                    if data.len() <= MAX_CACHEABLE_BLOCK_BYTES && sha256(&data) == hash {
                        guard.put(hash, data);
                    }
                }
            }
        }
    }

    pub async fn check_many(&self, hashes: &[Hash]) -> Result<Vec<bool>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        #[derive(Serialize)]
        struct CheckReq {
            hashes: Vec<String>,
        }
        let req = CheckReq {
            hashes: hashes.iter().map(to_hex).collect(),
        };
        let resp = self
            .client
            .post(format!("{}/__iris/store/check", self.base_url))
            .json(&req)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "POST /__iris/store/check failed with HTTP {status}: {text}"
            ));
        }
        #[derive(Deserialize)]
        struct CheckResp {
            count: usize,
            present: String,
        }
        let parsed: CheckResp = resp.json().await?;
        if parsed.count != hashes.len() {
            return Err(anyhow!(
                "/__iris/store/check count mismatch: {} vs {}",
                parsed.count,
                hashes.len()
            ));
        }
        let bits = base64::engine::general_purpose::STANDARD.decode(&parsed.present)?;
        Ok((0..hashes.len())
            .map(|i| bits.get(i >> 3).is_some_and(|b| (b & (1 << (i & 7))) != 0))
            .collect())
    }

    pub async fn put_batch(&self, items: &[(Hash, Vec<u8>)]) -> Result<(usize, usize)> {
        if items.is_empty() {
            return Ok((0, 0));
        }
        let total_len: usize = 8
            + 4
            + items
                .iter()
                .map(|(_, d)| 32 + 2 + 8 + d.len())
                .sum::<usize>();
        let mut body = Vec::with_capacity(total_len);
        body.extend_from_slice(BINARY_BATCH_UPLOAD_MAGIC);
        body.extend_from_slice(&(items.len() as u32).to_be_bytes());
        for (hash, data) in items {
            body.extend_from_slice(hash);
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&(data.len() as u64).to_be_bytes());
            body.extend_from_slice(data);
        }
        let resp = self
            .client
            .post(format!("{}/__iris/store/batch", self.base_url))
            .header(CONTENT_TYPE, "application/vnd.hashtree.blossom.batch.v1")
            .body(body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "POST /__iris/store/batch failed with HTTP {status}: {text}"
            ));
        }
        #[derive(Deserialize)]
        struct BatchResp {
            stored: usize,
            inserted: usize,
        }
        let parsed: BatchResp = resp.json().await?;
        Ok((
            parsed.inserted,
            parsed.stored.saturating_sub(parsed.inserted),
        ))
    }

    pub async fn pin_tree(&self, nhash: &str) -> Result<PinTreeResponse> {
        #[derive(Serialize)]
        struct PinReq<'a> {
            nhash: &'a str,
        }
        let resp = self
            .pin_client
            .post(format!("{}/api/pin-tree", self.base_url))
            .json(&PinReq { nhash })
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "POST /api/pin-tree failed with HTTP {status}: {text}"
            ));
        }
        Ok(resp.json().await?)
    }

    pub async fn publish_nostr_event(&self, event: &nostr::Event) -> Result<()> {
        let resp = self
            .client
            .post(format!("{}/api/nostr/events", self.base_url))
            .header(CONTENT_TYPE, "application/json")
            .body(serde_json::to_string(event)?)
            .send()
            .await?;
        if resp.status().as_u16() != 202 {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "POST /api/nostr/events failed with HTTP {status}: {text}"
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl Store for HttpDaemonStore {
    async fn put(&self, _hash: Hash, _data: Vec<u8>) -> Result<bool, StoreError> {
        Err(StoreError::Other(
            "HttpDaemonStore::put not supported; use put_batch".into(),
        ))
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Ok(mut guard) = self.cache.lock() {
            if let Some(hit) = guard.get(hash) {
                return Ok(Some(hit.clone()));
            }
        }
        let hex = to_hex(hash);
        let resp = self
            .client
            .get(format!("{}/__iris/store/{hex}", self.base_url))
            .send()
            .await
            .map_err(|e| StoreError::Other(format!("GET /__iris/store/{hex}: {e}")))?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(StoreError::Other(format!(
                "GET /__iris/store/{hex} returned HTTP {}",
                resp.status()
            )));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| StoreError::Other(format!("read body /__iris/store/{hex}: {e}")))?
            .to_vec();
        if sha256(&bytes) != *hash {
            return Err(StoreError::Other(format!(
                "hash mismatch for /__iris/store/{hex}"
            )));
        }
        if bytes.len() <= MAX_CACHEABLE_BLOCK_BYTES {
            if let Ok(mut guard) = self.cache.lock() {
                guard.put(*hash, bytes.clone());
            }
        }
        Ok(Some(bytes))
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        if let Ok(guard) = self.cache.lock() {
            if guard.contains(hash) {
                return Ok(true);
            }
        }
        let hex = to_hex(hash);
        let resp = self
            .client
            .head(format!("{}/__iris/store/{hex}", self.base_url))
            .send()
            .await
            .map_err(|e| StoreError::Other(format!("HEAD /__iris/store/{hex}: {e}")))?;
        Ok(resp.status().is_success())
    }

    async fn delete(&self, _hash: &Hash) -> Result<bool, StoreError> {
        Err(StoreError::Other(
            "HttpDaemonStore is read/upload only".into(),
        ))
    }
}

/// Broadcast a signed Nostr event to public relays and return the list of relays that sent `["OK", id, true, ...]`.
pub async fn broadcast_event_to_relays(event: &nostr::Event, relays: &[String]) -> Vec<String> {
    let payload = match serde_json::to_string(&serde_json::json!(["EVENT", event])) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let expected_id = event.id.to_hex();
    let mut handles = Vec::with_capacity(relays.len());
    for relay in relays {
        let url = relay.clone();
        let payload = payload.clone();
        let expected_id = expected_id.clone();
        handles.push(tokio::spawn(async move {
            let fut = async {
                let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.ok()?;
                ws.send(Message::Text(payload.into())).await.ok()?;
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Text(text) = msg {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                            if val.get(0).and_then(|v| v.as_str()) == Some("OK")
                                && val.get(1).and_then(|v| v.as_str()) == Some(expected_id.as_str())
                                && val.get(2).and_then(|v| v.as_bool()) == Some(true)
                            {
                                let _ = ws.close(None).await;
                                return Some(url);
                            }
                        }
                    }
                }
                None
            };
            tokio::time::timeout(Duration::from_secs(12), fut)
                .await
                .ok()
                .flatten()
        }));
    }
    let mut confirmed = Vec::new();
    for h in handles {
        if let Ok(Some(url)) = h.await {
            confirmed.push(url);
        }
    }
    confirmed
}
