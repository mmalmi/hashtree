//! S3-backed storage for hashtree with non-blocking uploads.
//!
//! This crate provides an S3 storage backend that:
//! - Stores data locally first (fast writes)
//! - Syncs to S3 in the background (non-blocking)
//! - Falls back to S3 if data not in local cache
//!
//! # Example
//!
//! ```ignore
//! use hashtree_s3::{S3Store, S3Config};
//! use hashtree_core::store::MemoryStore;
//! use std::sync::Arc;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let local_store = Arc::new(MemoryStore::new());
//! let config = S3Config {
//!     bucket: "my-bucket".to_string(),
//!     prefix: Some("blobs/".to_string()),
//!     region: None, // Uses AWS_REGION env var
//!     endpoint: None, // For S3-compatible services
//! };
//!
//! let _s3_store = S3Store::new(local_store, config).await?;
//! # Ok(())
//! # }
//! ```

use async_trait::async_trait;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{Delete, ObjectIdentifier};
use aws_sdk_s3::Client as S3Client;
use hashtree_core::store::{slice_blob_range, Store, StoreError, StoreStats};
use hashtree_core::types::{to_hex, Hash};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

const SYNC_QUEUE_CAPACITY: usize = 1024;
const MAX_SYNC_CONCURRENCY: usize = 8;
const MAX_FETCH_CONCURRENCY: usize = 16;
const S3_DELETE_BATCH_MAX: usize = 1000;

/// S3 configuration
#[derive(Debug, Clone)]
pub struct S3Config {
    /// S3 bucket name
    pub bucket: String,
    /// Optional prefix for all keys (e.g., "blobs/")
    pub prefix: Option<String>,
    /// AWS region (defaults to AWS_REGION env var)
    pub region: Option<String>,
    /// Custom endpoint URL (for S3-compatible services like MinIO, R2, etc.)
    pub endpoint: Option<String>,
}

