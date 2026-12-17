//! Positive-only immutable read reuse for the append-only, single-writer catch-up run.
//! Writes still pass through the guarded store; misses and failures are never cached.
use std::{
    collections::HashSet,
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use async_trait::async_trait;
use hashtree_core::store::StoreStats;
use hashtree_core::{verify, Hash, Store, StoreError};
use lru::LruCache;

const MAX_ENTRIES: usize = 524_288;
const MAX_WRITE_THROUGH_ITEM_BYTES: usize = 128 * 1024;

struct Cache {
    entries: LruCache<Hash, Vec<u8>>,
    bytes: usize,
    max_entries: usize,
}

pub(in crate::app::nostr_index) struct CatchupReadCache<S: Store> {
    base: Arc<S>,
    maximum_bytes: usize,
    cache: Mutex<Cache>,
    written_hashes: Mutex<Option<HashSet<Hash>>>,
    hits: AtomicU64,
    misses: AtomicU64,
    write_calls: AtomicU64,
    submitted_write_bytes: AtomicU64,
}

impl<S: Store> CatchupReadCache<S> {
    pub(in crate::app::nostr_index) fn new(base: Arc<S>, maximum_bytes: usize) -> Self {
        Self::with_max_entries(base, maximum_bytes, MAX_ENTRIES)
    }

    pub(in crate::app::nostr_index) fn with_max_entries(
        base: Arc<S>,
        maximum_bytes: usize,
        max_entries: usize,
    ) -> Self {
        let max_entries = max_entries.max(1);
        Self {
            base,
            maximum_bytes,
            cache: Mutex::new(Cache {
                entries: LruCache::new(NonZeroUsize::new(max_entries).unwrap()),
                bytes: 0,
                max_entries,
            }),
            written_hashes: Mutex::new(None),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            write_calls: AtomicU64::new(0),
            submitted_write_bytes: AtomicU64::new(0),
        }
    }

    /// Cumulative counters for this process; payload bytes exclude bounded LRU metadata.
    pub(in crate::app::nostr_index) fn read_stats(&self) -> (u64, u64, usize, usize) {
        let cache = self.cache.lock().unwrap();
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            cache.bytes,
            cache.entries.len(),
        )
    }

    /// Attempted backing writes, not inserted payload or physical disk bytes.
    pub(in crate::app::nostr_index) fn write_stats(&self) -> (u64, u64) {
        (
            self.write_calls.load(Ordering::Relaxed),
            self.submitted_write_bytes.load(Ordering::Relaxed),
        )
    }

    fn record_write(&self, bytes: usize) {
        self.write_calls.fetch_add(1, Ordering::Relaxed);
        self.submitted_write_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub(in crate::app::nostr_index) fn begin_write_tracking(&self) {
        *self.written_hashes.lock().unwrap() = Some(HashSet::new());
    }

    pub(in crate::app::nostr_index) fn take_written_hashes(&self) -> HashSet<Hash> {
        self.written_hashes
            .lock()
            .unwrap()
            .take()
            .unwrap_or_default()
    }

    fn record_written_hashes(&self, hashes: &[Hash]) {
        let mut guard = self.written_hashes.lock().unwrap();
        if let Some(set) = guard.as_mut() {
            set.extend(hashes.iter().copied());
        }
    }

    pub(in crate::app::nostr_index) fn forget(&self, hashes: &[Hash]) {
        let mut cache = self.cache.lock().unwrap();
        for hash in hashes {
            if let Some(bytes) = cache.entries.pop(hash) {
                cache.bytes -= bytes.len();
            }
        }
    }

    fn insert_preverified_locked(
        cache: &mut Cache,
        maximum_bytes: usize,
        hash: Hash,
        bytes: Vec<u8>,
    ) {
        if maximum_bytes == 0 || bytes.len() > maximum_bytes {
            return;
        }
        if let Some(previous) = cache.entries.pop(&hash) {
            cache.bytes -= previous.len();
        }
        while cache.bytes + bytes.len() > maximum_bytes || cache.entries.len() == cache.max_entries
        {
            let (_, removed) = cache.entries.pop_lru().expect("nonempty full cache");
            cache.bytes -= removed.len();
        }
        cache.bytes += bytes.len();
        cache.entries.put(hash, bytes);
    }

    fn verify_batch_flags(items: &[(Hash, &[u8])]) -> Vec<bool> {
        if items.len() < 32 {
            return items.iter().map(|(h, d)| verify(h, d)).collect();
        }
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(16)
            .min(items.len() / 16)
            .max(1);
        if workers <= 1 {
            return items.iter().map(|(h, d)| verify(h, d)).collect();
        }
        let chunk_len = items.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = items
                .chunks(chunk_len)
                .map(|slice| {
                    scope.spawn(move || slice.iter().map(|(h, d)| verify(h, d)).collect::<Vec<_>>())
                })
                .collect();
            let mut flags = Vec::with_capacity(items.len());
            for h in handles {
                flags.extend(h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
            }
            flags
        })
    }

    /// Snapshot bounded, verified items eligible for write-through caching after
    /// the backing store commits them. Only keeps the tail up to `maximum_bytes`
    /// so a large flush never exceeds the cache budget.
    fn collect_write_through_candidates(&self, items: &[(Hash, Vec<u8>)]) -> Vec<(Hash, Vec<u8>)> {
        if self.maximum_bytes == 0 || items.is_empty() {
            return Vec::new();
        }
        let max_item = self.maximum_bytes.min(MAX_WRITE_THROUGH_ITEM_BYTES);
        let mut eligible: Vec<(Hash, &[u8])> = Vec::new();
        let mut kept_bytes = 0usize;
        for (hash, data) in items.iter().rev() {
            if data.len() > max_item {
                continue;
            }
            if kept_bytes + data.len() > self.maximum_bytes {
                break;
            }
            kept_bytes += data.len();
            eligible.push((*hash, data.as_slice()));
        }
        if eligible.is_empty() {
            return Vec::new();
        }
        let valid = Self::verify_batch_flags(&eligible);
        let mut kept = Vec::with_capacity(eligible.len());
        for ((hash, data), is_valid) in eligible.into_iter().zip(valid).rev() {
            if is_valid {
                kept.push((hash, data.to_vec()));
            }
        }
        kept
    }

    fn remember_committed(&self, items: Vec<(Hash, Vec<u8>)>) {
        if self.maximum_bytes == 0 || items.is_empty() {
            return;
        }
        let mut cache = self.cache.lock().unwrap();
        for (hash, bytes) in items {
            Self::insert_preverified_locked(&mut cache, self.maximum_bytes, hash, bytes);
        }
    }
}

