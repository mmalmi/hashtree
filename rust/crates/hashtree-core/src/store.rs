//! Content-addressed key-value store interfaces and implementations

use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use crate::types::Hash;

/// Return a byte range from an in-memory blob.
///
/// `end_inclusive` follows HTTP/storage range conventions. Out-of-bounds ranges
/// return an empty or clamped slice instead of an error.
pub fn slice_blob_range(
    data: &[u8],
    start: u64,
    end_inclusive: u64,
) -> Result<Vec<u8>, StoreError> {
    if data.is_empty() || end_inclusive < start {
        return Ok(Vec::new());
    }

    let len = data.len() as u64;
    if start >= len {
        return Ok(Vec::new());
    }

    let actual_end = end_inclusive.min(len - 1);
    let start = usize::try_from(start)
        .map_err(|_| StoreError::Other("blob range start is too large".to_string()))?;
    let end_exclusive = usize::try_from(actual_end.saturating_add(1))
        .map_err(|_| StoreError::Other("blob range end is too large".to_string()))?;

    Ok(data[start..end_exclusive].to_vec())
}

/// Storage statistics
#[derive(Debug, Clone, Default)]
pub struct StoreStats {
    /// Number of items in store
    pub count: u64,
    /// Total bytes stored
    pub bytes: u64,
    /// Number of pinned items
    pub pinned_count: u64,
    /// Bytes used by pinned items
    pub pinned_bytes: u64,
}

/// Result of a batch insert.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PutManyReport {
    /// Number of candidate items passed by the caller, including duplicates.
    pub total: usize,
    /// Number of blobs newly inserted into the store.
    pub inserted: usize,
    /// Logical bytes newly inserted into the store.
    pub inserted_bytes: u64,
    /// Hashes that were newly inserted, in insertion order.
    pub inserted_hashes: Vec<Hash>,
}

/// Content-addressed key-value store interface
#[async_trait]
pub trait Store: Send + Sync {
    /// Store data by its hash
    /// Returns true if newly stored, false if already existed
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError>;

    /// Store multiple blobs.
    /// Returns the number of newly stored items.
    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        let mut inserted = 0usize;
        for (hash, data) in items {
            if self.put(hash, data).await? {
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    /// Store a locally generated content-addressed batch without requiring an
    /// implementation to reread bytes for hashes it already tracks.
    ///
    /// Callers must provide bytes matching every hash. The default keeps the
    /// ordinary verified batch behavior; stores with an authenticated local
    /// location catalog may override this to skip known hashes cheaply.
    async fn put_many_optimistic(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.put_many(items).await
    }

    /// Flush writes retained by an overlay store.
    ///
    /// Ordinary stores write through and keep the default no-op. Buffered
    /// stores override this so callers that build several independent index
    /// projections can bound memory without exposing an incomplete root.
    async fn flush_pending(&self) -> Result<usize, StoreError> {
        Ok(0)
    }

    /// Flush at an intermediate memory boundary. Buffered stores may retain a
    /// bounded amount between boundaries; callers must still explicitly flush
    /// all pending writes before returning a committed root.
    async fn flush_pending_if_needed(&self) -> Result<usize, StoreError> {
        self.flush_pending().await
    }

    /// Whether streaming writers should pass each chunk directly to `put`
    /// instead of buffering a multi-megabyte batch in memory (for example,
    /// discard-only hashing stores).
    fn prefers_unbatched_puts(&self) -> bool {
        false
    }

    /// Retrieve data by hash
    /// Returns data or None if not found
    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError>;

    /// Whether this store provides a native batched/sorted `get_many`
    /// implementation that outperforms parallel single-key `get` calls.
    fn supports_batch_get(&self) -> bool {
        false
    }

    /// Retrieve multiple blobs by hash, preserving caller order.
    ///
    /// Local storage backends should override this to resolve metadata in
    /// sorted key order and read pack ranges sequentially.
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let mut results = Vec::with_capacity(hashes.len());
        for hash in hashes {
            results.push(self.get(hash).await?);
        }
        Ok(results)
    }

    /// Retrieve a byte range from a blob by hash.
    ///
    /// `end_inclusive` is inclusive, matching HTTP range requests and the sync
    /// filesystem/LMDB storage primitives. Implementations may override this to
    /// avoid loading whole blobs.
    async fn get_range(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(data) = self.get(hash).await? else {
            return Ok(None);
        };
        Ok(Some(slice_blob_range(&data, start, end_inclusive)?))
    }

    /// Return the stored blob size in bytes.
    ///
    /// The default implementation reads the blob. Backends with metadata should
    /// override this to answer without loading payload bytes.
    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        Ok(self.get(hash).await?.map(|data| data.len() as u64))
    }

    /// Check if hash exists
    async fn has(&self, hash: &Hash) -> Result<bool, StoreError>;