/// Background sync task message
enum SyncMessage {
    /// Upload blob to S3
    Upload { hash: Hash, data: Vec<u8> },
    /// Delete one or more blobs from S3
    DeleteBatch { hashes: Vec<Hash> },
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

/// S3-backed store with local caching and bounded concurrent background sync.
///
/// Writes go to the local store first (fast), then are synced to S3 in the background.
/// Reads check local store first, then fall back to S3 with in-flight deduplication.
pub struct S3Store<L: Store> {
    /// Local store for fast access
    local: Arc<L>,
    /// S3 client
    s3_client: S3Client,
    /// S3 bucket name
    bucket: String,
    /// Key prefix
    prefix: String,
    /// Bounded channel to send sync messages to background task
    sync_tx: mpsc::Sender<SyncMessage>,
    /// Shutdown signal (never drops or blocks even when sync_tx is full)
    shutdown_tx: watch::Sender<bool>,
    /// Singleflight map for concurrent S3 GETs on the same hash
    in_flight_gets: Arc<InFlightGetMap>,
}

impl<L: Store + 'static> S3Store<L> {
    /// Create a new S3 store wrapping a local store.
    ///
    /// Spawns a background task for bounded concurrent non-blocking S3 uploads and deletes.
    pub async fn new(local: Arc<L>, config: S3Config) -> Result<Self, S3StoreError> {
        // Build AWS config
        let mut aws_config_loader = aws_config::from_env();

        if let Some(ref region) = config.region {
            aws_config_loader =
                aws_config_loader.region(aws_sdk_s3::config::Region::new(region.clone()));
        }

        let aws_config = aws_config_loader.load().await;

        // Build S3 client
        let mut s3_config_builder = aws_sdk_s3::config::Builder::from(&aws_config);

        if let Some(ref endpoint) = config.endpoint {
            s3_config_builder = s3_config_builder
                .endpoint_url(endpoint)
                .force_path_style(true); // Required for most S3-compatible services
        }

        let s3_client = S3Client::from_conf(s3_config_builder.build());

        let prefix = config.prefix.unwrap_or_default();
        let bucket = config.bucket;

        // Create bounded channel and shutdown signal for background sync
        let (sync_tx, sync_rx) = mpsc::channel(SYNC_QUEUE_CAPACITY);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        // Spawn background sync task
        let sync_client = s3_client.clone();
        let sync_bucket = bucket.clone();
        let sync_prefix = prefix.clone();

        tokio::spawn(async move {
            Self::sync_task(sync_rx, shutdown_rx, sync_client, sync_bucket, sync_prefix).await;
        });

        info!(
            "S3Store initialized with bucket: {}, prefix: {}",
            bucket, prefix
        );

        Ok(Self {
            local,
            s3_client,
            bucket,
            prefix,
            sync_tx,
            shutdown_tx,
            in_flight_gets: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Background task that handles S3 uploads and batched deletes with bounded concurrency.
    async fn sync_task(
        mut rx: mpsc::Receiver<SyncMessage>,
        mut shutdown_rx: watch::Receiver<bool>,
        client: S3Client,
        bucket: String,
        prefix: String,
    ) {
        info!("S3 sync task started");
        let mut in_flight: JoinSet<()> = JoinSet::new();
        let mut buffered_msg: Option<SyncMessage> = None;

        loop {
            while in_flight.len() >= MAX_SYNC_CONCURRENCY {
                let _ = in_flight.join_next().await;
            }

            let msg = if let Some(msg) = buffered_msg.take() {
                msg
            } else {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            info!("S3 sync task shutting down");
                            break;
                        }
                        continue;
                    }
                    maybe_msg = rx.recv() => {
                        let Some(msg) = maybe_msg else {
                            break;
                        };
                        msg
                    }
                    Some(_) = in_flight.join_next(), if !in_flight.is_empty() => {
                        continue;
                    }
                }
            };

            match msg {
                SyncMessage::Upload { hash, data } => {
                    let client = client.clone();
                    let bucket = bucket.clone();
                    let key = format!("{}{}", prefix, to_hex(&hash));
                    in_flight.spawn(async move {
                        debug!(
                            "S3 uploading {} ({} bytes)",
                            &key[..16.min(key.len())],
                            data.len()
                        );
                        match client
                            .put_object()
                            .bucket(&bucket)
                            .key(&key)
                            .body(ByteStream::from(data))
                            .send()
                            .await
                        {
                            Ok(_) => {
                                debug!("S3 upload complete: {}", &key[..16.min(key.len())]);
                            }
                            Err(e) => {
                                error!("S3 upload failed for {}: {}", &key[..16.min(key.len())], e);
                            }
                        }
                    });
                }
                SyncMessage::DeleteBatch { mut hashes } => {
                    // Coalesce any consecutive queued delete messages up to S3's 1000-key limit.
                    while hashes.len() < S3_DELETE_BATCH_MAX {
                        match rx.try_recv() {
                            Ok(SyncMessage::DeleteBatch { hashes: more }) => {
                                hashes.extend(more);
                            }
                            Ok(other) => {
                                buffered_msg = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }

                    let mut seen = HashSet::with_capacity(hashes.len());
                    hashes.retain(|h| seen.insert(*h));

                    for chunk in hashes.chunks(S3_DELETE_BATCH_MAX) {
                        while in_flight.len() >= MAX_SYNC_CONCURRENCY {
                            let _ = in_flight.join_next().await;
                        }
                        let chunk_hashes = chunk.to_vec();
                        let client = client.clone();
                        let bucket = bucket.clone();
                        let prefix = prefix.clone();
                        in_flight.spawn(async move {
                            Self::delete_chunk(&client, &bucket, &prefix, &chunk_hashes).await;
                        });
                    }
                }
            }
        }

        while in_flight.join_next().await.is_some() {}
    }

    async fn delete_chunk(client: &S3Client, bucket: &str, prefix: &str, hashes: &[Hash]) {
        if hashes.is_empty() {
            return;
        }
        if hashes.len() == 1 {
            let key = format!("{}{}", prefix, to_hex(&hashes[0]));
            debug!("S3 deleting {}", &key[..16.min(key.len())]);
            match client.delete_object().bucket(bucket).key(&key).send().await {
                Ok(_) => debug!("S3 delete complete: {}", &key[..16.min(key.len())]),
                Err(e) => error!("S3 delete failed for {}: {}", &key[..16.min(key.len())], e),
            }
            return;
        }

        let mut objects = Vec::with_capacity(hashes.len());
        for hash in hashes {
            let key = format!("{}{}", prefix, to_hex(hash));
            match ObjectIdentifier::builder().key(key).build() {
                Ok(id) => objects.push(id),
                Err(e) => error!("Failed to build S3 delete object identifier: {}", e),
            }
        }
        if objects.is_empty() {
            return;
        }

        let delete_req = match Delete::builder()
            .set_objects(Some(objects))
            .quiet(true)
            .build()
        {
            Ok(req) => req,
            Err(e) => {
                error!("Failed to build S3 DeleteObjects request: {}", e);
                return;
            }
        };

        match client
            .delete_objects()
            .bucket(bucket)
            .delete(delete_req)
            .send()
            .await
        {
            Ok(out) => {
                if !out.errors().is_empty() {
                    warn!(
                        "S3 batch delete completed with {} object error(s)",
                        out.errors().len()
                    );
                } else {
                    debug!("S3 batch delete complete ({} objects)", hashes.len());
                }
            }
            Err(e) => {
                warn!(
                    "S3 batch delete failed ({}), falling back to individual deletes",
                    e
                );
                for hash in hashes {
                    let key = format!("{}{}", prefix, to_hex(hash));
                    if let Err(err) = client.delete_object().bucket(bucket).key(&key).send().await {
                        error!(
                            "S3 delete failed for {}: {}",
                            &key[..16.min(key.len())],
                            err
                        );
                    }
                }
            }
        }
    }

    /// Get the S3 key for a hash
    fn s3_key(&self, hash: &Hash) -> String {
        format!("{}{}", self.prefix, to_hex(hash))
    }

    /// Coalesced S3 fetch: concurrent misses for the same hash issue a single S3 GET.
    /// Returns `(outcome, is_leader)`.
    async fn fetch_from_s3_coalesced(
        &self,
        hash: Hash,
    ) -> (Result<Option<Arc<Vec<u8>>>, S3StoreError>, bool) {
        fetch_object_coalesced(
            &self.in_flight_gets,
            &self.s3_client,
            &self.bucket,
            &self.prefix,
            hash,
        )
        .await
    }

    async fn fetch_from_s3_and_cache(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let (outcome, is_leader) = self.fetch_from_s3_coalesced(*hash).await;
        match outcome {
            Ok(Some(shared)) => {
                if is_leader {
                    let _ = self.local.put(*hash, (*shared).clone()).await;
                }
                let data = Arc::try_unwrap(shared).unwrap_or_else(|arc| (*arc).clone());
                Ok(Some(data))
            }
            Ok(None) => Ok(None),
            Err(e) => {
                warn!("S3 fetch failed, returning None: {}", e);
                Ok(None)
            }
        }
    }

    /// Head object in S3 and return `Some(content_length)` if present, `None` if not found.
    async fn head_size_in_s3(&self, hash: &Hash) -> Result<Option<u64>, S3StoreError> {
        let key = self.s3_key(hash);

        match self
            .s3_client
            .head_object()
            .bucket(&self.bucket)
            .key(&key)
            .send()
            .await
        {
            Ok(out) => {
                let len = out.content_length().and_then(|n| u64::try_from(n).ok());
                Ok(len)
            }
            Err(e) => {
                let service_err = e.into_service_error();
                if service_err.is_not_found() {
                    Ok(None)
                } else {
                    Err(S3StoreError::S3(format!("S3 head failed: {}", service_err)))
                }
            }
        }
    }

    /// Check if exists in S3 directly
    async fn exists_in_s3(&self, hash: &Hash) -> Result<bool, S3StoreError> {
        let key = self.s3_key(hash);

        match self
            .s3_client
            .head_object()
            .bucket(&self.bucket)
            .key(&key)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(e) => {
                let service_err = e.into_service_error();
                if service_err.is_not_found() {
                    Ok(false)
                } else {
                    Err(S3StoreError::S3(format!("S3 head failed: {}", service_err)))
                }
            }
        }
    }

    /// Queue a blob for upload to S3 (bounded async backpressure)
    async fn queue_upload(&self, hash: Hash, data: Vec<u8>) {
        if let Err(e) = self.sync_tx.send(SyncMessage::Upload { hash, data }).await {
            warn!("Failed to queue S3 upload: {}", e);
        }
    }

    /// Queue a batch of blobs for deletion from S3
    async fn queue_delete_batch(&self, hashes: Vec<Hash>) {
        if hashes.is_empty() {
            return;
        }
        if let Err(e) = self.sync_tx.send(SyncMessage::DeleteBatch { hashes }).await {
            warn!("Failed to queue S3 delete: {}", e);
        }
    }

    /// Shutdown the background sync task
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl<L: Store> Drop for S3Store<L> {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

#[async_trait]
impl<L: Store + 'static> Store for S3Store<L> {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        if data.len() >= 1024 && self.local.has(&hash).await? {
            return Ok(false);
        }

        // Store locally first (fast)
        let is_new = self.local.put(hash, data.clone()).await?;

        // Queue for S3 upload in background
        if is_new {
            self.queue_upload(hash, data).await;
        }

        Ok(is_new)
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        if items.is_empty() {
            return Ok(0);
        }

        let mut seen = HashSet::with_capacity(items.len());
        let mut unique: Vec<(Hash, Vec<u8>)> = Vec::with_capacity(items.len());
        for (hash, data) in items {
            if seen.insert(hash) {
                unique.push((hash, data));
            }
        }

        let unique_hashes: Vec<Hash> = unique.iter().map(|(h, _)| *h).collect();
        let present = self.local.has_committed_many(&unique_hashes).await?;

        let mut new_for_local = Vec::new();
        let mut new_for_s3 = Vec::new();
        for ((hash, data), exists) in unique.into_iter().zip(present) {
            if !exists {
                new_for_s3.push((hash, data.clone()));
                new_for_local.push((hash, data));
            }
        }
        if new_for_local.is_empty() {
            return Ok(0);
        }

        let inserted = self.local.put_many(new_for_local).await?;
        for (hash, data) in new_for_s3 {
            self.queue_upload(hash, data).await;
        }
        Ok(inserted)
    }

