//! Filesystem-based content-addressed blob storage.
//!
//! Stores blobs in a directory structure similar to git:
//! `{base_path}/{first 2 chars of hash}/{next 2 chars}/{remaining hash chars}`
//!
//! For example, a blob with hash `abcdef123...` would be stored at:
//! `~/.hashtree/blobs/ab/cd/ef123...`

mod paths;
mod pins;
#[cfg(unix)]
mod unix_io;
mod walk;

use async_trait::async_trait;
use hashtree_core::store::{PutManyReport, Store, StoreError, StoreStats};
use hashtree_core::types::Hash;
use paths::{encode_hex_stack, BasePaths, ShardDirCache};
use pins::PinStore;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(test)]
use paths::write_blob_atomically;
#[cfg(test)]
use std::path::PathBuf;

const MAX_BATCH_WORKERS: usize = 8;
const PARALLEL_PUT_THRESHOLD: usize = 16;
const PARALLEL_READ_THRESHOLD: usize = 32;
const PARALLEL_HAS_THRESHOLD: usize = 64;
const PARALLEL_DELETE_THRESHOLD: usize = 32;

/// Filesystem-backed blob store implementing hashtree's Store trait.
///
/// Stores blobs in a two-level sharded directory structure using
/// the first 4 hex characters of the hash as directory prefixes.
/// Legacy single-level shard paths remain readable.
/// Supports storage limits with mtime-based FIFO eviction and pinning.
pub struct FsBlobStore {
    paths: BasePaths,
    shard_dirs: Box<ShardDirCache>,
    started_non_empty: bool,
    max_bytes: AtomicU64,
    pins: PinStore,
}

impl FsBlobStore {
    /// Create a new filesystem blob store at the given path.
    ///
    /// Creates the directory if it doesn't exist.
    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self, StoreError> {
        let base_path = path.as_ref().to_path_buf();
        fs::create_dir_all(&base_path)?;

        let shard_dirs = Box::new(ShardDirCache::new());
        let mut started_non_empty = false;
        if let Ok(entries) = fs::read_dir(&base_path) {
            for entry in entries.flatten() {
                if let Ok(ft) = entry.file_type() {
                    if ft.is_dir() {
                        let name = entry.file_name();
                        if let Some(s) = name.to_str() {
                            if let Some(byte) = parse_lower_hex_byte(s.as_bytes()) {
                                shard_dirs.set_l1(byte);
                                started_non_empty = true;
                            }
                        }
                    }
                }
            }
        }

        let pins = PinStore::load(&base_path);
        let paths = BasePaths::new(base_path)?;

        Ok(Self {
            paths,
            shard_dirs,
            started_non_empty,
            max_bytes: AtomicU64::new(0), // 0 = unlimited
            pins,
        })
    }

    /// Create a new store with a maximum size limit
    pub fn with_max_bytes<P: AsRef<Path>>(path: P, max_bytes: u64) -> Result<Self, StoreError> {
        let store = Self::new(path)?;
        store.max_bytes.store(max_bytes, Ordering::Relaxed);
        Ok(store)
    }

    #[cfg(test)]
    fn blob_path(&self, hash: &Hash) -> PathBuf {
        self.paths.blob_path_buf(hash)
    }

    fn delete_blob_files_sync(&self, hash: &Hash) -> Result<bool, StoreError> {
        let hex = encode_hex_stack(hash);
        let deleted_primary = self.paths.unlink_primary_if_exists(&hex)?;
        // Check legacy via read-only lookup before unlinking so modern stores avoid
        // taking a directory write lock for non-existent legacy paths.
        let deleted_legacy = if self.paths.legacy_exists(&hex) {
            self.paths.unlink_legacy_if_exists(&hex)?
        } else {
            false
        };
        Ok(deleted_primary || deleted_legacy)
    }