    /// Batch check whether each hash is already durably committed (or buffered
    /// in a write-back layer) without requiring full payload reads.
    ///
    /// Backends that track transient states (such as pool `Pending` writes)
    /// must return `false` for uncommitted/transient entries so repair paths
    /// still run. Defaults to calling `has` per hash.
    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        let mut results = Vec::with_capacity(hashes.len());
        for hash in hashes {
            results.push(self.has(hash).await?);
        }
        Ok(results)
    }

    /// Delete by hash
    /// Returns true if deleted, false if didn't exist
    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError>;

    /// Delete multiple hashes and return the number that existed.
    ///
    /// Persistent stores should override this to use one bounded transaction
    /// rather than forcing one durability barrier per hash.
    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        let mut deleted = 0usize;
        for hash in hashes {
            if self.delete(&hash).await? {
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    // ========================================================================
    // Optional: Storage limits and eviction (default no-op implementations)
    // ========================================================================

    /// Set maximum storage size in bytes. 0 = unlimited.
    fn set_max_bytes(&self, _max: u64) {}

    /// Get maximum storage size. None = unlimited.
    fn max_bytes(&self) -> Option<u64> {
        None
    }

    /// Get storage statistics
    async fn stats(&self) -> StoreStats {
        StoreStats::default()
    }

    /// Evict unpinned items if over storage limit.
    /// Returns number of bytes freed.
    async fn evict_if_needed(&self) -> Result<u64, StoreError> {
        Ok(0)
    }

    // ========================================================================
    // Optional: Pinning (default no-op implementations)
    // ========================================================================

    /// Pin a hash (increment ref count). Pinned items are not evicted.
    async fn pin(&self, _hash: &Hash) -> Result<(), StoreError> {
        Ok(())
    }

    /// Unpin a hash (decrement ref count). Item can be evicted when count reaches 0.
    async fn unpin(&self, _hash: &Hash) -> Result<(), StoreError> {
        Ok(())
    }

    /// Get pin count for a hash. 0 = not pinned.
    fn pin_count(&self, _hash: &Hash) -> u32 {
        0
    }

    /// Check if hash is pinned (pin count > 0)
    fn is_pinned(&self, hash: &Hash) -> bool {
        self.pin_count(hash) > 0
    }
}

/// Store error type
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Store error: {0}")]
    Other(String),
}

#[derive(Debug, Default)]
struct BufferedStoreInner {
    pending: HashMap<Hash, Vec<u8>>,
    order: Vec<Hash>,
    pending_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
struct BufferedStoreOptions {
    check_base_on_put: bool,
    flush_threshold_bytes: usize,
}

impl Default for BufferedStoreOptions {
    fn default() -> Self {
        Self {
            check_base_on_put: true,
            flush_threshold_bytes: 0,
        }
    }
}

/// Buffered overlay store that keeps writes in memory until flushed.
#[derive(Debug, Clone)]
pub struct BufferedStore<S: Store> {
    base: Arc<S>,
    inner: Arc<RwLock<BufferedStoreInner>>,
    options: BufferedStoreOptions,
}

impl<S: Store> BufferedStore<S> {
    pub fn new(base: Arc<S>) -> Self {
        Self::with_options(base, BufferedStoreOptions::default())
    }

    pub fn new_optimistic(base: Arc<S>) -> Self {
        Self::with_options(
            base,
            BufferedStoreOptions {
                check_base_on_put: false,
                flush_threshold_bytes: 0,
            },
        )
    }

    fn with_options(base: Arc<S>, options: BufferedStoreOptions) -> Self {
        Self {
            base,
            inner: Arc::new(RwLock::new(BufferedStoreInner::default())),
            options,
        }
    }

    /// Coalesce intermediate flush hints below this payload threshold. This
    /// bounds retention between hints, not within one caller operation; an
    /// operation may exceed the threshold. `flush` and `flush_pending` always
    /// flush everything, including below-threshold writes.
    pub fn with_flush_threshold(mut self, bytes: usize) -> Self {
        self.options.flush_threshold_bytes = bytes;
        self
    }

    pub async fn flush(&self) -> Result<usize, StoreError> {
        let items = {
            let mut inner = self.inner.write().unwrap();
            if inner.order.is_empty() {
                return Ok(0);
            }

            let order = std::mem::take(&mut inner.order);
            inner.pending_bytes = 0;
            let mut items = Vec::with_capacity(order.len());
            for hash in order {
                if let Some(data) = inner.pending.remove(&hash) {
                    items.push((hash, data));
                }
            }
            items
        };

        if self.options.check_base_on_put {
            self.base.put_many(items).await
        } else {
            self.base.put_many_optimistic(items).await
        }
    }
}

#[async_trait]
impl<S: Store> Store for BufferedStore<S> {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        {
            let inner = self.inner.read().unwrap();
            if inner.pending.contains_key(&hash) {
                return Ok(false);
            }
        }

        if self.options.check_base_on_put && self.base.has(&hash).await? {
            return Ok(false);
        }

        let mut inner = self.inner.write().unwrap();
        if inner.pending.contains_key(&hash) {
            return Ok(false);
        }
        inner.order.push(hash);
        inner.pending_bytes += data.len();
        inner.pending.insert(hash, data);
        Ok(true)
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        if items.is_empty() {
            return Ok(0);
        }

        if !self.options.check_base_on_put {
            let mut inserted = 0usize;
            let mut inner = self.inner.write().unwrap();
            inner.pending.reserve(items.len());
            inner.order.reserve(items.len());
            for (hash, data) in items {
                if inner.pending.contains_key(&hash) {
                    continue;
                }
                inner.order.push(hash);
                inner.pending_bytes += data.len();
                inner.pending.insert(hash, data);
                inserted += 1;
            }
            return Ok(inserted);
        }

        // Deduplicate intra-batch and skip hashes already pending under one read lock.
        let mut seen = HashSet::with_capacity(items.len());
        let mut candidates: Vec<(Hash, Vec<u8>)> = Vec::with_capacity(items.len());
        {
            let inner = self.inner.read().unwrap();
            for (hash, data) in items {
                if seen.insert(hash) && !inner.pending.contains_key(&hash) {
                    candidates.push((hash, data));
                }
            }
        }
        if candidates.is_empty() {
            return Ok(0);
        }

        let candidate_hashes: Vec<Hash> = candidates.iter().map(|(h, _)| *h).collect();
        let present = self.base.has_committed_many(&candidate_hashes).await?;

        let mut inserted = 0usize;
        let mut inner = self.inner.write().unwrap();
        for ((hash, data), exists_in_base) in candidates.into_iter().zip(present) {
            if exists_in_base || inner.pending.contains_key(&hash) {
                continue;
            }
            inner.order.push(hash);
            inner.pending_bytes += data.len();
            inner.pending.insert(hash, data);
            inserted += 1;
        }
        Ok(inserted)
    }

