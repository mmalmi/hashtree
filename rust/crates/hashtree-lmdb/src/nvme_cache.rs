//! Disposable 2-generation rotating NVMe LMDB blob cache for small Merkle/tree nodes.
//!
//! Authoritative durability always stays in the wrapped `base` store (for example
//! a mirrored-HDD `PoolStore`):
//! - Writes commit to `base` first; only after `base` succeeds are eligible small
//!   blobs (`len <= max_item_bytes`) cached on NVMe with `NO_SYNC | NO_META_SYNC`.
//! - Every cache hit is SHA-256 verified against the requested hash before being
//!   returned; any mismatch silently falls back to `base` so torn pages under
//!   `NO_SYNC` can never corrupt a read.
//! - `has` and `has_committed_many` always delegate to `base` so disposable cache
//!   presence is never mistaken for durable commitment.
//! - When the active generation reaches `max_bytes / 2`, the old warm generation
//!   is dropped (`remove_dir_all`), active becomes warm, and a fresh empty active
//!   generation opens — eliminating LMDB fragmentation and `last_accessed` write
//!   amplification while keeping hot nodes alive via warm-to-active promotion.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use hashtree_core::store::StoreStats;
use hashtree_core::{verify, Hash, Store, StoreError};
use heed::types::Bytes;
use heed::{Database, Env, EnvFlags, EnvOpenOptions};
use serde::{Deserialize, Serialize};

const CACHE_SCHEMA: &str = "hashtree/nvme-blob-cache@1";
const STATE_FILE_NAME: &str = "state.json";
const LOCK_FILE_NAME: &str = "cache.lock";
const BLOBS_DB_NAME: &str = "blobs";
const MIN_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const DEFAULT_MAX_ITEM_BYTES: usize = 64 * 1024;
const MAX_READ_WORKERS: usize = 16;

#[derive(Debug, Clone)]
pub struct NvmeBlobCacheConfig {
    pub cache_dir: PathBuf,
    pub max_bytes: u64,
    pub max_item_bytes: usize,
}

impl NvmeBlobCacheConfig {
    pub fn new(cache_dir: impl Into<PathBuf>, max_bytes: u64) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            max_bytes: max_bytes.max(MIN_TOTAL_BYTES),
            max_item_bytes: DEFAULT_MAX_ITEM_BYTES,
        }
    }

    pub fn with_max_item_bytes(mut self, max_item_bytes: usize) -> Self {
        self.max_item_bytes = max_item_bytes.max(1);
        self
    }

    fn per_gen_limit_bytes(&self) -> u64 {
        (self.max_bytes / 2).max(MIN_TOTAL_BYTES / 2)
    }

    fn per_gen_map_size(&self) -> usize {
        let limit = self.per_gen_limit_bytes();
        // Provide ~25% (at least 256 MiB) LMDB CoW headroom above the rotation trigger
        // so large batch commits never hit MDB_MAP_FULL before rotating.
        let headroom = (limit / 4).max(256 * 1024 * 1024);
        let desired = limit.saturating_add(headroom);
        let page = page_size::get() as u64;
        let aligned = desired.div_ceil(page).saturating_mul(page);
        usize::try_from(aligned).unwrap_or(usize::MAX - page as usize)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeBlobCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub warm_promotions: u64,
    pub writes: u64,
    pub corrupt_fallbacks: u64,
    pub rotations: u64,
    pub active_bytes: u64,
    pub warm_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheStateFile {
    schema: String,
    active_gen: u64,
    warm_gen: u64,
}

fn gen_dir(cache_dir: &Path, gen_id: u64) -> PathBuf {
    cache_dir.join(format!("gen-{gen_id}"))
}

struct GenEnv {
    gen_id: u64,
    dir: PathBuf,
    env: Env,
    blobs: Database<Bytes, Bytes>,
}

impl GenEnv {
    fn open(gen_id: u64, dir: PathBuf, map_size: usize) -> Result<Self, StoreError> {
        fs::create_dir_all(&dir).map_err(|e| {
            StoreError::Other(format!("create nvme cache dir {}: {e}", dir.display()))
        })?;
        let env = unsafe {
            EnvOpenOptions::new()
                .map_size(map_size)
                .max_dbs(2)
                .max_readers(256)
                .flags(EnvFlags::NO_SYNC | EnvFlags::NO_META_SYNC | EnvFlags::NO_READ_AHEAD)
                .open(&dir)
                .map_err(|e| {
                    StoreError::Other(format!("open nvme cache env {}: {e}", dir.display()))
                })?
        };
        let mut wtxn = env
            .write_txn()
            .map_err(|e| StoreError::Other(format!("nvme cache init write txn: {e}")))?;
        let blobs = env
            .create_database::<Bytes, Bytes>(&mut wtxn, Some(BLOBS_DB_NAME))
            .map_err(|e| StoreError::Other(format!("nvme cache create blobs db: {e}")))?;
        wtxn.commit()
            .map_err(|e| StoreError::Other(format!("nvme cache init commit: {e}")))?;
        Ok(Self {
            gen_id,
            dir,
            env,
            blobs,
        })
    }

    fn close_and_remove(self) {
        let dir = self.dir;
        self.env.prepare_for_closing().wait();
        let _ = fs::remove_dir_all(&dir);
    }

    fn used_bytes(&self) -> u64 {
        self.env.non_free_pages_size().unwrap_or_else(|_| {
            fs::metadata(self.dir.join("data.mdb"))
                .map(|m| m.len())
                .unwrap_or(0)
        })
    }

    fn file_bytes(&self) -> u64 {
        fs::metadata(self.dir.join("data.mdb"))
            .map(|m| m.len())
            .unwrap_or(0)
    }
}

struct CacheGenerations {
    active: GenEnv,
    warm: GenEnv,
}

struct ExclusiveFileLock {
    _file: File,
}

impl ExclusiveFileLock {
    fn acquire(path: &Path) -> Result<Self, StoreError> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| {
                StoreError::Other(format!("open nvme cache lock {}: {e}", path.display()))
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc != 0 {
                return Err(StoreError::Other(format!(
                    "lock nvme cache {}: {}",
                    path.display(),
                    std::io::Error::last_os_error()
                )));
            }
        }
        Ok(Self { _file: file })
    }
}