    /// Sync put operation.
    pub fn put_sync(&self, hash: Hash, data: &[u8]) -> Result<bool, StoreError> {
        let hex = encode_hex_stack(&hash);
        let b0 = hash[0];
        let b1 = hash[1];

        if self.shard_dirs.has_l2(b0, b1) {
            if self.paths.primary_exists(&hex) || self.paths.legacy_exists(&hex) {
                return Ok(false);
            }
            match self.paths.write_primary_atomically(&hex, data) {
                Ok(()) => return Ok(true),
                Err(StoreError::Io(ref e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.shard_dirs.clear_l2(b0, b1);
                }
                Err(err) => return Err(err),
            }
        }

        // On reopened stores, check primary first so duplicate puts stay a single syscall.
        // On initially empty stores, defer the primary check until after mkdir(l2): if mkdir
        // newly creates l2, primary cannot exist yet.
        let mut checked_primary = false;
        let l1_created = if self.shard_dirs.has_l1(b0) {
            if self.started_non_empty {
                checked_primary = true;
                if self.paths.primary_exists(&hex) {
                    self.shard_dirs.set_l2(b0, b1);
                    return Ok(false);
                }
            }
            false
        } else {
            let created = match self.paths.create_l1_dir(&hex) {
                Ok(created) => created,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir_all(self.paths.base_path())?;
                    self.paths.create_l1_dir(&hex)?
                }
                Err(e) => return Err(e.into()),
            };
            self.shard_dirs.set_l1(b0);
            created
        };

        // If l1 already existed, a legacy blob might exist there (avoid creating an empty l2 dir).
        if !l1_created && self.paths.legacy_exists(&hex) {
            return Ok(false);
        }

        let l2_created = match self.paths.create_l2_dir(&hex) {
            Ok(created) => created,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.shard_dirs.clear_l1(b0);
                let _ = self.paths.create_l1_dir(&hex)?;
                self.shard_dirs.set_l1(b0);
                self.paths.create_l2_dir(&hex)?
            }
            Err(e) => return Err(e.into()),
        };
        self.shard_dirs.set_l2(b0, b1);

        if !l2_created && !checked_primary && self.paths.primary_exists(&hex) {
            return Ok(false);
        }

        // Independent stores/processes can fetch the same block concurrently.
        // Publish only a completed write from this writer's unique temporary file.
        self.paths.write_primary_atomically(&hex, data)?;

