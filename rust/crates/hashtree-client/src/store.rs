use crate::ClientConfig;
use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use futures::{stream::FuturesUnordered, StreamExt};
use hashtree_core::{Hash, Store, StoreError};
use hashtree_fs::FsBlobStore;
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    io::ErrorKind,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Notify;

const MAX_BLOCK: usize = 4 * 1024 * 1024;
const HEDGE_HEADER_DELAY: Duration = Duration::from_millis(150);
const HEDGE_BODY_STALL_DELAY: Duration = Duration::from_secs(3);

struct StreamingLease {
    active: Arc<AtomicUsize>,
    changed: Arc<Notify>,
    held: bool,
}

impl StreamingLease {
    fn new(active: Arc<AtomicUsize>, changed: Arc<Notify>) -> Self {
        Self {
            active,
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
}

impl Drop for StreamingLease {
    fn drop(&mut self) {
        self.release();
    }
}

pub struct BlobStore {
    cache: FsBlobStore,
    config: ClientConfig,
    pub(crate) http: reqwest::Client,
}

fn verify(hash: &Hash, bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() <= MAX_BLOCK && Sha256::digest(bytes).as_slice() == hash,
        "invalid Hashtree block hash or size"
    );
    Ok(())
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

impl BlobStore {
    pub fn new(cache: &Path, config: ClientConfig) -> Result<Self> {
        Ok(Self {
            cache: FsBlobStore::new(cache)?,
            http: reqwest::Client::builder()
                .timeout(config.request_timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            config,
        })
    }

    async fn fetch(
        &self,
        server: &str,
        hash: &Hash,
        mut lease: StreamingLease,
    ) -> Result<Option<Vec<u8>>> {
        // Keep credentials, query strings and private URL paths out of diagnostics.
        let origin = reqwest::Url::parse(server)
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_else(|_| "invalid source URL".into());
        let context = || format!("Hashtree block {} from {origin}", hex::encode(hash));
        match self.fetch_once(server, hash, &mut lease).await {
            Err(error)
                if error
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(transient_http_error) =>
            {
                // Release any active streaming lease before backoff so a healthy
                // fallback source can start immediately while this source waits.
                lease.release();
                // A partial response is never cached. Retry just this source once;
                // the other hedged sources remain free to finish first.
                tokio::time::sleep(Duration::from_millis(250)).await;
                self.fetch_once(server, hash, &mut lease)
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
        lease: &mut StreamingLease,
    ) -> Result<Option<Vec<u8>>> {
        let response = self
            .http
            .get(format!(
                "{}/{}.bin",
                server.trim_end_matches('/'),
                hex::encode(hash)
            ))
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
        ensure!(
            response
                .content_length()
                .is_none_or(|n| n <= MAX_BLOCK as u64),
            "oversized Hashtree block"
        );
        // Response headers confirmed this source has the block; suppress blind
        // hedging onto duplicate origins while body chunks keep arriving.
        lease.acquire();
        let mut body = response.bytes_stream();
        let mut bytes = Vec::new();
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

    async fn retrieve(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        if let Some(bytes) = self.cache.get(hash).await? {
            verify(hash, &bytes)?;
            return Ok(Some(bytes));
        }
        let mut servers: Vec<&str> = self.config.daemon_url.as_deref().into_iter().collect();
        if !self.config.local_only {
            servers.extend(self.config.read_servers.iter().map(String::as_str));
        }
        ensure!(
            !servers.is_empty(),
            "no Hashtree content sources configured"
        );
        let active_streams = Arc::new(AtomicUsize::new(0));
        let stream_changed = Arc::new(Notify::new());
        let mut pending = FuturesUnordered::new();
        let mut next = 0usize;
        let mut errors = Vec::new();
        let mut hedge_deadline: Option<tokio::time::Instant> = None;

        macro_rules! launch_next {
            () => {{
                let server = servers[next];
                next += 1;
                pending.push(self.fetch(
                    server,
                    hash,
                    StreamingLease::new(active_streams.clone(), stream_changed.clone()),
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
                Some(Ok(Some(bytes))) => {
                    self.cache.put(*hash, bytes.clone()).await?;
                    return Ok(Some(bytes));
                }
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
}

#[async_trait]
impl Store for BlobStore {
    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.retrieve(hash)
            .await
            .map_err(|e| StoreError::Other(format!("{e:#}")))
    }
    async fn put(&self, hash: Hash, bytes: Vec<u8>) -> Result<bool, StoreError> {
        verify(&hash, &bytes).map_err(|e| StoreError::Other(e.to_string()))?;
        self.cache.put(hash, bytes).await
    }
    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        Ok(self.get(hash).await?.is_some())
    }
    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.cache.delete(hash).await
    }
}