#[async_trait]
impl<S: Store> Store for CatchupReadCache<S> {
    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if self.maximum_bytes > 0 {
            let mut cache = self.cache.lock().unwrap();
            if let Some(bytes) = cache.entries.get(hash) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(bytes.clone()));
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        // Never hold the cache lock across disk or network I/O. This wrapper is
        // private to the append-only catch-up writer: there is no concurrent GC.
        let result = self.base.get(hash).await?;
        if let Some(bytes) = &result {
            if self.maximum_bytes > 0 && bytes.len() <= self.maximum_bytes && verify(hash, bytes) {
                let mut cache = self.cache.lock().unwrap();
                Self::insert_preverified_locked(
                    &mut cache,
                    self.maximum_bytes,
                    *hash,
                    bytes.clone(),
                );
            }
        }
        Ok(result)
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
        if self.maximum_bytes > 0 {
            let mut cache = self.cache.lock().unwrap();
            let mut hit_count = 0usize;
            for (idx, hash) in hashes.iter().enumerate() {
                if let Some(bytes) = cache.entries.get(hash) {
                    results[idx] = Some(bytes.clone());
                    hit_count += 1;
                } else {
                    missing_indices.push(idx);
                    missing_hashes.push(*hash);
                }
            }
            if hit_count > 0 {
                self.hits.fetch_add(hit_count as u64, Ordering::Relaxed);
            }
        } else {
            missing_indices.extend(0..hashes.len());
            missing_hashes.extend_from_slice(hashes);
        }
        if !missing_hashes.is_empty() {
            self.misses
                .fetch_add(missing_hashes.len() as u64, Ordering::Relaxed);
            let fetched = self.base.get_many(&missing_hashes).await?;
            let mut verify_inputs: Vec<(Hash, &[u8])> = Vec::new();
            let mut verify_positions: Vec<usize> = Vec::new();
            for (pos, ((&idx, &hash), bytes_opt)) in missing_indices
                .iter()
                .zip(missing_hashes.iter())
                .zip(fetched.iter())
                .enumerate()
            {
                if let Some(bytes) = bytes_opt {
                    if self.maximum_bytes > 0 && bytes.len() <= self.maximum_bytes {
                        verify_inputs.push((hash, bytes.as_slice()));
                        verify_positions.push(pos);
                    }
                }
                let _ = idx;
            }
            let verified_flags = Self::verify_batch_flags(&verify_inputs);
            let mut cacheable = vec![false; fetched.len()];
            for (pos, ok) in verify_positions.into_iter().zip(verified_flags) {
                cacheable[pos] = ok;
            }
            let mut to_cache = Vec::new();
            for (((idx, hash), bytes_opt), ok) in missing_indices
                .into_iter()
                .zip(missing_hashes.into_iter())
                .zip(fetched)
                .zip(cacheable)
            {
                if ok {
                    if let Some(bytes) = &bytes_opt {
                        to_cache.push((hash, bytes.clone()));
                    }
                }
                results[idx] = bytes_opt;
            }
            if !to_cache.is_empty() {
                let mut cache = self.cache.lock().unwrap();
                for (hash, bytes) in to_cache {
                    Self::insert_preverified_locked(&mut cache, self.maximum_bytes, hash, bytes);
                }
            }
        }
        Ok(results)
    }
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.record_write(data.len());
        self.record_written_hashes(&[hash]);
        let cached = if self.maximum_bytes > 0
            && data.len() <= self.maximum_bytes.min(MAX_WRITE_THROUGH_ITEM_BYTES)
            && verify(&hash, &data)
        {
            Some(data.clone())
        } else {
            None
        };
        let result = self.base.put(hash, data).await;
        match result {
            Ok(inserted) => {
                if let Some(bytes) = cached {
                    let mut cache = self.cache.lock().unwrap();
                    Self::insert_preverified_locked(&mut cache, self.maximum_bytes, hash, bytes);
                } else {
                    self.forget(&[hash]);
                }
                Ok(inserted)
            }
            Err(err) => {
                self.forget(&[hash]);
                Err(err)
            }
        }
    }
    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.record_write(items.iter().map(|(_, data)| data.len()).sum());
        let hashes: Vec<Hash> = items.iter().map(|(hash, _)| *hash).collect();
        self.record_written_hashes(&hashes);
        let candidates = self.collect_write_through_candidates(&items);
        let result = self.base.put_many(items).await;
        match result {
            Ok(inserted) => {
                self.forget(&hashes);
                self.remember_committed(candidates);
                Ok(inserted)
            }
            Err(err) => {
                self.forget(&hashes);
                Err(err)
            }
        }
    }
    async fn put_many_optimistic(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.record_write(items.iter().map(|(_, data)| data.len()).sum());
        let hashes: Vec<Hash> = items.iter().map(|(hash, _)| *hash).collect();
        self.record_written_hashes(&hashes);
        let candidates = self.collect_write_through_candidates(&items);
        let result = self.base.put_many_optimistic(items).await;
        match result {
            Ok(inserted) => {
                self.forget(&hashes);
                self.remember_committed(candidates);
                Ok(inserted)
            }
            Err(err) => {
                self.forget(&hashes);
                Err(err)
            }
        }
    }
    async fn flush_pending(&self) -> Result<usize, StoreError> {
        self.base.flush_pending().await
    }
    async fn get_range(
        &self,
        hash: &Hash,
        start: u64,
        end: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.base.get_range(hash, start, end).await
    }
    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        self.base.blob_size(hash).await
    }
    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        if self.maximum_bytes > 0 && self.cache.lock().unwrap().entries.contains(hash) {
            return Ok(true);
        }
        self.base.has(hash).await
    }
    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        if self.maximum_bytes == 0 {
            return self.base.has_committed_many(hashes).await;
        }
        let mut results = vec![false; hashes.len()];
        let mut missing_indices = Vec::new();
        let mut missing_hashes = Vec::new();
        {
            let cache = self.cache.lock().unwrap();
            for (idx, hash) in hashes.iter().enumerate() {
                if cache.entries.contains(hash) {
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
        self.forget(&[*hash]);
        self.base.delete(hash).await
    }
    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        self.forget(&hashes);
        self.base.delete_many(hashes).await
    }
    fn set_max_bytes(&self, max: u64) {
        self.base.set_max_bytes(max);
    }
    fn max_bytes(&self) -> Option<u64> {
        self.base.max_bytes()
    }
    async fn stats(&self) -> StoreStats {
        self.base.stats().await
    }
    async fn evict_if_needed(&self) -> Result<u64, StoreError> {
        {
            let mut cache = self.cache.lock().unwrap();
            cache.entries.clear();
            cache.bytes = 0;
        }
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

/// Optional persistent NVMe tree-node blob cache layer underneath the
/// process-local `CatchupReadCache` RAM LRU.
pub(in crate::app::nostr_index) enum CatchupBackingStore<S: Store> {
    Direct(Arc<S>),
    #[cfg(feature = "lmdb")]
    NvmeCached(Arc<hashtree_lmdb::NvmeBlobCache<S>>),
}

impl<S: Store> CatchupBackingStore<S> {
    pub(in crate::app::nostr_index) fn open(
        base: Arc<S>,
        nvme_cache_dir: Option<&std::path::Path>,
        nvme_cache_gib: u16,
    ) -> Result<Self, StoreError> {
        #[cfg(feature = "lmdb")]
        if let Some(dir) = nvme_cache_dir {
            let max_bytes = u64::from(nvme_cache_gib.max(1)) * 1024 * 1024 * 1024;
            let cfg = hashtree_lmdb::NvmeBlobCacheConfig::new(dir, max_bytes);
            let cache = hashtree_lmdb::NvmeBlobCache::open_or_reset(base, cfg)?;
            return Ok(Self::NvmeCached(Arc::new(cache)));
        }
        #[cfg(not(feature = "lmdb"))]
        let _ = (nvme_cache_dir, nvme_cache_gib);
        Ok(Self::Direct(base))
    }

    #[cfg(feature = "lmdb")]
    pub(in crate::app::nostr_index) fn nvme_stats(
        &self,
    ) -> Option<hashtree_lmdb::NvmeBlobCacheStats> {
        match self {
            Self::Direct(_) => None,
            Self::NvmeCached(cache) => Some(cache.cache_stats()),
        }
    }
}

#[async_trait]
impl<S: Store> Store for CatchupBackingStore<S> {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        match self {
            Self::Direct(s) => s.put(hash, data).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.put(hash, data).await,
        }
    }
    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        match self {
            Self::Direct(s) => s.put_many(items).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.put_many(items).await,
        }
    }
    async fn put_many_optimistic(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        match self {
            Self::Direct(s) => s.put_many_optimistic(items).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.put_many_optimistic(items).await,
        }
    }
    async fn flush_pending(&self) -> Result<usize, StoreError> {
        match self {
            Self::Direct(s) => s.flush_pending().await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.flush_pending().await,
        }
    }
    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        match self {
            Self::Direct(s) => s.get(hash).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.get(hash).await,
        }
    }
    fn supports_batch_get(&self) -> bool {
        match self {
            Self::Direct(s) => s.supports_batch_get(),
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.supports_batch_get(),
        }
    }
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        match self {
            Self::Direct(s) => s.get_many(hashes).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.get_many(hashes).await,
        }
    }
    async fn get_range(
        &self,
        hash: &Hash,
        start: u64,
        end: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        match self {
            Self::Direct(s) => s.get_range(hash, start, end).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.get_range(hash, start, end).await,
        }
    }
    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        match self {
            Self::Direct(s) => s.blob_size(hash).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.blob_size(hash).await,
        }
    }
    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        match self {
            Self::Direct(s) => s.has(hash).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.has(hash).await,
        }
    }
    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        match self {
            Self::Direct(s) => s.has_committed_many(hashes).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.has_committed_many(hashes).await,
        }
    }
    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        match self {
            Self::Direct(s) => s.delete(hash).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.delete(hash).await,
        }
    }
    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        match self {
            Self::Direct(s) => s.delete_many(hashes).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.delete_many(hashes).await,
        }
    }
    fn set_max_bytes(&self, max: u64) {
        match self {
            Self::Direct(s) => s.set_max_bytes(max),
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.set_max_bytes(max),
        }
    }
    fn max_bytes(&self) -> Option<u64> {
        match self {
            Self::Direct(s) => s.max_bytes(),
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.max_bytes(),
        }
    }
    async fn stats(&self) -> StoreStats {
        match self {
            Self::Direct(s) => s.stats().await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.stats().await,
        }
    }
    async fn evict_if_needed(&self) -> Result<u64, StoreError> {
        match self {
            Self::Direct(s) => s.evict_if_needed().await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.evict_if_needed().await,
        }
    }
    async fn pin(&self, hash: &Hash) -> Result<(), StoreError> {
        match self {
            Self::Direct(s) => s.pin(hash).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.pin(hash).await,
        }
    }
    async fn unpin(&self, hash: &Hash) -> Result<(), StoreError> {
        match self {
            Self::Direct(s) => s.unpin(hash).await,
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.unpin(hash).await,
        }
    }
    fn pin_count(&self, hash: &Hash) -> u32 {
        match self {
            Self::Direct(s) => s.pin_count(hash),
            #[cfg(feature = "lmdb")]
            Self::NvmeCached(c) => c.pin_count(hash),
        }
    }
}

#[cfg(test)]
mod tests;