        Ok(true)
    }

    /// Sync batch put operation returning a detailed report preserving insertion order.
    pub fn put_many_report_sync(
        &self,
        items: &[(Hash, Vec<u8>)],
    ) -> Result<PutManyReport, StoreError> {
        let mut report = PutManyReport {
            total: items.len(),
            ..PutManyReport::default()
        };
        if items.is_empty() {
            return Ok(report);
        }
        if items.len() < PARALLEL_PUT_THRESHOLD {
            for (hash, data) in items {
                if self.put_sync(*hash, data.as_slice())? {
                    report.inserted = report.inserted.saturating_add(1);
                    report.inserted_bytes = report.inserted_bytes.saturating_add(data.len() as u64);
                    report.inserted_hashes.push(*hash);
                }
            }
            return Ok(report);
        }

        // Sort (hash, orig_idx) by (hash, orig_idx) so duplicates collapse to their first
        // caller index and contiguous chunks operate on disjoint shard directories.
        let mut indexed: Vec<(Hash, usize)> = items
            .iter()
            .enumerate()
            .map(|(idx, (hash, _))| (*hash, idx))
            .collect();
        indexed.sort_unstable();

        let mut unique: Vec<(Hash, usize)> = Vec::with_capacity(indexed.len());
        for (hash, idx) in indexed {
            if unique.last().map(|(h, _)| *h) != Some(hash) {
                unique.push((hash, idx));
            }
        }

        if unique.len() < PARALLEL_PUT_THRESHOLD {
            unique.sort_unstable_by_key(|(_, idx)| *idx);
            for (hash, idx) in unique {
                let data = &items[idx].1;
                if self.put_sync(hash, data.as_slice())? {
                    report.inserted = report.inserted.saturating_add(1);
                    report.inserted_bytes = report.inserted_bytes.saturating_add(data.len() as u64);
                    report.inserted_hashes.push(hash);
                }
            }
            return Ok(report);
        }

        let workers = walk::worker_count(unique.len() / 8, MAX_BATCH_WORKERS);
        let chunk_size = unique.len().div_ceil(workers);

        let chunk_results: Vec<Result<Vec<usize>, StoreError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = unique
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || {
                        let mut inserted_indices = Vec::new();
                        for &(hash, idx) in chunk {
                            if self.put_sync(hash, items[idx].1.as_slice())? {
                                inserted_indices.push(idx);
                            }
                        }
                        Ok(inserted_indices)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("put_many worker"))
                .collect()
        });

        let mut inserted_indices = Vec::new();
        for res in chunk_results {
            inserted_indices.extend(res?);
        }
        inserted_indices.sort_unstable();

        report.inserted = inserted_indices.len();
        report.inserted_hashes.reserve(inserted_indices.len());
        for idx in inserted_indices {
            let (hash, data) = &items[idx];
            report.inserted_bytes = report.inserted_bytes.saturating_add(data.len() as u64);
            report.inserted_hashes.push(*hash);
        }

        Ok(report)
    }

    /// Sync batch put operation returning the number of newly stored blobs.
    pub fn put_many_sync(&self, items: &[(Hash, Vec<u8>)]) -> Result<usize, StoreError> {
        self.put_many_report_sync(items)
            .map(|report| report.inserted)
    }

    /// Sync get operation.
    pub fn get_sync(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let hex = encode_hex_stack(hash);
        if let Some(data) = self.paths.read_primary_if_exists(&hex)? {
            return Ok(Some(data));
        }
        self.paths.read_legacy_if_exists(&hex)
    }

    /// Sync batched get preserving caller order, deduplicating repeated hashes and
    /// reading in sorted shard-directory order across bounded worker threads.
    pub fn get_many_sync(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        if hashes.len() == 1 {
            return Ok(vec![self.get_sync(&hashes[0])?]);
        }
        if hashes.len() < PARALLEL_READ_THRESHOLD {
            let mut out = Vec::with_capacity(hashes.len());
            for hash in hashes {
                out.push(self.get_sync(hash)?);
            }
            return Ok(out);
        }

        let mut indexed: Vec<(Hash, usize)> = hashes
            .iter()
            .copied()
            .enumerate()
            .map(|(idx, hash)| (hash, idx))
            .collect();
        indexed.sort_unstable_by_key(|(hash, _)| *hash);

        let mut unique: Vec<Hash> = Vec::with_capacity(indexed.len());
        for (hash, _) in &indexed {
            if unique.last() != Some(hash) {
                unique.push(*hash);
            }
        }

        let unique_values: Vec<Option<Vec<u8>>> = if unique.len() < PARALLEL_READ_THRESHOLD {
            let mut vals = Vec::with_capacity(unique.len());
            for hash in &unique {
                vals.push(self.get_sync(hash)?);
            }
            vals
        } else {
            let workers = walk::worker_count(unique.len() / 16, MAX_BATCH_WORKERS);
            let chunk_size = unique.len().div_ceil(workers);
            let parts: Vec<Result<Vec<Option<Vec<u8>>>, StoreError>> =
                std::thread::scope(|scope| {
                    let handles: Vec<_> = unique
                        .chunks(chunk_size)
                        .map(|chunk| {
                            scope.spawn(move || {
                                let mut vals = Vec::with_capacity(chunk.len());
                                for hash in chunk {
                                    vals.push(self.get_sync(hash)?);
                                }
                                Ok(vals)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("get_many worker"))
                        .collect()
                });
            let mut all = Vec::with_capacity(unique.len());
            for part in parts {
                all.extend(part?);
            }
            all
        };

        let mut out: Vec<Option<Vec<u8>>> = vec![None; hashes.len()];
        let mut u_idx = 0usize;
        let mut vals = unique_values.into_iter();
        let mut current_val = vals.next().flatten();
        for i in 0..indexed.len() {
            let (hash, orig_idx) = indexed[i];
            let next_same = indexed.get(i + 1).is_some_and(|(h, _)| *h == hash);
            if next_same {
                out[orig_idx] = current_val.clone();
            } else {
                out[orig_idx] = current_val.take();
                u_idx += 1;
                if u_idx < unique.len() {
                    current_val = vals.next().flatten();
                }
            }
        }

        Ok(out)
    }

    pub fn get_range_sync(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let hex = encode_hex_stack(hash);
        self.paths.read_range_if_exists(&hex, start, end_inclusive)
    }

    pub fn blob_size_sync(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        let hex = encode_hex_stack(hash);
        self.paths.blob_size_if_exists(&hex)
    }

    pub fn touch_accessed_sync(&self, _hash: &Hash, _now: u64) -> Result<bool, StoreError> {
        Ok(false)
    }

    pub fn touch_many_accessed_sync(
        &self,
        _hashes: &[Hash],
        _now: u64,
    ) -> Result<usize, StoreError> {
        Ok(0)
    }

    pub fn last_accessed_at_sync(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        let hex = encode_hex_stack(hash);
        self.paths.last_accessed_at_if_exists(&hex)
    }

    pub fn many_last_accessed_at_sync(
        &self,
        hashes: &[Hash],
    ) -> Result<Vec<(Hash, u64)>, StoreError> {
        if hashes.len() < PARALLEL_HAS_THRESHOLD {
            let mut results = Vec::new();
            for hash in hashes {
                if let Some(last_accessed_at) = self.last_accessed_at_sync(hash)? {
                    results.push((*hash, last_accessed_at));
                }
            }
            return Ok(results);
        }

        let workers = walk::worker_count(hashes.len() / 32, MAX_BATCH_WORKERS);
        let chunk_size = hashes.len().div_ceil(workers);
        let parts: Vec<Result<Vec<(Hash, u64)>, StoreError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = hashes
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || {
                        let mut local = Vec::with_capacity(chunk.len());
                        for hash in chunk {
                            if let Some(ts) = self.last_accessed_at_sync(hash)? {
                                local.push((*hash, ts));
                            }
                        }
                        Ok(local)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("many_last_accessed worker"))
                .collect()
        });

        let mut results = Vec::new();
        for part in parts {
            results.extend(part?);
        }
        Ok(results)
    }

    /// Check if a hash exists.
    pub fn exists(&self, hash: &Hash) -> bool {
        let hex = encode_hex_stack(hash);
        self.paths.primary_exists(&hex) || self.paths.legacy_exists(&hex)
    }

    /// Sync batched existence check preserving caller order, deduplicating repeated
    /// hashes and probing in sorted shard-directory order across bounded workers.
    pub fn has_many_sync(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        if hashes.len() == 1 {
            return Ok(vec![self.exists(&hashes[0])]);
        }
        if hashes.len() < PARALLEL_HAS_THRESHOLD {
            return Ok(hashes.iter().map(|h| self.exists(h)).collect());
        }

        let mut indexed: Vec<(Hash, usize)> = hashes
            .iter()
            .copied()
            .enumerate()
            .map(|(idx, hash)| (hash, idx))
            .collect();
        indexed.sort_unstable_by_key(|(hash, _)| *hash);

        let mut unique: Vec<Hash> = Vec::with_capacity(indexed.len());
        for (hash, _) in &indexed {
            if unique.last() != Some(hash) {
                unique.push(*hash);
            }
        }

        let unique_present: Vec<bool> = if unique.len() < PARALLEL_HAS_THRESHOLD {
            unique.iter().map(|h| self.exists(h)).collect()
        } else {
            let workers = walk::worker_count(unique.len() / 32, MAX_BATCH_WORKERS);
            let chunk_size = unique.len().div_ceil(workers);
            let parts: Vec<Vec<bool>> = std::thread::scope(|scope| {
                let handles: Vec<_> = unique
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || chunk.iter().map(|h| self.exists(h)).collect())
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("has_many worker"))
                    .collect()
            });
            let mut all = Vec::with_capacity(unique.len());
            for part in parts {
                all.extend(part);
            }
            all
        };

        let mut out = vec![false; hashes.len()];
        let mut u_idx = 0usize;
        for i in 0..indexed.len() {
            let (hash, orig_idx) = indexed[i];
            out[orig_idx] = unique_present[u_idx];
            if indexed.get(i + 1).is_none_or(|(h, _)| *h != hash) {
                u_idx += 1;
            }
        }

        Ok(out)
    }

    /// Sync delete operation.
    pub fn delete_sync(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.pins.remove_if_pinned_best_effort(hash);
        self.delete_blob_files_sync(hash)
    }

    /// Sync batched delete operation returning the number of blobs that existed.
    pub fn delete_many_sync(&self, hashes: &[Hash]) -> Result<usize, StoreError> {
        if hashes.is_empty() {
            return Ok(0);
        }
        if hashes.len() == 1 {
            return Ok(usize::from(self.delete_sync(&hashes[0])?));
        }

        self.pins.remove_many_if_pinned_best_effort(hashes);

        let mut unique: Vec<Hash> = hashes.to_vec();
        unique.sort_unstable();
        unique.dedup();

        if unique.len() < PARALLEL_DELETE_THRESHOLD {
            let mut deleted = 0usize;
            for hash in &unique {
                if self.delete_blob_files_sync(hash)? {
                    deleted += 1;
                }
            }
            return Ok(deleted);
        }

        let workers = walk::worker_count(unique.len() / 16, MAX_BATCH_WORKERS);
        let chunk_size = unique.len().div_ceil(workers);
        let parts: Vec<Result<usize, StoreError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = unique
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || {
                        let mut count = 0usize;
                        for hash in chunk {
                            if self.delete_blob_files_sync(hash)? {
                                count += 1;
                            }
                        }
                        Ok(count)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("delete_many worker"))
                .collect()
        });

        let mut deleted = 0usize;
        for part in parts {
            deleted += part?;
        }
        Ok(deleted)
    }

    /// Evict like [`Store::evict_if_needed`], but also keep `retained` blobs.
    ///
    /// Eviction is oldest first, and storing an existing blob again does not renew it.
    /// Callers that still reference old blobs name them here instead of pinning them.
    pub fn evict_if_needed_retaining(&self, retained: &HashSet<Hash>) -> Result<u64, StoreError> {
        let max = self.max_bytes.load(Ordering::Relaxed);
        walk::evict_if_over_limit(&self.paths, &self.pins, retained, max)
    }

    /// List all hashes in the store.
    pub fn list(&self) -> Result<Vec<Hash>, StoreError> {
        walk::list_hashes(&self.paths)
    }

    /// Get storage statistics.
    pub fn stats(&self) -> Result<FsStats, StoreError> {
        walk::compute_stats(&self.paths, &self.pins)
    }
}