    async fn put_many_optimistic(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.put_many(items).await
    }

    async fn flush_pending(&self) -> Result<usize, StoreError> {
        BufferedStore::flush(self).await
    }

    async fn flush_pending_if_needed(&self) -> Result<usize, StoreError> {
        if self.inner.read().unwrap().pending_bytes < self.options.flush_threshold_bytes {
            return Ok(0);
        }
        self.flush().await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(data) = self.inner.read().unwrap().pending.get(hash).cloned() {
            return Ok(Some(data));
        }
        self.base.get(hash).await
    }

    fn supports_batch_get(&self) -> bool {
        self.base.supports_batch_get()
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let mut results: Vec<Option<Vec<u8>>> = vec![None; hashes.len()];
        let mut missing_indices = Vec::new();
        let mut missing_hashes = Vec::new();
        {
            let inner = self.inner.read().unwrap();
            for (idx, hash) in hashes.iter().enumerate() {
                if let Some(data) = inner.pending.get(hash) {
                    results[idx] = Some(data.clone());
                } else {
                    missing_indices.push(idx);
                    missing_hashes.push(*hash);
                }
            }
        }
        if !missing_hashes.is_empty() {
            let base_results = self.base.get_many(&missing_hashes).await?;
            for (idx, value) in missing_indices.into_iter().zip(base_results) {
                results[idx] = value;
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
        let pending = {
            let inner = self.inner.read().unwrap();
            inner
                .pending
                .get(hash)
                .map(|data| slice_blob_range(data, start, end_inclusive))
                .transpose()?
        };
        if pending.is_some() {
            return Ok(pending);
        }
        self.base.get_range(hash, start, end_inclusive).await
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        if let Some(size) = self
            .inner
            .read()
            .unwrap()
            .pending
            .get(hash)
            .map(|data| data.len() as u64)
        {
            return Ok(Some(size));
        }
        self.base.blob_size(hash).await
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        if self.inner.read().unwrap().pending.contains_key(hash) {
            return Ok(true);
        }
        self.base.has(hash).await
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let mut results = vec![false; hashes.len()];
        let mut missing_indices = Vec::new();
        let mut missing_hashes = Vec::new();
        {
            let inner = self.inner.read().unwrap();
            for (idx, hash) in hashes.iter().enumerate() {
                if inner.pending.contains_key(hash) {
                    results[idx] = true;
                } else {
                    missing_indices.push(idx);
                    missing_hashes.push(*hash);
                }
            }
        }
        if !missing_hashes.is_empty() {
            let base_results = self.base.has_committed_many(&missing_hashes).await?;
            for (idx, present) in missing_indices.into_iter().zip(base_results) {
                results[idx] = present;
            }
        }
        Ok(results)
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        let removed = {
            let mut inner = self.inner.write().unwrap();
            let removed = inner.pending.remove(hash);
            if let Some(bytes) = &removed {
                inner.pending_bytes -= bytes.len();
                inner.order.retain(|queued| queued != hash);
            }
            removed
        };

        if removed.is_some() {
            return Ok(true);
        }

        self.base.delete(hash).await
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

        let (removed_pending_count, remaining_for_base, dropped) = {
            let mut inner = self.inner.write().unwrap();
            let mut removed_pending = HashSet::new();
            let mut remaining = Vec::new();
            let mut dropped = Vec::new();
            for hash in unique {
                if let Some(bytes) = inner.pending.remove(&hash) {
                    inner.pending_bytes -= bytes.len();
                    removed_pending.insert(hash);
                    dropped.push(bytes);
                } else {
                    remaining.push(hash);
                }
            }
            if !removed_pending.is_empty() {
                inner
                    .order
                    .retain(|queued| !removed_pending.contains(queued));
            }
            (removed_pending.len(), remaining, dropped)
        };
        drop(dropped);

        let base_deleted = if remaining_for_base.is_empty() {
            0
        } else {
            self.base.delete_many(remaining_for_base).await?
        };
        Ok(removed_pending_count + base_deleted)
    }

    async fn stats(&self) -> StoreStats {
        let mut stats = self.base.stats().await;
        let (pending_count, pending_bytes) = {
            let inner = self.inner.read().unwrap();
            (inner.pending.len() as u64, inner.pending_bytes as u64)
        };
        stats.count += pending_count;
        stats.bytes += pending_bytes;
        stats
    }

    async fn evict_if_needed(&self) -> Result<u64, StoreError> {
        self.base.evict_if_needed().await
    }

    async fn pin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.base.pin(hash).await
    }

    async fn unpin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.base.unpin(hash).await
    }

    fn pin_count(&self, hash: &Hash) -> u32 {
        self.base.pin_count(hash)
    }
}

/// Entry in the memory store with metadata for LRU
#[derive(Debug, Clone)]
struct MemoryEntry {
    data: Vec<u8>,
    /// Insertion order for LRU (lower = older)
    order: u64,
}

/// Internal state for MemoryStore
#[derive(Debug, Default)]
struct MemoryStoreInner {
    data: HashMap<Hash, MemoryEntry>,
    pins: HashMap<Hash, u32>,
    total_bytes: u64,
    next_order: u64,
    max_bytes: Option<u64>,
}