    async fn put_many_optimistic(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        if items.is_empty() {
            return Ok(0);
        }

        let mut seen = HashSet::with_capacity(items.len());
        let mut unique: Vec<(Hash, Vec<u8>)> = Vec::with_capacity(items.len());
        for (hash, data) in items {
            if seen.insert(hash) {
                unique.push((hash, data));
            }
        }

        let unique_hashes: Vec<Hash> = unique.iter().map(|(h, _)| *h).collect();
        let present = self.local.has_committed_many(&unique_hashes).await?;

        let mut new_for_local = Vec::new();
        let mut new_for_s3 = Vec::new();
        for ((hash, data), exists) in unique.into_iter().zip(present) {
            if !exists {
                new_for_s3.push((hash, data.clone()));
                new_for_local.push((hash, data));
            }
        }
        if new_for_local.is_empty() {
            return Ok(0);
        }

        let inserted = self.local.put_many_optimistic(new_for_local).await?;
        for (hash, data) in new_for_s3 {
            self.queue_upload(hash, data).await;
        }
        Ok(inserted)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        // Try local first
        if let Some(data) = self.local.get(hash).await? {
            return Ok(Some(data));
        }

        // Fall back to S3 with in-flight coalescing
        self.fetch_from_s3_and_cache(hash).await
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = self.local.get_many(hashes).await?;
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
        let mut fetched_for_cache: Vec<(Hash, Vec<u8>)> = Vec::new();
        let mut fetched_map: HashMap<Hash, Arc<Vec<u8>>> = HashMap::new();

        // Bounded concurrent coalesced S3 fetches without cloning self
        let mut iter = unique_missing.into_iter();
        let mut join_set: JoinSet<(Hash, Result<Option<Arc<Vec<u8>>>, S3StoreError>, bool)> =
            JoinSet::new();

        let s3_client = self.s3_client.clone();
        let bucket = self.bucket.clone();
        let prefix = self.prefix.clone();
        let in_flight_gets = Arc::clone(&self.in_flight_gets);

        let spawn_fetch = |join_set: &mut JoinSet<_>, hash: Hash| {
            let s3_client = s3_client.clone();
            let bucket = bucket.clone();
            let prefix = prefix.clone();
            let in_flight_gets = Arc::clone(&in_flight_gets);
            join_set.spawn(async move {
                let (res, is_leader) =
                    fetch_object_coalesced(&in_flight_gets, &s3_client, &bucket, &prefix, hash)
                        .await;
                (hash, res, is_leader)
            });
        };

        for _ in 0..MAX_FETCH_CONCURRENCY {
            if let Some(hash) = iter.next() {
                spawn_fetch(&mut join_set, hash);
            } else {
                break;
            }
        }

        while let Some(joined) = join_set.join_next().await {
            if let Some(next_hash) = iter.next() {
                spawn_fetch(&mut join_set, next_hash);
            }
            if let Ok((hash, outcome, is_leader)) = joined {
                match outcome {
                    Ok(Some(shared)) => {
                        if is_leader {
                            fetched_for_cache.push((hash, (*shared).clone()));
                        }
                        fetched_map.insert(hash, shared);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!(
                            "S3 batch fetch failed for {}, returning None: {}",
                            to_hex(&hash),
                            e
                        );
                    }
                }
            }
        }

        if !fetched_for_cache.is_empty() {
            let _ = self.local.put_many(fetched_for_cache).await;
        }

        for (hash, indices) in missing_by_hash {
            if let Some(shared) = fetched_map.remove(&hash) {
                let mut iter = indices.into_iter().peekable();
                while let Some(idx) = iter.next() {
                    if iter.peek().is_none() {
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
        if let Some(data) = self.local.get_range(hash, start, end_inclusive).await? {
            return Ok(Some(data));
        }

        let Some(data) = self.fetch_from_s3_and_cache(hash).await? else {
            return Ok(None);
        };
        Ok(Some(slice_blob_range(&data, start, end_inclusive)?))
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        if let Some(size) = self.local.blob_size(hash).await? {
            return Ok(Some(size));
        }

        match self.head_size_in_s3(hash).await {
            Ok(Some(size)) => Ok(Some(size)),
            Ok(None) => Ok(None),
            Err(e) => {
                warn!("S3 head size check failed, returning None: {}", e);
                Ok(None)
            }
        }
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        // Check local first
        if self.local.has(hash).await? {
            return Ok(true);
        }

        // Check S3
        match self.exists_in_s3(hash).await {
            Ok(exists) => Ok(exists),
            Err(e) => {
                warn!("S3 exists check failed, returning false: {}", e);
                Ok(false)
            }
        }
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = self.local.has_committed_many(hashes).await?;
        let mut missing_by_hash: HashMap<Hash, Vec<usize>> = HashMap::new();
        for (idx, (hash, &present)) in hashes.iter().zip(&results).enumerate() {
            if !present {
                missing_by_hash.entry(*hash).or_default().push(idx);
            }
        }
        if missing_by_hash.is_empty() {
            return Ok(results);
        }

        let unique_missing: Vec<Hash> = missing_by_hash.keys().copied().collect();
        let mut iter = unique_missing.into_iter();
        let mut join_set: JoinSet<(Hash, bool)> = JoinSet::new();
        let s3_client = self.s3_client.clone();
        let bucket = self.bucket.clone();
        let prefix = self.prefix.clone();

        let spawn_head = |join_set: &mut JoinSet<(Hash, bool)>, hash: Hash| {
            let s3_client = s3_client.clone();
            let bucket = bucket.clone();
            let key = format!("{}{}", prefix, to_hex(&hash));
            join_set.spawn(async move {
                let exists = match s3_client
                    .head_object()
                    .bucket(&bucket)
                    .key(&key)
                    .send()
                    .await
                {
                    Ok(_) => true,
                    Err(e) => {
                        let service_err = e.into_service_error();
                        if !service_err.is_not_found() {
                            warn!("S3 batch exists check failed: {}", service_err);
                        }
                        false
                    }
                };
                (hash, exists)
            });
        };

        for _ in 0..MAX_FETCH_CONCURRENCY {
            if let Some(hash) = iter.next() {
                spawn_head(&mut join_set, hash);
            } else {
                break;
            }
        }

        while let Some(joined) = join_set.join_next().await {
            if let Some(next_hash) = iter.next() {
                spawn_head(&mut join_set, next_hash);
            }
            if let Ok((hash, true)) = joined {
                if let Some(indices) = missing_by_hash.get(&hash) {
                    for &idx in indices {
                        results[idx] = true;
                    }
                }
            }
        }

        Ok(results)
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        // Delete locally
        let deleted = self.local.delete(hash).await?;

        // Queue S3 deletion in background
        self.queue_delete_batch(vec![*hash]).await;

        Ok(deleted)
    }

    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        if hashes.is_empty() {
            return Ok(0);
        }

        let mut seen = HashSet::with_capacity(hashes.len());
        let mut unique = Vec::with_capacity(hashes.len());
        for hash in hashes {
            if seen.insert(hash) {
                unique.push(hash);
            }
        }

        let deleted = self.local.delete_many(unique.clone()).await?;
        self.queue_delete_batch(unique).await;
        Ok(deleted)
    }

    fn set_max_bytes(&self, max: u64) {
        self.local.set_max_bytes(max);
    }

    fn max_bytes(&self) -> Option<u64> {
        self.local.max_bytes()
    }

    async fn stats(&self) -> StoreStats {
        self.local.stats().await
    }

    async fn evict_if_needed(&self) -> Result<u64, StoreError> {
        self.local.evict_if_needed().await
    }

    async fn pin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.local.pin(hash).await
    }

    async fn unpin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.local.unpin(hash).await
    }

    fn pin_count(&self, hash: &Hash) -> u32 {
        self.local.pin_count(hash)
    }
}

async fn fetch_object_coalesced(
    in_flight_gets: &Arc<InFlightGetMap>,
    s3_client: &S3Client,
    bucket: &str,
    prefix: &str,
    hash: Hash,
) -> (Result<Option<Arc<Vec<u8>>>, S3StoreError>, bool) {
    enum Role {
        Leader(watch::Sender<Option<InFlightGetOutcome>>),
        Waiter(watch::Receiver<Option<InFlightGetOutcome>>),
    }

    let role = {
        let mut map = in_flight_gets.lock().unwrap();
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
                map: Arc::clone(in_flight_gets),
                hash,
            };
            let outcome = fetch_object_verified(s3_client, bucket, prefix, &hash).await;
            let shared = match outcome {
                Ok(Some(bytes)) => Ok(Some(Arc::new(bytes))),
                Ok(None) => Ok(None),
                Err(err) => Err(err.to_string()),
            };
            let _ = tx.send(Some(shared.clone()));
            (shared.map_err(S3StoreError::S3), true)
        }
        Role::Waiter(mut rx) => {
            let waited: Option<InFlightGetOutcome> = {
                match rx.wait_for(|v| v.is_some()).await {
                    Ok(guard) => guard.as_ref().cloned(),
                    Err(_) => None,
                }
            };
            match waited {
                Some(outcome) => (outcome.map_err(S3StoreError::S3), false),
                None => match fetch_object_verified(s3_client, bucket, prefix, &hash).await {
                    Ok(Some(bytes)) => (Ok(Some(Arc::new(bytes))), true),
                    Ok(None) => (Ok(None), true),
                    Err(err) => (Err(err), true),
                },
            }
        }
    }
}