pub struct NvmeBlobCache<S: Store> {
    base: Arc<S>,
    config: NvmeBlobCacheConfig,
    _lock: ExclusiveFileLock,
    gens: RwLock<CacheGenerations>,
    hits: AtomicU64,
    misses: AtomicU64,
    warm_promotions: AtomicU64,
    writes: AtomicU64,
    corrupt_fallbacks: AtomicU64,
    rotations: AtomicU64,
}

impl<S: Store> NvmeBlobCache<S> {
    /// Open an existing 2-generation NVMe blob cache or self-heal by wiping and
    /// recreating clean empty generations if the directory is missing or damaged.
    pub fn open_or_reset(base: Arc<S>, config: NvmeBlobCacheConfig) -> Result<Self, StoreError> {
        fs::create_dir_all(&config.cache_dir).map_err(|e| {
            StoreError::Other(format!(
                "create nvme cache root {}: {e}",
                config.cache_dir.display()
            ))
        })?;
        let lock = ExclusiveFileLock::acquire(&config.cache_dir.join(LOCK_FILE_NAME))?;
        let gens = match Self::try_open_existing(&config) {
            Ok(gens) => gens,
            Err(_) => Self::reset_clean(&config)?,
        };
        Ok(Self {
            base,
            config,
            _lock: lock,
            gens: RwLock::new(gens),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            warm_promotions: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            corrupt_fallbacks: AtomicU64::new(0),
            rotations: AtomicU64::new(0),
        })
    }

    pub fn base(&self) -> &Arc<S> {
        &self.base
    }

    pub fn max_item_bytes(&self) -> usize {
        self.config.max_item_bytes
    }