#[inline]
fn parse_lower_hex_byte(bytes: &[u8]) -> Option<u8> {
    if bytes.len() != 2 {
        return None;
    }
    let hi = match bytes[0] {
        b'0'..=b'9' => bytes[0] - b'0',
        b'a'..=b'f' => bytes[0] - b'a' + 10,
        _ => return None,
    };
    let lo = match bytes[1] {
        b'0'..=b'9' => bytes[1] - b'0',
        b'a'..=b'f' => bytes[1] - b'a' + 10,
        _ => return None,
    };
    Some((hi << 4) | lo)
}

/// Storage statistics.
#[derive(Debug, Clone)]
pub struct FsStats {
    pub count: usize,
    pub total_bytes: u64,
    pub pinned_count: usize,
    pub pinned_bytes: u64,
}

#[async_trait]
impl Store for FsBlobStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.put_sync(hash, &data)
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.put_many_sync(&items)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.get_sync(hash)
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.get_many_sync(hashes)
    }

    async fn get_range(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.get_range_sync(hash, start, end_inclusive)
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        self.blob_size_sync(hash)
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        Ok(self.exists(hash))
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        self.has_many_sync(hashes)
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.delete_sync(hash)
    }

    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        self.delete_many_sync(&hashes)
    }

    fn set_max_bytes(&self, max: u64) {
        self.max_bytes.store(max, Ordering::Relaxed);
    }

    fn max_bytes(&self) -> Option<u64> {
        let max = self.max_bytes.load(Ordering::Relaxed);
        if max > 0 {
            Some(max)
        } else {
            None
        }
    }

    async fn stats(&self) -> StoreStats {
        match self.stats() {
            Ok(fs_stats) => StoreStats {
                count: fs_stats.count as u64,
                bytes: fs_stats.total_bytes,
                pinned_count: fs_stats.pinned_count as u64,
                pinned_bytes: fs_stats.pinned_bytes,
            },
            Err(_) => StoreStats::default(),
        }
    }

    async fn evict_if_needed(&self) -> Result<u64, StoreError> {
        let max = self.max_bytes.load(Ordering::Relaxed);
        walk::evict_if_over_limit(&self.paths, &self.pins, &HashSet::new(), max)
    }

    async fn pin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.pins.pin(hash)
    }

    async fn unpin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.pins.unpin(hash)
    }

    fn pin_count(&self, hash: &Hash) -> u32 {
        self.pins.pin_count(hash)
    }
}

#[cfg(test)]
mod bench_tests;
#[cfg(test)]
mod concurrent_writes;
#[cfg(test)]
mod tests;