async fn fetch_object_verified(
    s3_client: &S3Client,
    bucket: &str,
    prefix: &str,
    hash: &Hash,
) -> Result<Option<Vec<u8>>, S3StoreError> {
    let key = format!("{}{}", prefix, to_hex(hash));

    match s3_client.get_object().bucket(bucket).key(&key).send().await {
        Ok(output) => {
            let data = output
                .body
                .collect()
                .await
                .map_err(|e| S3StoreError::S3(format!("Failed to read body: {}", e)))?;
            let bytes = data.into_bytes().to_vec();
            if hashtree_core::sha256(&bytes) != *hash {
                return Err(S3StoreError::S3(format!(
                    "S3 content hash mismatch for {}",
                    to_hex(hash)
                )));
            }
            Ok(Some(bytes))
        }
        Err(e) => {
            let service_err = e.into_service_error();
            if service_err.is_no_such_key() {
                Ok(None)
            } else {
                Err(S3StoreError::S3(format!("S3 get failed: {}", service_err)))
            }
        }
    }
}

/// S3 store specific errors
#[derive(Debug, thiserror::Error)]
pub enum S3StoreError {
    #[error("S3 error: {0}")]
    S3(String),
    #[error("Configuration error: {0}")]
    Config(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::hash::sha256;

    #[test]
    fn test_s3_key_generation() {
        // Just test that prefix is applied correctly
        let prefix = "blobs/";
        let hash = sha256(b"test");
        let key = format!("{}{}", prefix, to_hex(&hash));
        assert!(key.starts_with("blobs/"));
        assert_eq!(key.len(), 6 + 64); // "blobs/" + 64 hex chars
    }

    #[test]
    fn test_s3_config() {
        let config = S3Config {
            bucket: "test-bucket".to_string(),
            prefix: Some("data/".to_string()),
            region: Some("us-east-1".to_string()),
            endpoint: None,
        };

        assert_eq!(config.bucket, "test-bucket");
        assert_eq!(config.prefix, Some("data/".to_string()));
    }

    #[tokio::test]
    async fn test_s3_store_batch_head_coalescing_and_delete_objects() {
        use hashtree_core::store::MemoryStore;
        use std::sync::atomic::Ordering;

        std::env::set_var("AWS_ACCESS_KEY_ID", "test");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
        std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");

        let (endpoint, objects, get_count, head_count, put_count, delete_req_count) =
            spawn_mock_s3_server(2).await;
        let local = Arc::new(MemoryStore::new());
        let s3 = Arc::new(
            S3Store::new(
                Arc::clone(&local),
                S3Config {
                    bucket: "test-bucket".into(),
                    prefix: Some("blobs/".into()),
                    region: Some("us-east-1".into()),
                    endpoint: Some(endpoint),
                },
            )
            .await
            .unwrap(),
        );

        let items: Vec<(Hash, Vec<u8>)> = (0..12)
            .map(|i| {
                let mut data = vec![i as u8; 2048];
                data[0] = i as u8;
                (sha256(&data), data)
            })
            .collect();
        let hashes: Vec<Hash> = items.iter().map(|(h, _)| *h).collect();

        assert!(s3.supports_batch_get());
        assert_eq!(s3.put_many(items.clone()).await.unwrap(), 12);
        // Re-putting duplicates inserts 0 and issues no extra uploads
        assert_eq!(s3.put_many(items.clone()).await.unwrap(), 0);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while put_count.load(Ordering::Relaxed) < 12 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(put_count.load(Ordering::Relaxed), 12);

        // blob_size on cold miss must use HEAD, not GET
        local.clear();
        get_count.store(0, Ordering::Relaxed);
        head_count.store(0, Ordering::Relaxed);
        assert_eq!(s3.blob_size(&hashes[0]).await.unwrap(), Some(2048));
        assert_eq!(get_count.load(Ordering::Relaxed), 0);
        assert_eq!(head_count.load(Ordering::Relaxed), 1);

        // has_committed_many checks S3 via HEAD
        let missing_hash = sha256(b"not-present-anywhere");
        let present = s3
            .has_committed_many(&[hashes[0], missing_hash, hashes[1]])
            .await
            .unwrap();
        assert_eq!(present, vec![true, false, true]);

        // Coalesced concurrent GETs issue only 1 S3 GET
        local.clear();
        get_count.store(0, Ordering::Relaxed);
        let h0 = hashes[0];
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let s = Arc::clone(&s3);
            tasks.push(tokio::spawn(async move { s.get(&h0).await.unwrap() }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap().as_deref(), Some(items[0].1.as_slice()));
        }
        assert_eq!(get_count.load(Ordering::Relaxed), 1);

        // get_many fetches cold misses and caches them locally
        local.clear();
        let got = s3
            .get_many(&[hashes[2], missing_hash, hashes[2], hashes[3]])
            .await
            .unwrap();
        assert_eq!(got[0].as_deref(), Some(items[2].1.as_slice()));
        assert_eq!(got[1], None);
        assert_eq!(got[2].as_deref(), Some(items[2].1.as_slice()));
        assert_eq!(got[3].as_deref(), Some(items[3].1.as_slice()));
        assert!(local.has(&hashes[2]).await.unwrap());
        assert!(local.has(&hashes[3]).await.unwrap());

        // delete_many batches S3 DeleteObjects into 1 HTTP request
        delete_req_count.store(0, Ordering::Relaxed);
        let deleted = s3.delete_many(hashes.clone()).await.unwrap();
        assert_eq!(deleted, 2); // only hashes[2] and hashes[3] were in local
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !objects.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(objects.lock().unwrap().is_empty());
        assert_eq!(delete_req_count.load(Ordering::Relaxed), 1);
    }

    async fn spawn_mock_s3_server(
        latency_ms: u64,
    ) -> (
        String,
        Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let objects = Arc::new(std::sync::Mutex::new(HashMap::<String, Vec<u8>>::new()));
        let get_count = Arc::new(AtomicUsize::new(0));
        let head_count = Arc::new(AtomicUsize::new(0));
        let put_count = Arc::new(AtomicUsize::new(0));
        let delete_req_count = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let o = Arc::clone(&objects);
        let gc = Arc::clone(&get_count);
        let hc = Arc::clone(&head_count);
        let pc = Arc::clone(&put_count);
        let dc = Arc::clone(&delete_req_count);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let o = Arc::clone(&o);
                let gc = Arc::clone(&gc);
                let hc = Arc::clone(&hc);
                let pc = Arc::clone(&pc);
                let dc = Arc::clone(&dc);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(8192);
                    loop {
                        let mut tmp = [0u8; 4096];
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                            match stream.read(&mut tmp).await {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        };
                        let Some(header_end) = header_end else {
                            break;
                        };
                        let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let mut lines = header_str.lines();
                        let Some(req_line) = lines.next() else {
                            break;
                        };
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let target = parts.next().unwrap_or("/");
                        let mut content_length = 0usize;
                        let mut is_chunked = false;
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                } else if k.eq_ignore_ascii_case("transfer-encoding")
                                    && v.to_ascii_lowercase().contains("chunked")
                                {
                                    is_chunked = true;
                                }
                            }
                        }