    pub fn cache_stats(&self) -> NvmeBlobCacheStats {
        let gens = self.gens.read().unwrap();
        NvmeBlobCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            warm_promotions: self.warm_promotions.load(Ordering::Relaxed),
            writes: self.writes.load(Ordering::Relaxed),
            corrupt_fallbacks: self.corrupt_fallbacks.load(Ordering::Relaxed),
            rotations: self.rotations.load(Ordering::Relaxed),
            active_bytes: gens.active.used_bytes(),
            warm_bytes: gens.warm.used_bytes(),
        }
    }

    fn state_path(cache_dir: &Path) -> PathBuf {
        cache_dir.join(STATE_FILE_NAME)
    }

    fn write_state(cache_dir: &Path, active_gen: u64, warm_gen: u64) -> Result<(), StoreError> {
        let state = CacheStateFile {
            schema: CACHE_SCHEMA.to_string(),
            active_gen,
            warm_gen,
        };
        let bytes = serde_json::to_vec_pretty(&state)
            .map_err(|e| StoreError::Other(format!("encode nvme cache state: {e}")))?;
        let tmp = cache_dir.join("state.json.tmp");
        fs::write(&tmp, &bytes)
            .map_err(|e| StoreError::Other(format!("write nvme cache state tmp: {e}")))?;
        fs::rename(&tmp, Self::state_path(cache_dir))
            .map_err(|e| StoreError::Other(format!("rename nvme cache state: {e}")))?;
        Ok(())
    }

    fn cleanup_stale_gen_dirs(cache_dir: &Path, keep_a: u64, keep_b: u64) {
        let keep_a_name = format!("gen-{keep_a}");
        let keep_b_name = format!("gen-{keep_b}");
        if let Ok(entries) = fs::read_dir(cache_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with("gen-")
                    && name_str != keep_a_name
                    && name_str != keep_b_name
                {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
    }

    fn try_open_existing(config: &NvmeBlobCacheConfig) -> Result<CacheGenerations, StoreError> {
        let raw = fs::read(Self::state_path(&config.cache_dir))
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let state: CacheStateFile =
            serde_json::from_slice(&raw).map_err(|e| StoreError::Other(e.to_string()))?;
        if state.schema != CACHE_SCHEMA || state.active_gen == state.warm_gen {
            return Err(StoreError::Other("unexpected nvme cache schema".into()));
        }
        Self::cleanup_stale_gen_dirs(&config.cache_dir, state.active_gen, state.warm_gen);
        let map_size = config.per_gen_map_size();
        let active_dir = gen_dir(&config.cache_dir, state.active_gen);
        let warm_dir = gen_dir(&config.cache_dir, state.warm_gen);
        // If the configured cache budget was lowered below the size of an
        // existing generation file on disk, fail `try_open_existing` so
        // `open_or_reset` wipes the oversized generations and reclaims space.
        for dir in [&active_dir, &warm_dir] {
            if let Ok(meta) = fs::metadata(dir.join("data.mdb")) {
                if meta.len() > map_size as u64 {
                    return Err(StoreError::Other(
                        "nvme cache generation exceeds configured max_bytes".into(),
                    ));
                }
            }
        }
        let active = GenEnv::open(state.active_gen, active_dir, map_size)?;
        let warm = GenEnv::open(state.warm_gen, warm_dir, map_size)?;
        Ok(CacheGenerations { active, warm })
    }

    fn reset_clean(config: &NvmeBlobCacheConfig) -> Result<CacheGenerations, StoreError> {
        let mut max_seen_gen = 0u64;
        if let Ok(entries) = fs::read_dir(&config.cache_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if let Some(suffix) = name_str.strip_prefix("gen-") {
                    if let Ok(id) = suffix.parse::<u64>() {
                        max_seen_gen = max_seen_gen.max(id);
                    }
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
        let warm_gen = max_seen_gen.saturating_add(1);
        let active_gen = warm_gen.saturating_add(1);
        let map_size = config.per_gen_map_size();
        let active = GenEnv::open(active_gen, gen_dir(&config.cache_dir, active_gen), map_size)?;
        let warm = GenEnv::open(warm_gen, gen_dir(&config.cache_dir, warm_gen), map_size)?;
        Self::write_state(&config.cache_dir, active_gen, warm_gen)?;
        Ok(CacheGenerations { active, warm })
    }

    fn rotate_locked(&self, gens: &mut CacheGenerations) -> Result<(), StoreError> {
        let next_gen = gens.active.gen_id.max(gens.warm.gen_id).saturating_add(1);
        let next_dir = gen_dir(&self.config.cache_dir, next_gen);
        if next_dir.exists() {
            let _ = fs::remove_dir_all(&next_dir);
        }
        let fresh_active = GenEnv::open(next_gen, next_dir, self.config.per_gen_map_size())?;
        let new_warm_gen = gens.active.gen_id;
        Self::write_state(&self.config.cache_dir, next_gen, new_warm_gen)?;
        let prev_active = std::mem::replace(&mut gens.active, fresh_active);
        let old_warm = std::mem::replace(&mut gens.warm, prev_active);
        old_warm.close_and_remove();
        self.rotations.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Check which hashes currently exist in either cache generation (metadata-only,
    /// used by `warm-tree` to skip already-warmed Merkle nodes).
    pub fn has_many_cached_sync(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let gens = self.gens.read().unwrap();
        let active_rtxn = gens
            .active
            .env
            .read_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let warm_rtxn = gens
            .warm
            .env
            .read_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let mut present = Vec::with_capacity(hashes.len());
        for hash in hashes {
            let in_active = gens
                .active
                .blobs
                .get(&active_rtxn, hash.as_slice())
                .map_err(|e| StoreError::Other(e.to_string()))?
                .is_some();
            if in_active {
                present.push(true);
            } else {
                let in_warm = gens
                    .warm
                    .blobs
                    .get(&warm_rtxn, hash.as_slice())
                    .map_err(|e| StoreError::Other(e.to_string()))?
                    .is_some();
                present.push(in_warm);
            }
        }
        Ok(present)
    }

    /// Insert already-verified blobs directly into the NVMe cache without writing
    /// to `base` (used by `warm-tree` and read-through fill). Best-effort: rotates
    /// if the active generation reaches its budget and never fails callers on
    /// transient cache-space errors.
    pub fn insert_preverified_batch_sync(&self, mut items: Vec<(Hash, Vec<u8>)>) {
        items.retain(|(_, data)| data.len() <= self.config.max_item_bytes);
        if items.is_empty() {
            return;
        }
        items.sort_unstable_by_key(|(hash, _)| *hash);
        items.dedup_by_key(|(hash, _)| *hash);

        let per_gen_limit = self.config.per_gen_limit_bytes();
        let incoming_bytes: u64 = items
            .iter()
            .map(|(_, data)| (data.len() as u64).saturating_add(48))
            .sum();

        let mut gens = self.gens.write().unwrap();
        if gens.active.used_bytes().saturating_add(incoming_bytes) >= per_gen_limit
            || gens.active.file_bytes().saturating_add(incoming_bytes)
                >= self.config.per_gen_map_size() as u64
        {
            if self.rotate_locked(&mut gens).is_err() {
                return;
            }
        }

        // Write in bounded transactions (~64 MiB each) so a huge warm wave never
        // overflows the map or holds a gigantic dirty page set.
        const MAX_TXN_BYTES: usize = 64 * 1024 * 1024;
        let mut idx = 0usize;
        while idx < items.len() {
            if gens.active.used_bytes() >= per_gen_limit {
                if self.rotate_locked(&mut gens).is_err() {
                    return;
                }
            }
            let mut txn_bytes = 0usize;
            let start = idx;
            while idx < items.len()
                && (idx == start || txn_bytes + items[idx].1.len() <= MAX_TXN_BYTES)
            {
                txn_bytes += items[idx].1.len().saturating_add(48);
                idx += 1;
            }
            let slice = &items[start..idx];
            match Self::write_slice_to_active(&gens.active, slice) {
                Ok(written) => {
                    self.writes.fetch_add(written as u64, Ordering::Relaxed);
                }
                Err(_) => {
                    // Rotate once on MapFull / transient error and retry this slice.
                    if self.rotate_locked(&mut gens).is_ok() {
                        if let Ok(written) = Self::write_slice_to_active(&gens.active, slice) {
                            self.writes.fetch_add(written as u64, Ordering::Relaxed);
                        }
                    }
                    break;
                }
            }
        }
    }

    fn write_slice_to_active(
        active: &GenEnv,
        slice: &[(Hash, Vec<u8>)],
    ) -> Result<usize, heed::Error> {
        let mut wtxn = active.env.write_txn()?;
        let mut written = 0usize;
        for (hash, data) in slice {
            if active.blobs.get(&wtxn, hash.as_slice())?.is_none() {
                active
                    .blobs
                    .put(&mut wtxn, hash.as_slice(), data.as_slice())?;
                written += 1;
            }
        }
        wtxn.commit()?;
        Ok(written)
    }

    fn delete_from_cache_sync(&self, hashes: &[Hash]) {
        if hashes.is_empty() {
            return;
        }
        let gens = self.gens.write().unwrap();
        for gen in [&gens.active, &gens.warm] {
            if let Ok(mut wtxn) = gen.env.write_txn() {
                let mut changed = false;
                for hash in hashes {
                    if let Ok(true) = gen.blobs.delete(&mut wtxn, hash.as_slice()) {
                        changed = true;
                    }
                }
                if changed {
                    let _ = wtxn.commit();
                }
            }
        }
    }

    fn lookup_cached_sorted_unique(
        &self,
        unique: &[Hash],
    ) -> (Vec<Option<Vec<u8>>>, Vec<(Hash, Vec<u8>)>) {
        let gens = self.gens.read().unwrap();
        let active_env = &gens.active;
        let warm_env = &gens.warm;

        let lookup_slice = |start: usize,
                            slice: &[Hash]|
         -> (Vec<(usize, Vec<u8>)>, Vec<(Hash, Vec<u8>)>, u64, u64) {
            let Ok(active_rtxn) = active_env.env.read_txn() else {
                return (Vec::new(), Vec::new(), 0, 0);
            };
            let Ok(warm_rtxn) = warm_env.env.read_txn() else {
                return (Vec::new(), Vec::new(), 0, 0);
            };
            let mut found = Vec::new();
            let mut promotions = Vec::new();
            let mut hits = 0u64;
            let mut corrupt = 0u64;
            for (offset, hash) in slice.iter().enumerate() {
                if let Ok(Some(bytes)) = active_env.blobs.get(&active_rtxn, hash.as_slice()) {
                    if verify(hash, bytes) {
                        found.push((start + offset, bytes.to_vec()));
                        hits += 1;
                        continue;
                    }
                    corrupt += 1;
                }
                if let Ok(Some(bytes)) = warm_env.blobs.get(&warm_rtxn, hash.as_slice()) {
                    if verify(hash, bytes) {
                        let owned = bytes.to_vec();
                        promotions.push((*hash, owned.clone()));
                        found.push((start + offset, owned));
                        hits += 1;
                        continue;
                    }
                    corrupt += 1;
                }
            }
            (found, promotions, hits, corrupt)
        };

        let mut results: Vec<Option<Vec<u8>>> = vec![None; unique.len()];
        let mut all_promotions = Vec::new();
        let mut total_hits = 0u64;
        let mut total_corrupt = 0u64;

        if unique.len() >= 32 {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(MAX_READ_WORKERS)
                .min(unique.len() / 16)
                .max(1);
            if workers > 1 {
                let chunk_len = unique.len().div_ceil(workers);
                let parts = std::thread::scope(|scope| {
                    let handles: Vec<_> = unique
                        .chunks(chunk_len)
                        .enumerate()
                        .map(|(chunk_idx, slice)| {
                            let start = chunk_idx * chunk_len;
                            scope.spawn(move || lookup_slice(start, slice))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                        .collect::<Vec<_>>()
                });
                for (found, promos, hits, corrupt) in parts {
                    for (idx, bytes) in found {
                        results[idx] = Some(bytes);
                    }
                    all_promotions.extend(promos);
                    total_hits += hits;
                    total_corrupt += corrupt;
                }
            } else {
                let (found, promos, hits, corrupt) = lookup_slice(0, unique);
                for (idx, bytes) in found {
                    results[idx] = Some(bytes);
                }
                all_promotions = promos;
                total_hits = hits;
                total_corrupt = corrupt;
            }
        } else {
            let (found, promos, hits, corrupt) = lookup_slice(0, unique);
            for (idx, bytes) in found {
                results[idx] = Some(bytes);
            }
            all_promotions = promos;
            total_hits = hits;
            total_corrupt = corrupt;
        }

        if total_hits > 0 {
            self.hits.fetch_add(total_hits, Ordering::Relaxed);
        }
        if total_corrupt > 0 {
            self.corrupt_fallbacks
                .fetch_add(total_corrupt, Ordering::Relaxed);
        }
        (results, all_promotions)
    }
}

#[async_trait]
impl<S: Store> Store for NvmeBlobCache<S> {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        let cache_copy = if data.len() <= self.config.max_item_bytes {
            Some(data.clone())
        } else {
            None
        };
        let inserted = self.base.put(hash, data).await?;
        if let Some(bytes) = cache_copy {
            self.insert_preverified_batch_sync(vec![(hash, bytes)]);
        }
        Ok(inserted)
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        let max_item = self.config.max_item_bytes;
        let to_cache: Vec<(Hash, Vec<u8>)> = items
            .iter()
            .filter(|(_, data)| data.len() <= max_item)
            .map(|(h, d)| (*h, d.clone()))
            .collect();
        let inserted = self.base.put_many(items).await?;
        if !to_cache.is_empty() {
            self.insert_preverified_batch_sync(to_cache);
        }
        Ok(inserted)
    }

    async fn put_many_optimistic(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        let max_item = self.config.max_item_bytes;
        let to_cache: Vec<(Hash, Vec<u8>)> = items
            .iter()
            .filter(|(_, data)| data.len() <= max_item)
            .map(|(h, d)| (*h, d.clone()))
            .collect();
        let inserted = self.base.put_many_optimistic(items).await?;
        if !to_cache.is_empty() {
            self.insert_preverified_batch_sync(to_cache);
        }
        Ok(inserted)
    }

    async fn flush_pending(&self) -> Result<usize, StoreError> {
        self.base.flush_pending().await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let (mut cached, promotions) = self.lookup_cached_sorted_unique(&[*hash]);
        if let Some(bytes) = cached.pop().flatten() {
            if !promotions.is_empty() {
                self.warm_promotions
                    .fetch_add(promotions.len() as u64, Ordering::Relaxed);
                self.insert_preverified_batch_sync(promotions);
            }
            return Ok(Some(bytes));
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let result = self.base.get(hash).await?;
        if let Some(bytes) = &result {
            if bytes.len() <= self.config.max_item_bytes && verify(hash, bytes) {
                self.insert_preverified_batch_sync(vec![(*hash, bytes.clone())]);
            }
        }
        Ok(result)
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        if hashes.len() == 1 {
            return Ok(vec![self.get(&hashes[0]).await?]);
        }

        let mut indexed: Vec<(Hash, usize)> = hashes
            .iter()
            .copied()
            .enumerate()
            .map(|(idx, h)| (h, idx))
            .collect();
        indexed.sort_unstable_by_key(|(h, _)| *h);
        let mut unique: Vec<Hash> = Vec::with_capacity(indexed.len());
        for (h, _) in &indexed {
            if unique.last() != Some(h) {
                unique.push(*h);
            }
        }

        let (mut unique_values, mut to_insert) = self.lookup_cached_sorted_unique(&unique);
        let promoted_count = to_insert.len() as u64;

        let mut missing_positions = Vec::new();
        let mut missing_hashes = Vec::new();
        for (u_idx, (&hash, val)) in unique.iter().zip(unique_values.iter()).enumerate() {
            if val.is_none() {
                missing_positions.push(u_idx);
                missing_hashes.push(hash);
            }
        }

        if !missing_hashes.is_empty() {
            self.misses
                .fetch_add(missing_hashes.len() as u64, Ordering::Relaxed);
            let fetched = self.base.get_many(&missing_hashes).await?;
            let max_item = self.config.max_item_bytes;
            for ((u_idx, hash), bytes_opt) in missing_positions
                .into_iter()
                .zip(missing_hashes.into_iter())
                .zip(fetched)
            {
                if let Some(bytes) = bytes_opt {
                    if bytes.len() <= max_item && verify(&hash, &bytes) {
                        to_insert.push((hash, bytes.clone()));
                    }
                    unique_values[u_idx] = Some(bytes);
                }
            }
        }

        if promoted_count > 0 {
            self.warm_promotions
                .fetch_add(promoted_count, Ordering::Relaxed);
        }
        if !to_insert.is_empty() {
            self.insert_preverified_batch_sync(to_insert);
        }

        let mut out: Vec<Option<Vec<u8>>> = vec![None; hashes.len()];
        let mut u_idx = 0usize;
        for (idx_pos, (hash, orig_idx)) in indexed.iter().enumerate() {
            while unique[u_idx] != *hash {
                u_idx += 1;
            }
            let is_last_for_hash = indexed
                .get(idx_pos + 1)
                .map(|(next_h, _)| next_h != hash)
                .unwrap_or(true);
            out[*orig_idx] = if is_last_for_hash {
                unique_values[u_idx].take()
            } else {
                unique_values[u_idx].clone()
            };
        }
        Ok(out)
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
        self.base.has(hash).await
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        self.base.has_committed_many(hashes).await
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        let deleted = self.base.delete(hash).await?;
        self.delete_from_cache_sync(&[*hash]);
        Ok(deleted)
    }

    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        let copy = hashes.clone();
        let deleted = self.base.delete_many(hashes).await?;
        self.delete_from_cache_sync(&copy);
        Ok(deleted)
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

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::{sha256, MemoryStore};
    use std::sync::atomic::AtomicUsize;

    struct CountingStore {
        inner: MemoryStore,
        get_calls: AtomicUsize,
        get_many_items: AtomicUsize,
    }

    impl CountingStore {
        fn new() -> Self {
            Self {
                inner: MemoryStore::new(),
                get_calls: AtomicUsize::new(0),
                get_many_items: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Store for CountingStore {
        async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
            self.inner.put(hash, data).await
        }
        async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
            self.inner.put_many(items).await
        }
        async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
            self.get_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.get(hash).await
        }
        fn supports_batch_get(&self) -> bool {
            true
        }
        async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
            self.get_many_items
                .fetch_add(hashes.len(), Ordering::Relaxed);
            self.inner.get_many(hashes).await
        }
        async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
            self.inner.has(hash).await
        }
        async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
            self.inner.has_committed_many(hashes).await
        }
        async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
            self.inner.delete(hash).await
        }
        fn set_max_bytes(&self, max: u64) {
            self.inner.set_max_bytes(max);
        }
        fn max_bytes(&self) -> Option<u64> {
            self.inner.max_bytes()
        }
        async fn stats(&self) -> StoreStats {
            self.inner.stats().await
        }
        async fn evict_if_needed(&self) -> Result<u64, StoreError> {
            self.inner.evict_if_needed().await
        }
        async fn pin(&self, hash: &Hash) -> Result<(), StoreError> {
            self.inner.pin(hash).await
        }
        async fn unpin(&self, hash: &Hash) -> Result<(), StoreError> {
            self.inner.unpin(hash).await
        }
        fn pin_count(&self, hash: &Hash) -> u32 {
            self.inner.pin_count(hash)
        }
    }

    #[tokio::test]
    async fn read_through_write_through_media_bypass_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let base = Arc::new(CountingStore::new());

        let small_items: Vec<(Hash, Vec<u8>)> = (0..64u32)
            .map(|i| {
                let mut payload = vec![0u8; 2048];
                payload[..4].copy_from_slice(&i.to_le_bytes());
                (sha256(&payload), payload)
            })
            .collect();
        let large_payload = vec![0xABu8; 96 * 1024];
        let large_hash = sha256(&large_payload);
        base.put_many(small_items.clone()).await.unwrap();
        base.put(large_hash, large_payload.clone()).await.unwrap();

        let cfg = NvmeBlobCacheConfig::new(dir.path(), 128 * 1024 * 1024);
        {
            let cache = NvmeBlobCache::open_or_reset(Arc::clone(&base), cfg.clone()).unwrap();
            let hashes: Vec<Hash> = small_items.iter().map(|(h, _)| *h).collect();

            // Cold read populates NVMe cache.
            let got = cache.get_many(&hashes).await.unwrap();
            assert_eq!(got.len(), 64);
            assert_eq!(base.get_many_items.load(Ordering::Relaxed), 64);
            assert_eq!(cache.cache_stats().misses, 64);

            // Second read is 100% NVMe cache hits with 0 base reads.
            let got2 = cache.get_many(&hashes).await.unwrap();
            assert_eq!(got, got2);
            assert_eq!(base.get_many_items.load(Ordering::Relaxed), 64);
            assert_eq!(cache.cache_stats().hits, 64);

            // Large media blob (> 64 KiB) bypasses cache completely.
            assert_eq!(
                cache.get(&large_hash).await.unwrap(),
                Some(large_payload.clone())
            );
            assert_eq!(
                cache.get(&large_hash).await.unwrap(),
                Some(large_payload.clone())
            );
            assert_eq!(base.get_calls.load(Ordering::Relaxed), 2);
            assert_eq!(
                cache.has_many_cached_sync(&[large_hash]).unwrap(),
                vec![false]
            );

            // Write-through populates NVMe cache after base commit.
            let new_blob = b"fresh merkle btree node payload".to_vec();
            let new_hash = sha256(&new_blob);
            cache
                .put_many_optimistic(vec![(new_hash, new_blob.clone())])
                .await
                .unwrap();
            let before_base = base.get_calls.load(Ordering::Relaxed);
            assert_eq!(cache.get(&new_hash).await.unwrap(), Some(new_blob));
            assert_eq!(base.get_calls.load(Ordering::Relaxed), before_base);
        }

        // Reopen in a fresh instance: cache stays warm across process restarts!
        {
            let cache = NvmeBlobCache::open_or_reset(Arc::clone(&base), cfg).unwrap();
            let hashes: Vec<Hash> = small_items.iter().map(|(h, _)| *h).collect();
            let before_base = base.get_many_items.load(Ordering::Relaxed);
            let got = cache.get_many(&hashes).await.unwrap();
            assert_eq!(got.len(), 64);
            assert_eq!(base.get_many_items.load(Ordering::Relaxed), before_base);
            assert_eq!(cache.cache_stats().hits, 64);
        }
    }

    #[tokio::test]
    async fn corrupt_cache_entry_falls_back_to_base_and_self_heals_on_damaged_state() {
        let dir = tempfile::tempdir().unwrap();
        let base = Arc::new(CountingStore::new());
        let good = b"authoritative mirrored blob payload".to_vec();
        let hash = sha256(&good);
        base.put(hash, good.clone()).await.unwrap();

        let cfg = NvmeBlobCacheConfig::new(dir.path(), 128 * 1024 * 1024);
        {
            let cache = NvmeBlobCache::open_or_reset(Arc::clone(&base), cfg.clone()).unwrap();
            // Inject corrupt bytes directly into active LMDB under `hash`.
            {
                let gens = cache.gens.write().unwrap();
                let mut wtxn = gens.active.env.write_txn().unwrap();
                gens.active
                    .blobs
                    .put(&mut wtxn, hash.as_slice(), b"corrupted bytes")
                    .unwrap();
                wtxn.commit().unwrap();
            }
            let got = cache.get(&hash).await.unwrap();
            assert_eq!(got, Some(good.clone()));
            assert_eq!(cache.cache_stats().corrupt_fallbacks, 1);

            // Corrupting state.json on disk self-heals cleanly on next open.
        }
        fs::write(dir.path().join(STATE_FILE_NAME), b"{not-valid-json").unwrap();
        let cache = NvmeBlobCache::open_or_reset(Arc::clone(&base), cfg).unwrap();
        assert_eq!(cache.get(&hash).await.unwrap(), Some(good));
    }

    #[tokio::test]
    async fn rotation_promotes_warm_hits_and_evicts_cold_entries() {
        let dir = tempfile::tempdir().unwrap();
        let base = Arc::new(CountingStore::new());
        let hot = b"hot merkle root node".to_vec();
        let hot_hash = sha256(&hot);
        let cold = b"cold superseded node".to_vec();
        let cold_hash = sha256(&cold);
        base.put_many(vec![(hot_hash, hot.clone()), (cold_hash, cold.clone())])
            .await
            .unwrap();

        let cfg = NvmeBlobCacheConfig::new(dir.path(), 128 * 1024 * 1024);
        let cache = NvmeBlobCache::open_or_reset(Arc::clone(&base), cfg).unwrap();
        cache.insert_preverified_batch_sync(vec![
            (hot_hash, hot.clone()),
            (cold_hash, cold.clone()),
        ]);

        // Rotate once: hot + cold move to warm.
        {
            let mut gens = cache.gens.write().unwrap();
            cache.rotate_locked(&mut gens).unwrap();
        }
        // Touch `hot` -> promoted from warm into active!
        assert_eq!(cache.get(&hot_hash).await.unwrap(), Some(hot.clone()));
        assert_eq!(cache.cache_stats().warm_promotions, 1);

        // Rotate a second time: old warm (`cold`) is dropped; `hot` survives in warm!
        {
            let mut gens = cache.gens.write().unwrap();
            cache.rotate_locked(&mut gens).unwrap();
        }
        assert_eq!(
            cache.has_many_cached_sync(&[hot_hash, cold_hash]).unwrap(),
            vec![true, false]
        );
        // `has_committed_many` always delegates to base (both still exist in base).
        assert_eq!(
            cache
                .has_committed_many(&[hot_hash, cold_hash])
                .await
                .unwrap(),
            vec![true, true]
        );
    }

    #[tokio::test]
    async fn shrinking_max_bytes_resets_oversized_generations() {
        let dir = tempfile::tempdir().unwrap();
        let base = Arc::new(CountingStore::new());
        let data = b"cached-before-shrink".to_vec();
        let hash = sha256(&data);
        base.put(hash, data.clone()).await.unwrap();

        let big_cfg = NvmeBlobCacheConfig::new(dir.path(), 512 * 1024 * 1024);
        {
            let cache = NvmeBlobCache::open_or_reset(Arc::clone(&base), big_cfg.clone()).unwrap();
            cache.insert_preverified_batch_sync(vec![(hash, data.clone())]);
            assert_eq!(cache.has_many_cached_sync(&[hash]).unwrap(), vec![true]);
        }
        // Simulate an oversized existing generation file larger than the new
        // smaller budget's `per_gen_map_size()`.
        let small_cfg = NvmeBlobCacheConfig::new(dir.path(), 128 * 1024 * 1024);
        let state: CacheStateFile =
            serde_json::from_slice(&fs::read(dir.path().join(STATE_FILE_NAME)).unwrap()).unwrap();
        let active_mdb = gen_dir(dir.path(), state.active_gen).join("data.mdb");
        let oversized_len = small_cfg.per_gen_map_size() as u64 + 65_536;
        fs::OpenOptions::new()
            .write(true)
            .open(&active_mdb)
            .unwrap()
            .set_len(oversized_len)
            .unwrap();

        let cache = NvmeBlobCache::open_or_reset(Arc::clone(&base), small_cfg.clone()).unwrap();
        let reset_state: CacheStateFile =
            serde_json::from_slice(&fs::read(dir.path().join(STATE_FILE_NAME)).unwrap()).unwrap();
        let reset_mdb = gen_dir(dir.path(), reset_state.active_gen).join("data.mdb");
        assert!(
            fs::metadata(&reset_mdb).unwrap().len() <= small_cfg.per_gen_map_size() as u64,
            "oversized generation must be reset to fit the smaller budget"
        );
        // Reads still succeed transparently from base after reset.
        assert_eq!(cache.get(&hash).await.unwrap(), Some(data));
    }
}
