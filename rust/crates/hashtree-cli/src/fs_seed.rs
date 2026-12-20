//! Zero-copy filesystem seeding store for `htree` (Rust counterpart to
//! `iris-torrents/src/fs-seed-hashtree.ts`).
//!
//! Indexes existing download/seedbox folders (qBittorrent, Transmission,
//! rTorrent, or plain directories) by mapping leaf chunks to `(path, offset,
//! length)` byte ranges without duplicating terabytes of payload into LMDB.
//! Only tiny internal Merkle tree nodes are stored in `HashtreeStore`.
//! Every disk read verifies file size/mtime and `SHA256(bytes) == hash`
//! before serving.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use hashtree_core::{
    from_hex, nhash_encode, sha256, to_hex, Cid, DirEntry, Hash, HashTree, HashTreeConfig,
    LinkType, Store, DEFAULT_CHUNK_SIZE,
};
use hashtree_network::RootBloomTable;
use serde::{Deserialize, Serialize};

use crate::storage::{HashtreeStore, StorageRouter};

const FS_SEEDS_INDEX_FILE: &str = "fs-seeds.json";
const MAX_FS_CHUNK_BYTES: usize = 16 * 1024 * 1024;
/// Bound secondary hash -> source_id map used for earning attribution on CAS-stored trees.
const MAX_TRACKED_SOURCE_HASHES: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SeedSourceKind {
    WatchDir,
    Manual,
    AutoCurated,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SeedContentKind {
    #[default]
    Torrent,
    Hashtree,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsChunkRef {
    pub path: PathBuf,
    pub offset: u64,
    pub length: u64,
    pub mtime_secs: u64,
    pub file_size: u64,
    pub source_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeededTorrentRecord {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nhash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_hash_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infohash_v1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infohash_v2: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btinfo_hash_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magnet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub source_kind: SeedSourceKind,
    #[serde(default)]
    pub content_kind: SeedContentKind,
    pub size_bytes: u64,
    pub chunk_count: usize,
    pub pinned: bool,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub added_at: u64,
    pub last_served_at: u64,
    pub bytes_served: u64,
    pub earned_msat: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedFsSeedState {
    version: u32,
    #[serde(default)]
    watch_dirs: Vec<PathBuf>,
    #[serde(default)]
    sources: HashMap<String, SeededTorrentRecord>,
    #[serde(default)]
    chunks: HashMap<String, FsChunkRef>,
}

#[derive(Default)]
struct SourceCounters {
    bytes_served: AtomicU64,
    earned_msat: AtomicU64,
    last_served_at: AtomicU64,
}

impl SourceCounters {
    fn from_record(rec: &SeededTorrentRecord) -> Self {
        Self {
            bytes_served: AtomicU64::new(rec.bytes_served),
            earned_msat: AtomicU64::new(rec.earned_msat),
            last_served_at: AtomicU64::new(rec.last_served_at),
        }
    }

    fn apply_to(&self, rec: &mut SeededTorrentRecord) {
        rec.bytes_served = self.bytes_served.load(Ordering::Relaxed);
        rec.earned_msat = self.earned_msat.load(Ordering::Relaxed);
        rec.last_served_at = self.last_served_at.load(Ordering::Relaxed);
    }
}

#[derive(Default)]
struct FsSeedIndex {
    watch_dirs: Vec<PathBuf>,
    sources: HashMap<String, SeededTorrentRecord>,
    counters: HashMap<String, Arc<SourceCounters>>,
    chunks: HashMap<Hash, FsChunkRef>,
    /// Secondary hash -> source_id map for roots, btinfo/v2 hashes, and CAS-stored tree chunks.
    hash_to_source: HashMap<Hash, String>,
}

/// Thread-safe zero-copy filesystem seed index persisted under `<data_dir>/fs-seeds.json`.
pub struct FsSeedStore {
    index_path: PathBuf,
    inner: RwLock<FsSeedIndex>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn file_mtime_secs(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_partial_download_name(name: &str) -> bool {
    if name.starts_with('.') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".part")
        || lower.ends_with(".!qb")
        || lower.ends_with(".crdownload")
        || lower.ends_with(".tmp")
        || lower.ends_with(".aria2")
}

impl FsSeedStore {
    pub fn open(data_dir: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir).context("create data dir for fs-seed store")?;
        let index_path = data_dir.join(FS_SEEDS_INDEX_FILE);
        let mut idx = FsSeedIndex::default();
        if index_path.exists() {
            if let Ok(raw) = fs::read(&index_path) {
                if let Ok(state) = serde_json::from_slice::<PersistedFsSeedState>(&raw) {
                    idx.watch_dirs = state.watch_dirs;
                    for (id, rec) in &state.sources {
                        idx.counters
                            .insert(id.clone(), Arc::new(SourceCounters::from_record(rec)));
                        register_record_hashes_in_map(rec, &mut idx.hash_to_source);
                    }
                    idx.sources = state.sources;
                    for (hex, chunk) in state.chunks {
                        if let Ok(hash) = from_hex(&hex) {
                            idx.chunks.insert(hash, chunk);
                        }
                    }
                }
            }
        }
        Ok(Self {
            index_path,
            inner: RwLock::new(idx),
        })
    }

    pub fn save(&self) -> Result<()> {
        let state = {
            let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
            let mut chunks = HashMap::with_capacity(inner.chunks.len());
            for (hash, entry) in &inner.chunks {
                chunks.insert(to_hex(hash), entry.clone());
            }
            let mut sources = HashMap::with_capacity(inner.sources.len());
            for (id, rec) in &inner.sources {
                let mut snap = rec.clone();
                if let Some(c) = inner.counters.get(id) {
                    c.apply_to(&mut snap);
                }
                sources.insert(id.clone(), snap);
            }
            PersistedFsSeedState {
                version: 1,
                watch_dirs: inner.watch_dirs.clone(),
                sources,
                chunks,
            }
        };
        let encoded = serde_json::to_vec_pretty(&state).context("serialize fs-seed state")?;
        let tmp = self.index_path.with_extension("json.tmp");
        fs::write(&tmp, encoded).context("write fs-seed tmp file")?;
        fs::rename(&tmp, &self.index_path).context("replace fs-seed index file")?;
        Ok(())
    }

    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .watch_dirs
            .clone()
    }

    pub fn add_watch_dir(&self, dir: PathBuf) -> Result<bool> {
        let canonical = fs::canonicalize(&dir).unwrap_or(dir);
        let added = {
            let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
            if inner.watch_dirs.contains(&canonical) {
                false
            } else {
                inner.watch_dirs.push(canonical);
                true
            }
        };
        if added {
            self.save()?;
        }
        Ok(added)
    }

    pub fn remove_watch_dir(&self, dir: &Path) -> Result<bool> {
        let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let removed = {
            let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
            let before = inner.watch_dirs.len();
            inner.watch_dirs.retain(|p| p != &canonical && p != dir);
            inner.watch_dirs.len() != before
        };
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    pub fn list_sources(&self) -> Vec<SeededTorrentRecord> {
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let mut out: Vec<SeededTorrentRecord> = inner
            .sources
            .values()
            .map(|rec| {
                let mut snap = rec.clone();
                if let Some(c) = inner.counters.get(&rec.id) {
                    c.apply_to(&mut snap);
                }
                snap
            })
            .collect();
        out.sort_by(|a, b| {
            b.added_at
                .cmp(&a.added_at)
                .then_with(|| a.name.cmp(&b.name))
        });
        out
    }

    pub fn get_source(&self, id: &str) -> Option<SeededTorrentRecord> {
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let mut snap = inner.sources.get(id)?.clone();
        if let Some(c) = inner.counters.get(id) {
            c.apply_to(&mut snap);
        }
        Some(snap)
    }

    pub fn upsert_source(
        &self,
        record: SeededTorrentRecord,
        bloom: Option<&RootBloomTable>,
    ) -> Result<()> {
        if let Some(bloom) = bloom {
            register_record_in_bloom(&record, bloom);
        }
        {
            let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
            register_record_hashes_in_map(&record, &mut inner.hash_to_source);
            inner
                .counters
                .entry(record.id.clone())
                .or_insert_with(|| Arc::new(SourceCounters::from_record(&record)));
            inner.sources.insert(record.id.clone(), record);
        }
        self.save()
    }

    /// Associate additional CAS-stored tree/child blob hashes with `source_id` so
    /// paid retrieval earnings on any blob in the tree credit that source for eviction.
    pub fn register_source_hashes(&self, source_id: &str, hashes: &[Hash]) {
        if hashes.is_empty() {
            return;
        }
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        if !inner.sources.contains_key(source_id) {
            return;
        }
        for &hash in hashes {
            if inner.hash_to_source.len() >= MAX_TRACKED_SOURCE_HASHES
                && !inner.hash_to_source.contains_key(&hash)
            {
                break;
            }
            inner.hash_to_source.insert(hash, source_id.to_owned());
        }
    }

    /// Check whether a root hash or BitTorrent infohash is already tracked by any seeded source.
    pub fn has_root_or_infohash(
        &self,
        root_hex: Option<&str>,
        infohash_v1: Option<&str>,
        infohash_v2: Option<&str>,
    ) -> bool {
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        if let Some(rh) = root_hex {
            if let Ok(hash) = from_hex(rh) {
                if inner.hash_to_source.contains_key(&hash) {
                    return true;
                }
            }
        }
        inner.sources.values().any(|s| {
            root_hex.is_some_and(|rh| {
                s.root_hash_hex
                    .as_deref()
                    .is_some_and(|x| x.eq_ignore_ascii_case(rh))
            }) || infohash_v1.is_some_and(|v1| {
                s.infohash_v1
                    .as_deref()
                    .is_some_and(|x| x.eq_ignore_ascii_case(v1))
            }) || infohash_v2.is_some_and(|v2| {
                s.infohash_v2
                    .as_deref()
                    .is_some_and(|x| x.eq_ignore_ascii_case(v2))
            })
        })
    }

    /// Count currently tracked `AutoCurated` sources.
    pub fn auto_curated_count(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .sources
            .values()
            .filter(|s| s.source_kind == SeedSourceKind::AutoCurated)
            .count()
    }

    /// Populate `bloom` with every seeded root / `infohash_v2` / `btinfo` currently tracked.
    pub fn populate_bloom(&self, bloom: &RootBloomTable) {
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        for record in inner.sources.values() {
            register_record_in_bloom(record, bloom);
        }
    }

    pub fn total_indexed_bytes(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .sources
            .values()
            .map(|s| s.size_bytes)
            .sum()
    }

    pub fn total_bytes_served(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .counters
            .values()
            .map(|c| c.bytes_served.load(Ordering::Relaxed))
            .sum()
    }

    pub fn chunk_count(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .chunks
            .len()
    }

    /// O(1) membership check for `StorageRouter::has`.
    pub fn has_sync(&self, hash: &Hash) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .chunks
            .contains_key(hash)
    }

    /// O(1) size lookup for `StorageRouter::blob_size_sync` and `PaidBlobProvider::size_probe`.
    pub fn blob_size_sync(&self, hash: &Hash) -> Option<u64> {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .chunks
            .get(hash)
            .map(|c| c.length)
    }

    /// Zero-copy read of a verified chunk straight from the underlying file on disk.
    /// Rejects modified or truncated files and strictly verifies `SHA256(bytes) == hash`.
    /// Completely write-lock-free on the hot read path.
    pub fn get_sync(&self, hash: &Hash) -> Option<Vec<u8>> {
        let (chunk_ref, counter) = {
            let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
            let cref = inner.chunks.get(hash)?.clone();
            let counter = inner.counters.get(&cref.source_id).cloned();
            (cref, counter)
        };
        if chunk_ref.length as usize > MAX_FS_CHUNK_BYTES {
            return None;
        }
        let meta = fs::metadata(&chunk_ref.path).ok()?;
        if !meta.is_file()
            || meta.len() != chunk_ref.file_size
            || file_mtime_secs(&meta) != chunk_ref.mtime_secs
        {
            return None;
        }
        let mut file = File::open(&chunk_ref.path).ok()?;
        file.seek(SeekFrom::Start(chunk_ref.offset)).ok()?;
        let mut buf = vec![0u8; chunk_ref.length as usize];
        file.read_exact(&mut buf).ok()?;
        if sha256(&buf) != *hash {
            return None;
        }
        if let Some(counter) = counter {
            counter
                .bytes_served
                .fetch_add(chunk_ref.length, Ordering::Relaxed);
            counter.last_served_at.store(now_secs(), Ordering::Relaxed);
        }
        Some(buf)
    }

    pub fn get_range_sync(&self, hash: &Hash, start: u64, end_inclusive: u64) -> Option<Vec<u8>> {
        let data = self.get_sync(hash)?;
        let len = data.len() as u64;
        if start >= len || start > end_inclusive {
            return None;
        }
        let end = end_inclusive.min(len - 1) as usize;
        Some(data[start as usize..=end].to_vec())
    }

    /// Record earned millisats against a seeded source (lock-free atomic update).
    pub fn record_source_earning(&self, source_id: &str, msat: u64) {
        let counter = self
            .inner
            .read()
            .ok()
            .and_then(|inner| inner.counters.get(source_id).cloned());
        if let Some(counter) = counter {
            counter.earned_msat.fetch_add(msat, Ordering::Relaxed);
            counter.last_served_at.store(now_secs(), Ordering::Relaxed);
        }
    }

    /// Attribute a paid retrieval earning (`msat`) for `hash` to its owning seeded
    /// source (either a zero-copy filesystem chunk or a tracked CAS root/tree blob).
    /// Returns `true` if `hash` belonged to a tracked seeded source.
    pub fn record_hash_earning(&self, hash: &Hash, msat: u64) -> bool {
        if msat == 0 {
            return false;
        }
        let counter = self.inner.read().ok().and_then(|inner| {
            let source_id = inner
                .chunks
                .get(hash)
                .map(|c| c.source_id.as_str())
                .or_else(|| inner.hash_to_source.get(hash).map(String::as_str))?;
            inner.counters.get(source_id).cloned()
        });
        if let Some(counter) = counter {
            counter.earned_msat.fetch_add(msat, Ordering::Relaxed);
            counter.last_served_at.store(now_secs(), Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// Remove a seeded source from the index (NEVER deletes user files on disk).
    pub fn remove_source(&self, id: &str, bloom: Option<&RootBloomTable>) -> Result<bool> {
        let removed = {
            let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
            let Some(record) = inner.sources.remove(id) else {
                return Ok(false);
            };
            inner.counters.remove(id);
            inner.chunks.retain(|_, c| c.source_id != id);
            inner.hash_to_source.retain(|_, sid| sid != id);
            record
        };
        if let Some(bloom) = bloom {
            unregister_record_from_bloom(&removed, bloom);
        }
        self.save()?;
        Ok(true)
    }

    /// Index a local file or directory zero-copy into public (unencrypted) Hashtree
    /// chunks: only tiny Merkle tree nodes are stored in `metadata_store`, while
    /// leaf chunks stay on disk at `(path, offset, length)`.
    pub async fn index_path_zero_copy(
        &self,
        metadata_store: &HashtreeStore,
        path: &Path,
        source_kind: SeedSourceKind,
        bloom: Option<&RootBloomTable>,
    ) -> Result<SeededTorrentRecord> {
        let canonical =
            fs::canonicalize(path).with_context(|| format!("resolve path {}", path.display()))?;
        let meta =
            fs::metadata(&canonical).with_context(|| format!("stat {}", canonical.display()))?;
        let name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("seed")
            .to_string();
        let source_id = format!(
            "fs:{}",
            to_hex(&sha256(canonical.to_string_lossy().as_bytes()))[..16].to_string()
        );

        let mut captured_chunks: Vec<(Hash, FsChunkRef)> = Vec::new();
        let (root_cid, total_bytes) = if meta.is_file() {
            let (cid, size, _lt) = index_single_file_zero_copy(
                metadata_store.store_arc(),
                &canonical,
                &source_id,
                &mut captured_chunks,
            )
            .await?;
            (cid, size)
        } else if meta.is_dir() {
            index_directory_zero_copy(
                metadata_store.store_arc(),
                &canonical,
                &source_id,
                &mut captured_chunks,
            )
            .await?
        } else {
            bail!("unsupported filesystem entry: {}", canonical.display());
        };

        // Check for a companion `<name>.torrent` alongside the file/folder so
        // infohashes and `btinfo` bridge metadata are linked automatically.
        let mut infohash_v1 = None;
        let mut infohash_v2 = None;
        let mut btinfo_hash_hex = None;
        let companion_torrent = canonical.with_extension(
            canonical
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!("{e}.torrent"))
                .unwrap_or_else(|| "torrent".to_string()),
        );
        if companion_torrent.is_file() {
            if let Ok(raw_torrent) = fs::read(&companion_torrent) {
                if let Ok(parsed) = hashtree_bittorrent::parse_torrent_bytes(&raw_torrent) {
                    infohash_v1 = parsed.info_hash_v1.map(|h| hex::encode(h));
                    infohash_v2 = parsed.info_hash_v2.map(|h| hex::encode(h));
                    let btinfo = sha256(&parsed.raw_info_bytes);
                    let _ = metadata_store
                        .store_arc()
                        .put(btinfo, parsed.raw_info_bytes)
                        .await;
                    btinfo_hash_hex = Some(to_hex(&btinfo));
                }
            }
        }

        let nhash = nhash_encode(&root_cid.hash).ok();
        let root_hash_hex = Some(to_hex(&root_cid.hash));
        let chunk_count = captured_chunks.len();
        let now = now_secs();

        // Preserve existing stats if re-indexing an existing source.
        let prev = self.get_source(&source_id);
        let content_kind = if infohash_v1.is_some() || infohash_v2.is_some() {
            SeedContentKind::Torrent
        } else {
            SeedContentKind::File
        };
        let record = SeededTorrentRecord {
            id: source_id.clone(),
            name,
            nhash,
            root_hash_hex,
            infohash_v1,
            infohash_v2,
            btinfo_hash_hex,
            magnet: prev.as_ref().and_then(|p| p.magnet.clone()),
            path: Some(canonical.to_string_lossy().into_owned()),
            source_kind,
            content_kind,
            size_bytes: total_bytes,
            chunk_count,
            pinned: prev
                .as_ref()
                .map_or(source_kind != SeedSourceKind::AutoCurated, |p| p.pinned),
            status: "seeding".to_string(),
            error: None,
            added_at: prev.as_ref().map_or(now, |p| p.added_at),
            last_served_at: prev.as_ref().map_or(0, |p| p.last_served_at),
            bytes_served: prev.as_ref().map_or(0, |p| p.bytes_served),
            earned_msat: prev.as_ref().map_or(0, |p| p.earned_msat),
        };

        {
            let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
            inner.chunks.retain(|_, c| c.source_id != source_id);
            inner.hash_to_source.retain(|_, sid| sid != &source_id);
            for (h, cref) in captured_chunks {
                inner.chunks.insert(h, cref);
            }
            register_record_hashes_in_map(&record, &mut inner.hash_to_source);
            inner
                .counters
                .entry(source_id.clone())
                .or_insert_with(|| Arc::new(SourceCounters::from_record(&record)));
            inner.sources.insert(source_id, record.clone());
        }
        if let Some(bloom) = bloom {
            register_record_in_bloom(&record, bloom);
        }
        self.save()?;
        Ok(record)
    }

    /// Scan all configured `watch_dirs` and zero-copy index any new top-level entries
    /// (skipping hidden files and in-progress `.part` / `.!qB` / `.crdownload` files).
    pub async fn scan_watch_dirs(
        &self,
        metadata_store: &HashtreeStore,
        bloom: Option<&RootBloomTable>,
    ) -> Result<usize> {
        let dirs = self.watch_dirs();
        let existing_paths: HashSet<String> = {
            let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
            inner
                .sources
                .values()
                .filter_map(|s| s.path.clone())
                .collect()
        };
        let mut newly_indexed = 0usize;
        for dir in dirs {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if is_partial_download_name(name) || name.ends_with(".torrent") {
                    continue;
                }
                let canonical = fs::canonicalize(&path).unwrap_or(path.clone());
                let key = canonical.to_string_lossy().into_owned();
                if existing_paths.contains(&key) {
                    continue;
                }
                match self
                    .index_path_zero_copy(
                        metadata_store,
                        &canonical,
                        SeedSourceKind::WatchDir,
                        bloom,
                    )
                    .await
                {
                    Ok(_) => newly_indexed += 1,
                    Err(err) => {
                        tracing::debug!("watch-dir skip {}: {err}", canonical.display());
                    }
                }
            }
        }
        Ok(newly_indexed)
    }

    /// Evict lowest-value `AutoCurated` sources (never touching `pinned` or `WatchDir`
    /// sources) until total auto-curated bytes <= `max_bytes`.
    /// Score = `(earned_msat + bytes_served / 1024 + 1) / (size_gb * age_days)`.
    pub fn evict_auto_curated_to_budget(
        &self,
        max_bytes: u64,
        bloom: Option<&RootBloomTable>,
    ) -> Result<Vec<String>> {
        let evicted = self.evict_auto_curated_records_to_budget(max_bytes, bloom)?;
        Ok(evicted.into_iter().map(|r| r.id).collect())
    }

    /// Same as [`Self::evict_auto_curated_to_budget`], returning the full evicted records
    /// so callers can unpin their roots from `HashtreeStore`.
    pub fn evict_auto_curated_records_to_budget(
        &self,
        max_bytes: u64,
        bloom: Option<&RootBloomTable>,
    ) -> Result<Vec<SeededTorrentRecord>> {
        let now = now_secs();
        let evicted_records: Vec<SeededTorrentRecord> = {
            let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
            let mut auto_bytes: u64 = inner
                .sources
                .values()
                .filter(|s| s.source_kind == SeedSourceKind::AutoCurated && !s.pinned)
                .map(|s| s.size_bytes)
                .sum();
            if auto_bytes <= max_bytes {
                return Ok(Vec::new());
            }
            let mut candidates: Vec<(String, f64, u64)> = inner
                .sources
                .values()
                .filter(|s| s.source_kind == SeedSourceKind::AutoCurated && !s.pinned)
                .map(|s| {
                    let size_gb = (s.size_bytes as f64 / 1_000_000_000.0).max(0.01);
                    let age_days = (now.saturating_sub(s.added_at) as f64 / 86_400.0).max(0.1);
                    let (earned_msat, bytes_served) =
                        inner
                            .counters
                            .get(&s.id)
                            .map_or((s.earned_msat, s.bytes_served), |c| {
                                (
                                    c.earned_msat.load(Ordering::Relaxed),
                                    c.bytes_served.load(Ordering::Relaxed),
                                )
                            });
                    let value = earned_msat as f64 + (bytes_served as f64 / 1024.0) + 1.0;
                    (s.id.clone(), value / (size_gb * age_days), s.size_bytes)
                })
                .collect();
            // Lowest revenue/activity per GB-day evicted first.
            candidates.sort_by(|a, b| a.1.total_cmp(&b.1));
            let mut removed = Vec::new();
            for (id, _score, bytes) in candidates {
                if auto_bytes <= max_bytes {
                    break;
                }
                if let Some(rec) = inner.sources.remove(&id) {
                    inner.counters.remove(&id);
                    inner.chunks.retain(|_, c| c.source_id != id);
                    inner.hash_to_source.retain(|_, sid| sid != &id);
                    auto_bytes = auto_bytes.saturating_sub(bytes);
                    removed.push(rec);
                }
            }
            removed
        };
        if let Some(bloom) = bloom {
            for rec in &evicted_records {
                unregister_record_from_bloom(rec, bloom);
            }
        }
        if !evicted_records.is_empty() {
            self.save()?;
        }
        Ok(evicted_records)
    }
}

fn register_record_hashes_in_map(record: &SeededTorrentRecord, map: &mut HashMap<Hash, String>) {
    for hex_opt in [
        &record.root_hash_hex,
        &record.infohash_v2,
        &record.btinfo_hash_hex,
    ] {
        if let Some(hex_str) = hex_opt {
            if let Ok(hash) = from_hex(hex_str) {
                if map.len() < MAX_TRACKED_SOURCE_HASHES || map.contains_key(&hash) {
                    map.insert(hash, record.id.clone());
                }
            }
        }
    }
}

fn register_record_in_bloom(record: &SeededTorrentRecord, bloom: &RootBloomTable) {
    for hex_opt in [
        &record.root_hash_hex,
        &record.infohash_v2,
        &record.btinfo_hash_hex,
    ] {
        if let Some(hex_str) = hex_opt {
            if let Ok(hash) = from_hex(hex_str) {
                bloom.insert_local(hash);
            }
        }
    }
}

fn unregister_record_from_bloom(record: &SeededTorrentRecord, bloom: &RootBloomTable) {
    for hex_opt in [
        &record.root_hash_hex,
        &record.infohash_v2,
        &record.btinfo_hash_hex,
    ] {
        if let Some(hex_str) = hex_opt {
            if let Ok(hash) = from_hex(hex_str) {
                bloom.remove_local(&hash);
            }
        }
    }
}

/// Intercepts leaf chunk writes during `HashTree::put_file_from_reader`? Instead we
/// stream chunks directly with `DEFAULT_CHUNK_SIZE`, record leaf `(path, offset, length)`
/// in `captured_chunks`, and build the internal Hashtree nodes in `metadata_store`!
async fn index_single_file_zero_copy(
    metadata_store: Arc<StorageRouter>,
    path: &Path,
    source_id: &str,
    captured_chunks: &mut Vec<(Hash, FsChunkRef)>,
) -> Result<(Cid, u64, LinkType)> {
    let meta = fs::metadata(path)?;
    let file_size = meta.len();
    let mtime_secs = file_mtime_secs(&meta);
    let mut file = File::open(path)?;

    let mut leaf_links: Vec<hashtree_core::Link> = Vec::new();
    let mut offset = 0u64;
    let mut buf = vec![0u8; DEFAULT_CHUNK_SIZE];

    while offset < file_size {
        let to_read = ((file_size - offset) as usize).min(DEFAULT_CHUNK_SIZE);
        file.read_exact(&mut buf[..to_read])?;
        let chunk_hash = sha256(&buf[..to_read]);
        captured_chunks.push((
            chunk_hash,
            FsChunkRef {
                path: path.to_path_buf(),
                offset,
                length: to_read as u64,
                mtime_secs,
                file_size,
                source_id: source_id.to_owned(),
            },
        ));
        leaf_links.push(hashtree_core::Link {
            hash: chunk_hash,
            name: None,
            size: to_read as u64,
            key: None,
            link_type: LinkType::Blob,
            meta: None,
        });
        offset += to_read as u64;
    }

    if leaf_links.is_empty() {
        let empty_hash = sha256(&[]);
        metadata_store.put(empty_hash, Vec::new()).await?;
        return Ok((Cid::public(empty_hash), 0, LinkType::Blob));
    }
    if leaf_links.len() == 1 {
        return Ok((Cid::public(leaf_links[0].hash), file_size, LinkType::Blob));
    }

    // Build internal Hashtree fanout nodes in `metadata_store` (unencrypted public tree)
    // without ever copying leaf bytes into LMDB.
    let tree = HashTree::new(HashTreeConfig::new(metadata_store).public());
    let root_cid = tree.build_tree_from_links(leaf_links, file_size).await?;
    Ok((root_cid, file_size, LinkType::File))
}

#[async_trait]
trait BuildLinksExt {
    async fn build_tree_from_links(
        &self,
        links: Vec<hashtree_core::Link>,
        total_size: u64,
    ) -> Result<Cid>;
}

#[async_trait]
impl<S: Store> BuildLinksExt for HashTree<S> {
    async fn build_tree_from_links(
        &self,
        mut links: Vec<hashtree_core::Link>,
        _total_size: u64,
    ) -> Result<Cid> {
        const MAX_LINKS: usize = 256;
        while links.len() > MAX_LINKS {
            let mut next_level = Vec::new();
            for chunk in links.chunks(MAX_LINKS) {
                let size: u64 = chunk.iter().map(|l| l.size).sum();
                let cid = self
                    .put_directory_raw(chunk.to_vec(), LinkType::File)
                    .await?;
                next_level.push(hashtree_core::Link {
                    hash: cid.hash,
                    name: None,
                    size,
                    key: cid.key,
                    link_type: LinkType::File,
                    meta: None,
                });
            }
            links = next_level;
        }
        let cid = self.put_directory_raw(links, LinkType::File).await?;
        Ok(cid)
    }
}

trait PutRawNodeExt {
    fn put_directory_raw(
        &self,
        links: Vec<hashtree_core::Link>,
        node_type: LinkType,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Cid>> + Send + '_>>;
}

impl<S: Store> PutRawNodeExt for HashTree<S> {
    fn put_directory_raw(
        &self,
        links: Vec<hashtree_core::Link>,
        node_type: LinkType,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Cid>> + Send + '_>> {
        Box::pin(async move {
            let node = hashtree_core::TreeNode { node_type, links };
            let encoded = hashtree_core::encode_and_hash(&node)?;
            self.get_store().put(encoded.1, encoded.0).await?;
            Ok(Cid::public(encoded.1))
        })
    }
}

fn index_directory_zero_copy<'a>(
    metadata_store: Arc<StorageRouter>,
    dir: &'a Path,
    source_id: &'a str,
    captured_chunks: &'a mut Vec<(Hash, FsChunkRef)>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(Cid, u64)>> + Send + 'a>> {
    Box::pin(async move {
        let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)?
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| !is_partial_download_name(n))
            })
            .collect();
        entries.sort_by_key(|e| e.file_name());

        let mut dir_entries: Vec<DirEntry> = Vec::new();
        let mut total_size = 0u64;
        for entry in entries {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if meta.is_file() {
                let (cid, size, lt) = index_single_file_zero_copy(
                    Arc::clone(&metadata_store),
                    &path,
                    source_id,
                    captured_chunks,
                )
                .await?;
                total_size = total_size.saturating_add(size);
                dir_entries.push(
                    DirEntry::from_cid(name, &cid)
                        .with_size(size)
                        .with_link_type(lt),
                );
            } else if meta.is_dir() {
                let (cid, size) = index_directory_zero_copy(
                    Arc::clone(&metadata_store),
                    &path,
                    source_id,
                    captured_chunks,
                )
                .await?;
                total_size = total_size.saturating_add(size);
                dir_entries.push(
                    DirEntry::from_cid(name, &cid)
                        .with_size(size)
                        .with_link_type(LinkType::Dir),
                );
            }
        }
        let tree = HashTree::new(HashTreeConfig::new(metadata_store).public());
        let cid = tree.put_directory(dir_entries).await?;
        Ok((cid, total_size))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn zero_copy_indexes_multi_chunk_file_without_copying_payload_into_lmdb() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("htree-data");
        let downloads = tmp.path().join("downloads");
        fs::create_dir_all(&downloads).unwrap();

        // Create a 5 MiB file (> 2 chunks of DEFAULT_CHUNK_SIZE=2 MiB) with distinct chunks.
        let file_path = downloads.join("ubuntu-sample.bin");
        let payload: Vec<u8> = (0..(5 * 1024 * 1024))
            .map(|i| ((i * 31) ^ (i >> 8) ^ (i >> 16)) as u8)
            .collect();
        fs::write(&file_path, &payload).unwrap();

        let store = Arc::new(HashtreeStore::new(&data_dir).unwrap());
        let fs_seeds = Arc::new(FsSeedStore::open(&data_dir).unwrap());
        store.set_fs_seed_store(Some(Arc::clone(&fs_seeds)));

        let bloom = RootBloomTable::default();
        let rec = fs_seeds
            .index_path_zero_copy(&store, &file_path, SeedSourceKind::WatchDir, Some(&bloom))
            .await
            .unwrap();
        assert_eq!(rec.size_bytes, payload.len() as u64);
        assert_eq!(rec.chunk_count, 3);
        assert!(rec.nhash.is_some());
        assert_eq!(bloom.local_root_count(), 1);

        // LMDB must hold ONLY the tiny internal Merkle node, NOT the 5 MiB payload!
        let stats = store.get_storage_stats().unwrap();
        assert!(
            stats.total_bytes < 64 * 1024,
            "zero-copy should not copy 5 MiB payload into LMDB, got {} bytes",
            stats.total_bytes
        );

        // Reading through standard HashTree over `store.store_arc()` reconstructs exact bytes!
        let root_hash = from_hex(rec.root_hash_hex.as_deref().unwrap()).unwrap();
        let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
        let reconstructed = tree
            .read_file(&root_hash)
            .await
            .unwrap()
            .expect("zero-copy tree must be readable");
        assert_eq!(reconstructed, payload);
        assert_eq!(fs_seeds.total_bytes_served(), payload.len() as u64);

        // Tampering with the file on disk must be rejected (never serve corrupt bytes).
        let chunk0_hash = sha256(&payload[..DEFAULT_CHUNK_SIZE]);
        let mut tampered = payload.clone();
        tampered[100] ^= 0xff;
        fs::write(&file_path, &tampered).unwrap();
        let local_after = store.router().local_store().get_sync(&chunk0_hash).unwrap();
        let fs_after = fs_seeds.get_sync(&chunk0_hash);
        assert!(
            store.store_arc().get_sync(&chunk0_hash).unwrap().is_none(),
            "tampered disk file chunk must fail SHA-256 verification and return None (local_some={}, fs_some={})",
            local_after.is_some(),
            fs_after.is_some(),
        );
        let after_tamper = tree.read_file(&root_hash).await;
        assert!(
            after_tamper.is_err(),
            "tampered disk file must fail tree reconstruction with MissingChunk"
        );
    }

    #[test]
    fn revenue_aware_eviction_keeps_watch_dir_and_highest_earners() {
        let tmp = tempfile::tempdir().unwrap();
        let fs_seeds = FsSeedStore::open(tmp.path()).unwrap();
        let bloom = RootBloomTable::default();
        let now = now_secs();

        let mk = |id: &str, kind: SeedSourceKind, size: u64, earned: u64, pinned: bool| {
            let h = sha256(id.as_bytes());
            SeededTorrentRecord {
                id: id.into(),
                name: id.into(),
                nhash: nhash_encode(&h).ok(),
                root_hash_hex: Some(to_hex(&h)),
                infohash_v1: None,
                infohash_v2: None,
                btinfo_hash_hex: None,
                magnet: None,
                path: None,
                source_kind: kind,
                content_kind: SeedContentKind::Torrent,
                size_bytes: size,
                chunk_count: 1,
                pinned,
                status: "seeding".into(),
                error: None,
                added_at: now - 86_400,
                last_served_at: now,
                bytes_served: 0,
                earned_msat: earned,
            }
        };

        fs_seeds
            .upsert_source(
                mk("watch-1", SeedSourceKind::WatchDir, 5_000_000_000, 0, true),
                Some(&bloom),
            )
            .unwrap();
        fs_seeds
            .upsert_source(
                mk(
                    "cold-auto",
                    SeedSourceKind::AutoCurated,
                    2_000_000_000,
                    0,
                    false,
                ),
                Some(&bloom),
            )
            .unwrap();
        fs_seeds
            .upsert_source(
                mk(
                    "hot-auto",
                    SeedSourceKind::AutoCurated,
                    2_000_000_000,
                    50_000,
                    false,
                ),
                Some(&bloom),
            )
            .unwrap();

        // Cap auto-curated to 2.5 GB -> cold-auto evicted, hot-auto & watch-1 kept!
        let evicted = fs_seeds
            .evict_auto_curated_to_budget(2_500_000_000, Some(&bloom))
            .unwrap();
        assert_eq!(evicted, vec!["cold-auto".to_string()]);
        assert!(fs_seeds.get_source("watch-1").is_some());
        assert!(fs_seeds.get_source("hot-auto").is_some());
        assert!(fs_seeds.get_source("cold-auto").is_none());
        assert_eq!(bloom.local_root_count(), 2);
    }
}