                        let body = if is_chunked {
                            buf.drain(..header_end);
                            let mut decoded = Vec::new();
                            loop {
                                let line_end = loop {
                                    if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                                        break Some(pos);
                                    }
                                    match stream.read(&mut tmp).await {
                                        Ok(0) | Err(_) => break None,
                                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                    }
                                };
                                let Some(line_end) = line_end else {
                                    break;
                                };
                                let size_line =
                                    String::from_utf8_lossy(&buf[..line_end]).to_string();
                                let size_hex = size_line.split(';').next().unwrap_or("").trim();
                                let chunk_size = usize::from_str_radix(size_hex, 16).unwrap_or(0);
                                buf.drain(..line_end + 2);
                                if chunk_size == 0 {
                                    while buf.len() < 2 {
                                        match stream.read(&mut tmp).await {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                        }
                                    }
                                    if buf.len() >= 2 {
                                        buf.drain(..2);
                                    }
                                    break;
                                }
                                while buf.len() < chunk_size + 2 {
                                    match stream.read(&mut tmp).await {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                    }
                                }
                                decoded.extend_from_slice(&buf[..chunk_size]);
                                buf.drain(..chunk_size + 2);
                            }
                            decoded
                        } else {
                            while buf.len() < header_end + content_length {
                                match stream.read(&mut tmp).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }
                            let body = buf[header_end..header_end + content_length].to_vec();
                            buf.drain(..header_end + content_length);
                            body
                        };

                        if latency_ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(latency_ms)).await;
                        }

                        let (path_only, query) = target.split_once('?').unwrap_or((target, ""));
                        let key = path_only.trim_start_matches('/').to_string();

                        let resp = match method {
                            "PUT" => {
                                pc.fetch_add(1, Ordering::Relaxed);
                                o.lock().unwrap().insert(key, body);
                                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nETag: \"ok\"\r\n\r\n"
                                    .to_vec()
                            }
                            "GET" => {
                                gc.fetch_add(1, Ordering::Relaxed);
                                if let Some(val) = o.lock().unwrap().get(&key).cloned() {
                                    let mut r = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                                        val.len()
                                    )
                                    .into_bytes();
                                    r.extend_from_slice(&val);
                                    r
                                } else {
                                    let xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>NoSuchKey</Code><Message>Not Found</Message></Error>";
                                    let mut r = format!(
                                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n",
                                        xml.len()
                                    )
                                    .into_bytes();
                                    r.extend_from_slice(xml);
                                    r
                                }
                            }
                            "HEAD" => {
                                hc.fetch_add(1, Ordering::Relaxed);
                                if let Some(len) = o.lock().unwrap().get(&key).map(|v| v.len()) {
                                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", len)
                                        .into_bytes()
                                } else {
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()
                                }
                            }
                            "DELETE" => {
                                dc.fetch_add(1, Ordering::Relaxed);
                                o.lock().unwrap().remove(&key);
                                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".to_vec()
                            }
                            "POST" if query.contains("delete") => {
                                dc.fetch_add(1, Ordering::Relaxed);
                                let xml_str = String::from_utf8_lossy(&body);
                                let bucket_prefix = format!("{}/", key.trim_end_matches('/'));
                                let mut deleted_xml = String::from(
                                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteResult>",
                                );
                                let mut rest = xml_str.as_ref();
                                let mut map = o.lock().unwrap();
                                while let Some(start) = rest.find("<Key>") {
                                    let after = &rest[start + 5..];
                                    let Some(end) = after.find("</Key>") else {
                                        break;
                                    };
                                    let obj_key = &after[..end];
                                    map.remove(&format!("{bucket_prefix}{obj_key}"));
                                    deleted_xml.push_str("<Deleted><Key>");
                                    deleted_xml.push_str(obj_key);
                                    deleted_xml.push_str("</Key></Deleted>");
                                    rest = &after[end + 6..];
                                }
                                drop(map);
                                deleted_xml.push_str("</DeleteResult>");
                                let bytes = deleted_xml.into_bytes();
                                let mut r = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n",
                                    bytes.len()
                                )
                                .into_bytes();
                                r.extend_from_slice(&bytes);
                                r
                            }
                            _ => b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n"
                                .to_vec(),
                        };

                        if stream.write_all(&resp).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        (
            format!("http://{addr}"),
            objects,
            get_count,
            head_count,
            put_count,
            delete_req_count,
        )
    }

    #[tokio::test]
    #[ignore = "benchmark for S3Store against local mock S3 server"]
    async fn bench_s3_store_mock() {
        use hashtree_core::store::MemoryStore;
        use std::sync::atomic::Ordering;

        std::env::set_var("AWS_ACCESS_KEY_ID", "test");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
        std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");

        let (endpoint, objects, get_count, head_count, put_count, delete_req_count) =
            spawn_mock_s3_server(3).await;
        let local = Arc::new(MemoryStore::new());
        let s3 = Arc::new(
            S3Store::new(
                Arc::clone(&local),
                S3Config {
                    bucket: "test-bucket".into(),
                    prefix: Some("blobs/".into()),
                    region: Some("us-east-1".into()),
                    endpoint: Some(endpoint),
                },
            )
            .await
            .unwrap(),
        );

        let n = 64usize;
        let items: Vec<(Hash, Vec<u8>)> = (0..n)
            .map(|i| {
                let mut data = vec![(i & 0xff) as u8; 16 * 1024];
                data[..8].copy_from_slice(&(i as u64).to_le_bytes());
                (sha256(&data), data)
            })
            .collect();
        let hashes: Vec<Hash> = items.iter().map(|(h, _)| *h).collect();

        // 1. Background upload drain of 64 blobs
        let t_up = std::time::Instant::now();
        s3.put_many(items.clone()).await.unwrap();
        while put_count.load(Ordering::Relaxed) < n {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let upload_drain_ms = t_up.elapsed().as_secs_f64() * 1000.0;

        // 2. Cold blob_size for 32 blobs
        local.clear();
        get_count.store(0, Ordering::Relaxed);
        head_count.store(0, Ordering::Relaxed);
        let t_size = std::time::Instant::now();
        for h in &hashes[..32] {
            assert_eq!(s3.blob_size(h).await.unwrap(), Some(16 * 1024));
        }
        let blob_size_32_ms = t_size.elapsed().as_secs_f64() * 1000.0;
        let size_gets = get_count.load(Ordering::Relaxed);
        let size_heads = head_count.load(Ordering::Relaxed);

        // 3. Cold get_many of 64 blobs
        local.clear();
        get_count.store(0, Ordering::Relaxed);
        let t_get = std::time::Instant::now();
        let got = s3.get_many(&hashes).await.unwrap();
        let get_many_64_ms = t_get.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(got.iter().filter(|v| v.is_some()).count(), n);

        // 4. Coalesced 16 concurrent gets of same cold blob
        local.clear();
        get_count.store(0, Ordering::Relaxed);
        let target = hashes[0];
        let mut futs = Vec::new();
        for _ in 0..16 {
            let s3c = Arc::clone(&s3);
            futs.push(tokio::spawn(async move { s3c.get(&target).await.unwrap() }));
        }
        for f in futs {
            assert!(f.await.unwrap().is_some());
        }
        let coalesced_16_gets = get_count.load(Ordering::Relaxed);

        // 5. Delete 64 blobs
        delete_req_count.store(0, Ordering::Relaxed);
        let t_del = std::time::Instant::now();
        s3.delete_many(hashes.clone()).await.unwrap();
        while !objects.lock().unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let delete_drain_ms = t_del.elapsed().as_secs_f64() * 1000.0;
        let del_reqs = delete_req_count.load(Ordering::Relaxed);

        println!(
            "BENCH_S3 upload_64_ms={upload_drain_ms:.2} blob_size_32_ms={blob_size_32_ms:.2} \
             (gets={size_gets},heads={size_heads}) get_many_64_ms={get_many_64_ms:.2} \
             coalesced_16_gets={coalesced_16_gets} delete_64_ms={delete_drain_ms:.2} \
             (del_reqs={del_reqs})"
        );
    }
}