/// In-memory content-addressed store with LRU eviction and pinning
#[derive(Debug, Clone, Default)]
pub struct MemoryStore {
    inner: Arc<RwLock<MemoryStoreInner>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(MemoryStoreInner::default())),
        }
    }

    /// Create a new store with a maximum size limit
    pub fn with_max_bytes(max_bytes: u64) -> Self {
        Self {
            inner: Arc::new(RwLock::new(MemoryStoreInner {
                max_bytes: if max_bytes > 0 { Some(max_bytes) } else { None },
                ..Default::default()
            })),
        }
    }

    /// Get number of stored items
    pub fn size(&self) -> usize {
        self.inner.read().unwrap().data.len()
    }

    /// Get total bytes stored
    pub fn total_bytes(&self) -> usize {
        self.inner.read().unwrap().total_bytes as usize
    }

    /// Clear all data (but not pins)
    pub fn clear(&self) {
        let dropped = {
            let mut inner = self.inner.write().unwrap();
            inner.total_bytes = 0;
            std::mem::take(&mut inner.data)
        };
        drop(dropped);
    }

    /// List all hashes
    pub fn keys(&self) -> Vec<Hash> {
        self.inner.read().unwrap().data.keys().copied().collect()
    }

    /// Evict oldest unpinned entries until under target bytes
    fn evict_to_target(&self, target_bytes: u64) -> u64 {
        let (freed, dropped) = {
            let mut inner = self.inner.write().unwrap();

            let current_bytes = inner.total_bytes;
            if current_bytes <= target_bytes {
                return 0;
            }

            // Collect unpinned entries sorted by order (oldest first)
            let mut unpinned: Vec<(Hash, u64, u64)> = inner
                .data
                .iter()
                .filter(|(key, _)| inner.pins.get(*key).copied().unwrap_or(0) == 0)
                .map(|(key, entry)| (*key, entry.order, entry.data.len() as u64))
                .collect();

            unpinned.sort_unstable_by_key(|(_, order, _)| *order);

            let mut freed = 0u64;
            let to_free = current_bytes - target_bytes;
            let mut dropped = Vec::new();

            for (key, _, size) in unpinned {
                if freed >= to_free {
                    break;
                }
                if let Some(entry) = inner.data.remove(&key) {
                    inner.total_bytes = inner.total_bytes.saturating_sub(size);
                    freed += size;
                    dropped.push(entry);
                }
            }

            (freed, dropped)
        };
        drop(dropped);
        freed
    }
}

#[async_trait]
impl Store for MemoryStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        let mut inner = self.inner.write().unwrap();
        if inner.data.contains_key(&hash) {
            return Ok(false);
        }
        let order = inner.next_order;
        inner.next_order += 1;
        inner.total_bytes += data.len() as u64;
        inner.data.insert(hash, MemoryEntry { data, order });
        Ok(true)
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        if items.is_empty() {
            return Ok(0);
        }
        let mut inserted = 0usize;
        let mut inner = self.inner.write().unwrap();
        inner.data.reserve(items.len());
        for (hash, data) in items {
            if inner.data.contains_key(&hash) {
                continue;
            }
            let order = inner.next_order;
            inner.next_order += 1;
            inner.total_bytes += data.len() as u64;
            inner.data.insert(hash, MemoryEntry { data, order });
            inserted += 1;
        }
        Ok(inserted)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let inner = self.inner.read().unwrap();
        Ok(inner.data.get(hash).map(|e| e.data.clone()))
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_range(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let inner = self.inner.read().unwrap();
        inner
            .data
            .get(hash)
            .map(|entry| slice_blob_range(&entry.data, start, end_inclusive))
            .transpose()
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        let inner = self.inner.read().unwrap();
        Ok(inner.data.get(hash).map(|entry| entry.data.len() as u64))
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        Ok(self.inner.read().unwrap().data.contains_key(hash))
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        let inner = self.inner.read().unwrap();
        Ok(hashes
            .iter()
            .map(|hash| inner.data.contains_key(hash))
            .collect())
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let inner = self.inner.read().unwrap();
        Ok(hashes
            .iter()
            .map(|hash| inner.data.get(hash).map(|e| e.data.clone()))
            .collect())
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        let removed = {
            let mut inner = self.inner.write().unwrap();
            // Also remove pin entry if exists
            inner.pins.remove(hash);
            let removed = inner.data.remove(hash);
            if let Some(entry) = &removed {
                inner.total_bytes = inner.total_bytes.saturating_sub(entry.data.len() as u64);
            }
            removed
        };
        Ok(removed.is_some())
    }

    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        if hashes.is_empty() {
            return Ok(0);
        }
        let (deleted, dropped) = {
            let mut inner = self.inner.write().unwrap();
            let mut deleted = 0usize;
            let mut dropped = Vec::with_capacity(hashes.len());
            for hash in hashes {
                inner.pins.remove(&hash);
                if let Some(entry) = inner.data.remove(&hash) {
                    inner.total_bytes = inner.total_bytes.saturating_sub(entry.data.len() as u64);
                    deleted += 1;
                    dropped.push(entry);
                }
            }
            (deleted, dropped)
        };
        drop(dropped);
        Ok(deleted)
    }

    fn set_max_bytes(&self, max: u64) {
        self.inner.write().unwrap().max_bytes = if max > 0 { Some(max) } else { None };
    }

    fn max_bytes(&self) -> Option<u64> {
        self.inner.read().unwrap().max_bytes
    }

    async fn stats(&self) -> StoreStats {
        let inner = self.inner.read().unwrap();
        let count = inner.data.len() as u64;
        let bytes = inner.total_bytes;
        let mut pinned_count = 0u64;
        let mut pinned_bytes = 0u64;

        if !inner.pins.is_empty() {
            for (hash, &pin_count) in &inner.pins {
                if pin_count > 0 {
                    if let Some(entry) = inner.data.get(hash) {
                        pinned_count += 1;
                        pinned_bytes += entry.data.len() as u64;
                    }
                }
            }
        }

        StoreStats {
            count,
            bytes,
            pinned_count,
            pinned_bytes,
        }
    }

    async fn evict_if_needed(&self) -> Result<u64, StoreError> {
        let max = {
            let inner = self.inner.read().unwrap();
            let Some(max) = inner.max_bytes else {
                return Ok(0);
            };
            if inner.total_bytes <= max {
                return Ok(0);
            }
            max
        };

        // Evict to 90% of max to avoid frequent evictions
        let target = max * 9 / 10;
        Ok(self.evict_to_target(target))
    }

    async fn pin(&self, hash: &Hash) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        *inner.pins.entry(*hash).or_insert(0) += 1;
        Ok(())
    }

    async fn unpin(&self, hash: &Hash) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if let Some(count) = inner.pins.get_mut(hash) {
            if *count > 0 {
                *count -= 1;
            }
            if *count == 0 {
                inner.pins.remove(hash);
            }
        }
        Ok(())
    }

    fn pin_count(&self, hash: &Hash) -> u32 {
        self.inner
            .read()
            .unwrap()
            .pins
            .get(hash)
            .copied()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256;
    use crate::types::to_hex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct OptimisticBatchStore {
        inner: MemoryStore,
        regular_batches: AtomicUsize,
        optimistic_batches: AtomicUsize,
    }

    #[async_trait]
    impl Store for OptimisticBatchStore {
        async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
            self.inner.put(hash, data).await
        }

        async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
            self.regular_batches.fetch_add(1, Ordering::Relaxed);
            self.inner.put_many(items).await
        }

        async fn put_many_optimistic(
            &self,
            items: Vec<(Hash, Vec<u8>)>,
        ) -> Result<usize, StoreError> {
            self.optimistic_batches.fetch_add(1, Ordering::Relaxed);
            self.inner.put_many(items).await
        }

        async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
            self.inner.get(hash).await
        }

        async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
            self.inner.has(hash).await
        }

        async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
            self.inner.delete(hash).await
        }
    }

    #[tokio::test]
    async fn test_put_returns_true_for_new() {
        let store = MemoryStore::new();
        let data = vec![1u8, 2, 3];
        let hash = sha256(&data);

        let result = store.put(hash, data).await.unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn test_put_returns_false_for_duplicate() {
        let store = MemoryStore::new();
        let data = vec![1u8, 2, 3];
        let hash = sha256(&data);

        store.put(hash, data.clone()).await.unwrap();
        let result = store.put(hash, data).await.unwrap();
        assert!(!result);
    }

    #[tokio::test]
    async fn test_put_many_counts_only_new_items() {
        let store = MemoryStore::new();
        let data1 = vec![1u8, 2, 3];
        let data2 = vec![4u8, 5, 6];
        let hash1 = sha256(&data1);
        let hash2 = sha256(&data2);

        store.put(hash1, data1.clone()).await.unwrap();
        let inserted = store
            .put_many(vec![(hash1, data1), (hash2, data2.clone())])
            .await
            .unwrap();

        assert_eq!(inserted, 1);
        assert_eq!(store.get(&hash2).await.unwrap(), Some(data2));
    }

    #[tokio::test]
    async fn test_buffered_store_flushes_pending_writes() {
        let base = std::sync::Arc::new(MemoryStore::new());
        let buffered = BufferedStore::new(std::sync::Arc::clone(&base));
        let data = vec![9u8, 8, 7];
        let hash = sha256(&data);

        assert!(buffered.put(hash, data.clone()).await.unwrap());
        assert_eq!(buffered.get(&hash).await.unwrap(), Some(data.clone()));
        assert_eq!(base.get(&hash).await.unwrap(), None);

        let flushed = buffered.flush().await.unwrap();

        assert_eq!(flushed, 1);
        assert_eq!(base.get(&hash).await.unwrap(), Some(data));
    }

    #[tokio::test]
    async fn test_optimistic_buffered_store_avoids_base_probe_but_preserves_contents() {
        let base = std::sync::Arc::new(MemoryStore::new());
        let buffered = BufferedStore::new_optimistic(std::sync::Arc::clone(&base));
        let data = vec![4u8, 5, 6];
        let hash = sha256(&data);

        base.put(hash, data.clone()).await.unwrap();

        assert!(buffered.put(hash, data.clone()).await.unwrap());
        assert_eq!(buffered.get(&hash).await.unwrap(), Some(data.clone()));

        let flushed = buffered.flush().await.unwrap();

        assert_eq!(flushed, 0);
        assert_eq!(base.get(&hash).await.unwrap(), Some(data));
    }

    #[tokio::test]
    async fn test_optimistic_buffered_store_uses_idempotent_batch_flush() {
        let base = std::sync::Arc::new(OptimisticBatchStore::default());
        let buffered = BufferedStore::new_optimistic(std::sync::Arc::clone(&base));
        let data = vec![7u8; 1024];
        let hash = sha256(&data);

        base.inner.put(hash, data.clone()).await.unwrap();
        assert!(buffered.put(hash, data).await.unwrap());
        assert_eq!(buffered.flush().await.unwrap(), 0);

        assert_eq!(base.regular_batches.load(Ordering::Relaxed), 0);
        assert_eq!(base.optimistic_batches.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn threshold_coalesces_hints_but_explicit_flush_never_defers_writes() {
        let base = Arc::new(OptimisticBatchStore::default());
        let buffered = BufferedStore::new_optimistic(base.clone()).with_flush_threshold(8);
        let first = vec![1; 4];
        let second = vec![2; 4];
        let h1 = sha256(&first);
        let h2 = sha256(&second);
        buffered.put(h1, first.clone()).await.unwrap();
        assert!(!buffered.put(h1, first.clone()).await.unwrap());
        assert_eq!(buffered.flush_pending_if_needed().await.unwrap(), 0);
        assert_eq!(buffered.get(&h1).await.unwrap(), Some(first));
        assert!(!base.has(&h1).await.unwrap());
        buffered.put(h2, second.clone()).await.unwrap();
        buffered.delete(&h1).await.unwrap();
        assert_eq!(buffered.flush_pending_if_needed().await.unwrap(), 0);
        assert_eq!(buffered.inner.read().unwrap().pending_bytes, 4);
        buffered.put(h1, vec![1; 4]).await.unwrap();
        assert_eq!(buffered.flush_pending_if_needed().await.unwrap(), 2);
        assert_eq!(buffered.inner.read().unwrap().pending_bytes, 0);
        assert_eq!(base.optimistic_batches.load(Ordering::Relaxed), 1);
        assert_eq!(base.get(&h2).await.unwrap(), Some(second));

        let tiny = vec![3];
        let h3 = sha256(&tiny);
        buffered.put(h3, tiny.clone()).await.unwrap();
        assert_eq!(buffered.flush_pending().await.unwrap(), 1);
        assert_eq!(base.get(&h3).await.unwrap(), Some(tiny));
        assert_eq!(base.regular_batches.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn threshold_does_not_leave_large_operations_pending_after_a_hint() {
        let base = Arc::new(MemoryStore::new());
        let buffered = BufferedStore::new(base.clone()).with_flush_threshold(8);
        let bytes = vec![9; 16];
        let hash = sha256(&bytes);
        buffered.put(hash, bytes.clone()).await.unwrap();
        assert_eq!(buffered.flush_pending_if_needed().await.unwrap(), 1);
        assert_eq!(base.get(&hash).await.unwrap(), Some(bytes));
        assert_eq!(buffered.inner.read().unwrap().pending_bytes, 0);

        let ordinary = BufferedStore::new(base.clone());
        let hash = sha256(&[5]);
        ordinary.put(hash, vec![5]).await.unwrap();
        assert_eq!(ordinary.flush_pending_if_needed().await.unwrap(), 1);
        assert!(
            base.has(&hash).await.unwrap(),
            "default hints remain unconditional"
        );
    }

    #[tokio::test]
    async fn test_get_returns_data() {
        let store = MemoryStore::new();
        let data = vec![1u8, 2, 3];
        let hash = sha256(&data);

        store.put(hash, data.clone()).await.unwrap();
        let result = store.get(&hash).await.unwrap();

        assert_eq!(result, Some(data));
    }

    #[tokio::test]
    async fn test_get_returns_none_for_missing() {
        let store = MemoryStore::new();
        let hash = [0u8; 32];

        let result = store.get(&hash).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_has_returns_true() {
        let store = MemoryStore::new();
        let data = vec![1u8, 2, 3];
        let hash = sha256(&data);

        store.put(hash, data).await.unwrap();
        assert!(store.has(&hash).await.unwrap());
    }

    #[tokio::test]
    async fn test_has_returns_false() {
        let store = MemoryStore::new();
        let hash = [0u8; 32];

        assert!(!store.has(&hash).await.unwrap());
    }

    #[tokio::test]
    async fn test_delete_returns_true() {
        let store = MemoryStore::new();
        let data = vec![1u8, 2, 3];
        let hash = sha256(&data);

        store.put(hash, data).await.unwrap();
        let result = store.delete(&hash).await.unwrap();

        assert!(result);
        assert!(!store.has(&hash).await.unwrap());
    }

    #[tokio::test]
    async fn test_delete_returns_false() {
        let store = MemoryStore::new();
        let hash = [0u8; 32];

        let result = store.delete(&hash).await.unwrap();
        assert!(!result);
    }

    #[tokio::test]
    async fn test_size() {
        let store = MemoryStore::new();
        assert_eq!(store.size(), 0);

        let data1 = vec![1u8];
        let data2 = vec![2u8];
        let hash1 = sha256(&data1);
        let hash2 = sha256(&data2);

        store.put(hash1, data1).await.unwrap();
        store.put(hash2, data2).await.unwrap();

        assert_eq!(store.size(), 2);
    }

    #[tokio::test]
    async fn test_total_bytes() {
        let store = MemoryStore::new();
        assert_eq!(store.total_bytes(), 0);

        let data1 = vec![1u8, 2, 3];
        let data2 = vec![4u8, 5];
        let hash1 = sha256(&data1);
        let hash2 = sha256(&data2);

        store.put(hash1, data1).await.unwrap();
        store.put(hash2, data2).await.unwrap();

        assert_eq!(store.total_bytes(), 5);
    }

    #[tokio::test]
    async fn test_clear() {
        let store = MemoryStore::new();
        let data = vec![1u8, 2, 3];
        let hash = sha256(&data);

        store.put(hash, data).await.unwrap();
        store.clear();

        assert_eq!(store.size(), 0);
        assert!(!store.has(&hash).await.unwrap());
    }

    #[tokio::test]
    async fn test_keys() {
        let store = MemoryStore::new();
        assert!(store.keys().is_empty());

        let data1 = vec![1u8];
        let data2 = vec![2u8];
        let hash1 = sha256(&data1);
        let hash2 = sha256(&data2);

        store.put(hash1, data1).await.unwrap();
        store.put(hash2, data2).await.unwrap();

        let keys = store.keys();
        assert_eq!(keys.len(), 2);

        let mut hex_keys: Vec<_> = keys.iter().map(to_hex).collect();
        hex_keys.sort();
        let mut expected: Vec<_> = vec![to_hex(&hash1), to_hex(&hash2)];
        expected.sort();
        assert_eq!(hex_keys, expected);
    }

    #[tokio::test]
    async fn test_pin_and_unpin() {
        let store = MemoryStore::new();
        let data = vec![1u8, 2, 3];
        let hash = sha256(&data);

        store.put(hash, data).await.unwrap();

        // Initially not pinned
        assert!(!store.is_pinned(&hash));
        assert_eq!(store.pin_count(&hash), 0);

        // Pin
        store.pin(&hash).await.unwrap();
        assert!(store.is_pinned(&hash));
        assert_eq!(store.pin_count(&hash), 1);

        // Unpin
        store.unpin(&hash).await.unwrap();
        assert!(!store.is_pinned(&hash));
        assert_eq!(store.pin_count(&hash), 0);
    }

    #[tokio::test]
    async fn test_pin_count_ref_counting() {
        let store = MemoryStore::new();
        let data = vec![1u8, 2, 3];
        let hash = sha256(&data);

        store.put(hash, data).await.unwrap();

        // Pin multiple times
        store.pin(&hash).await.unwrap();
        store.pin(&hash).await.unwrap();
        store.pin(&hash).await.unwrap();
        assert_eq!(store.pin_count(&hash), 3);

        // Unpin once
        store.unpin(&hash).await.unwrap();
        assert_eq!(store.pin_count(&hash), 2);
        assert!(store.is_pinned(&hash));

        // Unpin remaining
        store.unpin(&hash).await.unwrap();
        store.unpin(&hash).await.unwrap();
        assert_eq!(store.pin_count(&hash), 0);
        assert!(!store.is_pinned(&hash));

        // Extra unpin shouldn't go negative
        store.unpin(&hash).await.unwrap();
        assert_eq!(store.pin_count(&hash), 0);
    }

    #[tokio::test]
    async fn test_stats() {
        let store = MemoryStore::new();

        let data1 = vec![1u8, 2, 3]; // 3 bytes
        let data2 = vec![4u8, 5]; // 2 bytes
        let hash1 = sha256(&data1);
        let hash2 = sha256(&data2);

        store.put(hash1, data1).await.unwrap();
        store.put(hash2, data2).await.unwrap();

        // Pin one item
        store.pin(&hash1).await.unwrap();

        let stats = store.stats().await;
        assert_eq!(stats.count, 2);
        assert_eq!(stats.bytes, 5);
        assert_eq!(stats.pinned_count, 1);
        assert_eq!(stats.pinned_bytes, 3);
    }

    #[tokio::test]
    async fn test_max_bytes() {
        let store = MemoryStore::new();
        assert!(store.max_bytes().is_none());

        store.set_max_bytes(1000);
        assert_eq!(store.max_bytes(), Some(1000));

        // 0 means unlimited
        store.set_max_bytes(0);
        assert!(store.max_bytes().is_none());
    }

    #[tokio::test]
    async fn test_with_max_bytes() {
        let store = MemoryStore::with_max_bytes(500);
        assert_eq!(store.max_bytes(), Some(500));

        let store_unlimited = MemoryStore::with_max_bytes(0);
        assert!(store_unlimited.max_bytes().is_none());
    }

    #[tokio::test]
    async fn test_eviction_respects_pins() {
        // Store with 10 byte limit
        let store = MemoryStore::with_max_bytes(10);

        // Insert 3 items: 3 + 3 + 3 = 9 bytes
        let data1 = vec![1u8, 1, 1]; // oldest
        let data2 = vec![2u8, 2, 2];
        let data3 = vec![3u8, 3, 3]; // newest
        let hash1 = sha256(&data1);
        let hash2 = sha256(&data2);
        let hash3 = sha256(&data3);

        store.put(hash1, data1).await.unwrap();
        store.put(hash2, data2).await.unwrap();
        store.put(hash3, data3).await.unwrap();

        // Pin the oldest item
        store.pin(&hash1).await.unwrap();

        // Add more data to exceed limit: 9 + 3 = 12 bytes > 10
        let data4 = vec![4u8, 4, 4];
        let hash4 = sha256(&data4);
        store.put(hash4, data4).await.unwrap();

        // Evict - should remove hash2 (oldest unpinned)
        let freed = store.evict_if_needed().await.unwrap();
        assert!(freed > 0);

        // hash1 should still exist (pinned)
        assert!(store.has(&hash1).await.unwrap());
        // hash2 should be gone (oldest unpinned)
        assert!(!store.has(&hash2).await.unwrap());
        // hash3 and hash4 should exist
        assert!(store.has(&hash3).await.unwrap());
        assert!(store.has(&hash4).await.unwrap());
    }

    #[tokio::test]
    async fn test_eviction_lru_order() {
        // Store with 15 byte limit
        let store = MemoryStore::with_max_bytes(15);

        // Insert items in order (oldest first)
        let data1 = vec![1u8; 5]; // oldest
        let data2 = vec![2u8; 5];
        let data3 = vec![3u8; 5];
        let data4 = vec![4u8; 5]; // newest
        let hash1 = sha256(&data1);
        let hash2 = sha256(&data2);
        let hash3 = sha256(&data3);
        let hash4 = sha256(&data4);

        store.put(hash1, data1).await.unwrap();
        store.put(hash2, data2).await.unwrap();
        store.put(hash3, data3).await.unwrap();
        store.put(hash4, data4).await.unwrap();

        // Now at 20 bytes, limit is 15
        assert_eq!(store.total_bytes(), 20);

        // Evict - should remove oldest items first
        let freed = store.evict_if_needed().await.unwrap();
        assert!(freed >= 5); // At least one item evicted

        // Oldest should be gone
        assert!(!store.has(&hash1).await.unwrap());
        // Newest should still exist
        assert!(store.has(&hash4).await.unwrap());
    }

    #[tokio::test]
    async fn test_no_eviction_when_under_limit() {
        let store = MemoryStore::with_max_bytes(100);

        let data = vec![1u8, 2, 3];
        let hash = sha256(&data);
        store.put(hash, data).await.unwrap();

        let freed = store.evict_if_needed().await.unwrap();
        assert_eq!(freed, 0);
        assert!(store.has(&hash).await.unwrap());
    }

    #[tokio::test]
    async fn test_no_eviction_without_limit() {
        let store = MemoryStore::new();

        // Add lots of data
        for i in 0..100u8 {
            let data = vec![i; 100];
            let hash = sha256(&data);
            store.put(hash, data).await.unwrap();
        }

        let freed = store.evict_if_needed().await.unwrap();
        assert_eq!(freed, 0);
        assert_eq!(store.size(), 100);
    }

    #[tokio::test]
    async fn test_delete_removes_pin() {
        let store = MemoryStore::new();
        let data = vec![1u8, 2, 3];
        let hash = sha256(&data);

        store.put(hash, data).await.unwrap();
        store.pin(&hash).await.unwrap();
        assert!(store.is_pinned(&hash));

        store.delete(&hash).await.unwrap();
        // Pin should be gone after delete
        assert_eq!(store.pin_count(&hash), 0);
    }

    #[tokio::test]
    async fn test_memory_store_delete_many_tracks_bytes_and_pins() {
        let store = MemoryStore::new();
        let d1 = vec![1u8; 10];
        let d2 = vec![2u8; 20];
        let d3 = vec![3u8; 30];
        let h1 = sha256(&d1);
        let h2 = sha256(&d2);
        let h3 = sha256(&d3);

        assert!(store.supports_batch_get());
        assert_eq!(
            store
                .put_many(vec![(h1, d1.clone()), (h2, d2.clone()), (h3, d3.clone())])
                .await
                .unwrap(),
            3
        );
        assert_eq!(store.total_bytes(), 60);
        store.pin(&h1).await.unwrap();
        assert_eq!(store.stats().await.pinned_bytes, 10);

        let deleted = store.delete_many(vec![h1, h1, h2]).await.unwrap();
        assert_eq!(deleted, 2);
        assert_eq!(store.total_bytes(), 30);
        assert_eq!(store.pin_count(&h1), 0);
        assert_eq!(store.stats().await.bytes, 30);
        assert_eq!(
            store.get_many(&[h1, h2, h3]).await.unwrap(),
            vec![None, None, Some(d3)]
        );
    }

    #[tokio::test]
    async fn test_buffered_store_batch_put_delete_and_stats() {
        let base = Arc::new(MemoryStore::new());
        let d0 = vec![0u8; 16];
        let d1 = vec![1u8; 24];
        let d2 = vec![2u8; 32];
        let h0 = sha256(&d0);
        let h1 = sha256(&d1);
        let h2 = sha256(&d2);
        base.put(h0, d0.clone()).await.unwrap();

        let buf = BufferedStore::new(Arc::clone(&base));
        // Duplicate in batch + existing in base should only insert h1 and h2
        let inserted = buf
            .put_many(vec![
                (h0, d0.clone()),
                (h1, d1.clone()),
                (h1, d1.clone()),
                (h2, d2.clone()),
            ])
            .await
            .unwrap();
        assert_eq!(inserted, 2);
        let st = buf.stats().await;
        assert_eq!(st.count, 3);
        assert_eq!(st.bytes, 16 + 24 + 32);

        // Delete one pending (h1), one committed (h0), and a duplicate
        let deleted = buf.delete_many(vec![h1, h0, h1]).await.unwrap();
        assert_eq!(deleted, 2);
        assert!(!buf.has(&h1).await.unwrap());
        assert!(!base.has(&h0).await.unwrap());
        assert_eq!(buf.stats().await.bytes, 32);
        assert_eq!(buf.flush().await.unwrap(), 1);
        assert_eq!(base.get(&h2).await.unwrap(), Some(d2));
    }

    #[tokio::test]
    #[ignore = "benchmark for MemoryStore and BufferedStore hot paths"]
    async fn bench_memory_and_buffered_store() {
        let count = 20_000usize;
        let items: Vec<(Hash, Vec<u8>)> = (0..count)
            .map(|i| {
                let mut data = vec![0u8; 256];
                data[..8].copy_from_slice(&(i as u64).to_le_bytes());
                (sha256(&data), data)
            })
            .collect();
        let hashes: Vec<Hash> = items.iter().map(|(h, _)| *h).collect();

        let mem = MemoryStore::with_max_bytes((count as u64) * 256);
        let t0 = std::time::Instant::now();
        let inserted = mem.put_many(items.clone()).await.unwrap();
        let mem_put_many_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(inserted, count);

        let t1 = std::time::Instant::now();
        let got = mem.get_many(&hashes).await.unwrap();
        let mem_get_many_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(got.len(), count);

        let t2 = std::time::Instant::now();
        let mut total_acc = 0usize;
        for _ in 0..200 {
            total_acc += mem.total_bytes();
            let _ = mem.stats().await;
            let _ = mem.evict_if_needed().await.unwrap();
        }
        let mem_stats_evict_check_ms = t2.elapsed().as_secs_f64() * 1000.0;
        assert!(total_acc > 0);

        let t3 = std::time::Instant::now();
        let keys = mem.keys();
        let mem_keys_ms = t3.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(keys.len(), count);

        let t4 = std::time::Instant::now();
        let deleted = mem.delete_many(hashes[..count / 2].to_vec()).await.unwrap();
        let mem_delete_many_ms = t4.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(deleted, count / 2);

        let base = Arc::new(MemoryStore::new());
        let buf = BufferedStore::new(Arc::clone(&base));
        let t5 = std::time::Instant::now();
        let buf_ins = buf.put_many(items).await.unwrap();
        let buf_put_many_ms = t5.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(buf_ins, count);

        let t6 = std::time::Instant::now();
        let buf_del = buf.delete_many(hashes[..2_000].to_vec()).await.unwrap();
        let buf_delete_many_ms = t6.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(buf_del, 2_000);

        println!(
            "BENCH_CORE mem_put_many_ms={mem_put_many_ms:.2} mem_get_many_ms={mem_get_many_ms:.2} \
             mem_stats_evict_200x_ms={mem_stats_evict_check_ms:.2} mem_keys_ms={mem_keys_ms:.2} \
             mem_delete_many_10k_ms={mem_delete_many_ms:.2} buf_put_many_20k_ms={buf_put_many_ms:.2} \
             buf_delete_many_2k_ms={buf_delete_many_ms:.2}"
        );
    }
}
