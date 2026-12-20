//! Daemon-managed seedbox & content-blind paid-demand cache controller (`[torrent_seeder]`).
//!
//! Combines:
//! - Zero-copy watch folders (index existing download/media folders without duplicating bytes)
//! - Manual "Seed on my node" pins (`path`, `nhash`, `infohash`, `infohashV2`, `magnet`)
//! - Content-blind **paid-demand cache** (`PaidDemandCache`): automatically retains opaque
//!   32-byte SHA-256 hashes that peers actually pay to retrieve, advertises top earners in
//!   the split-horizon `HTB2` neighbor Bloom filter (under a 35% fill cap), and evicts the
//!   lowest-earning hashes per MB-day when storage reaches `max_disk_gb`. Never polls Nostr
//!   catalogs, never inspects blob payloads, and works identically for torrents and any
//!   Hashtree content.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use hashtree_core::{
    decode_tree_node_by_cid, from_hex, nhash_decode, sha256, to_hex, Cid, Hash, HashTree,
    HashTreeConfig, ObjectKey, BLOB_MAX_BYTES,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::fetch::{FetchConfig, Fetcher};
use crate::fips_transport::DaemonFipsHandle;
use crate::fs_seed::{FsSeedStore, SeedContentKind, SeedSourceKind, SeededTorrentRecord};
use crate::paid_cache::PaidDemandCache;
use crate::paid_retrieval::DaemonPaidRetrieval;
use crate::storage::HashtreeStore;

const SEEDER_SETTINGS_FILE: &str = "torrent-seeder.json";
const MAX_TREE_BLOBS_PER_SEED: usize = 16_384;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TorrentSeederConfig {
    pub enabled: bool,
    pub watch_dirs: Vec<String>,
    pub max_disk_gb: u64,
    /// Retain opaque hashes that peers pay to retrieve and evict lowest earners
    /// per MB-day when cache reaches `max_disk_gb` (content-blind, zero Nostr lookups).
    #[serde(default = "default_true")]
    pub retain_paid_hashes: bool,
    /// Legacy config field retained only for backward-compatible TOML deserialization.
    #[serde(default)]
    pub auto_seed_popular: bool,
    #[serde(default)]
    pub auto_seed_max_torrents: usize,
    #[serde(default)]
    pub auto_seed_max_torrent_gb: u64,
    #[serde(default)]
    pub auto_seed_relays: Vec<String>,
    #[serde(default = "default_true")]
    pub via_nvpn: bool,
    pub scan_interval_secs: u64,
}

impl Default for TorrentSeederConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            watch_dirs: Vec::new(),
            max_disk_gb: 100,
            retain_paid_hashes: true,
            auto_seed_popular: false,
            auto_seed_max_torrents: 50,
            auto_seed_max_torrent_gb: 10,
            auto_seed_relays: Vec::new(),
            via_nvpn: true,
            scan_interval_secs: 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeSeederSettings {
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub retain_paid_hashes: bool,
    pub max_disk_gb: u64,
    pub forwarding_enabled: bool,
    pub paying_only: bool,
    pub watch_dirs: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeSettingsPatch {
    pub enabled: Option<bool>,
    #[serde(alias = "autoSeedPopular")]
    pub retain_paid_hashes: Option<bool>,
    pub max_disk_gb: Option<u64>,
    pub forwarding_enabled: Option<bool>,
    pub paying_only: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddNodeTorrentRequest {
    pub name: Option<String>,
    pub nhash: Option<String>,
    pub infohash: Option<String>,
    pub infohash_v2: Option<String>,
    pub magnet: Option<String>,
    pub path: Option<String>,
    pub content_kind: Option<SeedContentKind>,
    pub size_bytes: Option<u64>,
    pub pin: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeEarningsSnapshot {
    pub earned_sats: u64,
    pub held_msat: i64,
    pub paid_accounts: u64,
    pub paid_blobs_served: u64,
    pub paid_bytes_served: u64,
    pub forwarded_hits: u64,
    pub credit_claims_sat: u64,
    pub credit_debts_sat: u64,
    pub credit_earned_sat: u64,
    pub fs_bytes_served: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeStatusSnapshot {
    pub version: String,
    pub npub: Option<String>,
    pub fips_peers: usize,
    pub bloom_local_roots: usize,
    pub bloom_neighbors: usize,
    pub paid_seeding_active: bool,
    pub disk_used_bytes: u64,
    pub indexed_bytes: u64,
    pub indexed_chunks: usize,
    pub active_torrents: usize,
    pub cached_paid_hashes: usize,
    pub cached_paid_bytes: u64,
    pub settings: NodeSeederSettings,
    pub earnings: NodeEarningsSnapshot,
}

pub struct DaemonTorrentSeeder {
    data_dir: PathBuf,
    store: Arc<HashtreeStore>,
    fs_seeds: Arc<FsSeedStore>,
    paid_cache: Arc<PaidDemandCache>,
    fips: Option<Arc<DaemonFipsHandle>>,
    paid: Option<Arc<DaemonPaidRetrieval>>,
    scan_interval_secs: u64,
    settings: RwLock<NodeSeederSettings>,
    scan_notify: Arc<Notify>,
    bg_task: Mutex<Option<JoinHandle<()>>>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl DaemonTorrentSeeder {
    pub fn open(
        data_dir: &Path,
        cfg: &TorrentSeederConfig,
        store: Arc<HashtreeStore>,
        fips: Option<Arc<DaemonFipsHandle>>,
        paid: Option<Arc<DaemonPaidRetrieval>>,
        forwarding_enabled: bool,
        paying_only: bool,
    ) -> Result<Arc<Self>> {
        let fs_seeds = Arc::new(FsSeedStore::open(data_dir)?);
        for dir in &cfg.watch_dirs {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                let _ = fs_seeds.add_watch_dir(PathBuf::from(trimmed));
            }
        }
        // Wire zero-copy fs-seed overlay directly into the daemon's StorageRouter so
        // free FIPS (39018), Cashu paid (39020), peer-credit (39021), HTTP, and HashTree
        // all serve zero-copy seeded files immediately.
        store.set_fs_seed_store(Some(Arc::clone(&fs_seeds)));

        let settings_path = data_dir.join(SEEDER_SETTINGS_FILE);
        let mut settings = NodeSeederSettings {
            enabled: cfg.enabled,
            retain_paid_hashes: cfg.retain_paid_hashes,
            max_disk_gb: cfg.max_disk_gb.max(1),
            forwarding_enabled,
            paying_only,
            watch_dirs: fs_seeds
                .watch_dirs()
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        };
        if settings_path.exists() {
            if let Ok(raw) = fs::read(&settings_path) {
                if let Ok(saved) = serde_json::from_slice::<NodeSeederSettings>(&raw) {
                    settings.retain_paid_hashes = saved.retain_paid_hashes;
                    settings.max_disk_gb = saved.max_disk_gb.max(1);
                    if saved.enabled {
                        settings.enabled = true;
                    }
                }
            }
        }

        let paid_cache = Arc::new(PaidDemandCache::open(
            data_dir,
            settings.retain_paid_hashes,
        )?);
        if let Some(fips) = &fips {
            fs_seeds.populate_bloom(&fips.root_bloom);
            paid_cache.attach_bloom(Arc::clone(&fips.root_bloom), fips.bloom_notifier());
            paid_cache.restore_bloom(&store);
        }
        store.set_paid_cache(Some(Arc::clone(&paid_cache)));

        let seeder = Arc::new(Self {
            data_dir: data_dir.to_path_buf(),
            store,
            fs_seeds,
            paid_cache,
            fips,
            paid,
            scan_interval_secs: cfg.scan_interval_secs.clamp(5, 3600),
            settings: RwLock::new(settings),
            scan_notify: Arc::new(Notify::new()),
            bg_task: Mutex::new(None),
        });
        Ok(seeder)
    }

    pub fn fs_seeds(&self) -> Arc<FsSeedStore> {
        Arc::clone(&self.fs_seeds)
    }

    pub fn paid_cache(&self) -> Arc<PaidDemandCache> {
        Arc::clone(&self.paid_cache)
    }

    pub fn should_run_background(&self) -> bool {
        let s = self.settings.read().unwrap_or_else(|p| p.into_inner());
        s.enabled || self.paid.is_some() || !self.fs_seeds.watch_dirs().is_empty()
    }

    /// Start background watch-directory scanning & revenue-weighted paid-cache eviction loop.
    pub async fn start_background(self: &Arc<Self>, scan_interval_secs: u64) {
        self.ensure_background_started(scan_interval_secs);
    }

    fn ensure_background_started(self: &Arc<Self>, scan_interval_secs: u64) {
        let mut slot = self.bg_task.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_some() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let seeder = Arc::clone(self);
        let interval = Duration::from_secs(scan_interval_secs.clamp(5, 3600));
        let handle = rt.spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = seeder.scan_notify.notified() => {}
                }
                if let Ok(added) = seeder.scan_now().await {
                    if added > 0 {
                        tracing::info!(
                            "torrent_seeder: indexed {added} new watch-dir entries zero-copy"
                        );
                    }
                }
                let max_bytes = {
                    let s = seeder.settings.read().unwrap_or_else(|p| p.into_inner());
                    s.max_disk_gb.saturating_mul(1_000_000_000)
                };
                seeder.evict_to_budget(max_bytes);
            }
        });
        *slot = Some(handle);
    }

    /// Enforce `max_bytes` across the content-blind paid-demand cache (and any legacy
    /// auto-curated entries), keeping highest-earning hashes per MB-day and flushing metadata.
    pub fn evict_to_budget(&self, max_bytes: u64) -> usize {
        let mut total_evicted = 0usize;
        if let Ok(n) = self.paid_cache.evict_to_budget(max_bytes, &self.store) {
            if n > 0 {
                tracing::info!(
                    "torrent_seeder: revenue-evicted {n} low-earning cached paid hash(es)"
                );
                total_evicted = total_evicted.saturating_add(n);
            }
        }
        let bloom = self.fips.as_ref().map(|f| f.root_bloom.as_ref());
        if let Ok(evicted) = self
            .fs_seeds
            .evict_auto_curated_records_to_budget(max_bytes, bloom)
        {
            if !evicted.is_empty() {
                for rec in &evicted {
                    if let Some(hex) = &rec.root_hash_hex {
                        if let Ok(hash) = from_hex(hex) {
                            let _ = self.store.unpin(&hash);
                        }
                    }
                }
                if let Some(fips) = &self.fips {
                    fips.notify_bloom_changed();
                }
                total_evicted = total_evicted.saturating_add(evicted.len());
            }
        }
        total_evicted
    }

    pub async fn shutdown(&self) {
        if let Some(task) = self
            .bg_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            task.abort();
        }
        let _ = self.paid_cache.flush_if_dirty();
    }

    pub fn list_torrents(&self) -> Vec<SeededTorrentRecord> {
        self.fs_seeds.list_sources()
    }

    pub async fn scan_now(&self) -> Result<usize> {
        let bloom = self.fips.as_ref().map(|f| f.root_bloom.as_ref());
        let added = self.fs_seeds.scan_watch_dirs(&self.store, bloom).await?;
        if added > 0 {
            if let Some(fips) = &self.fips {
                fips.notify_bloom_changed();
            }
        }
        Ok(added)
    }

    pub async fn add_watch_dir(self: &Arc<Self>, path: PathBuf) -> Result<usize> {
        if !path.is_dir() {
            bail!("watch directory does not exist: {}", path.display());
        }
        self.fs_seeds.add_watch_dir(path)?;
        self.refresh_watch_dirs_in_settings();
        self.persist_settings()?;
        let added = self.scan_now().await?;
        self.ensure_background_started(self.scan_interval_secs);
        self.scan_notify.notify_one();
        Ok(added)
    }

    pub fn remove_watch_dir(&self, path: &Path) -> Result<bool> {
        let removed = self.fs_seeds.remove_watch_dir(path)?;
        self.refresh_watch_dirs_in_settings();
        self.persist_settings()?;
        Ok(removed)
    }

    pub async fn add_torrent(
        self: &Arc<Self>,
        req: AddNodeTorrentRequest,
    ) -> Result<SeededTorrentRecord> {
        let bloom = self.fips.as_ref().map(|f| f.root_bloom.as_ref());

        // Case 1: Local file or directory -> zero-copy index right away.
        if let Some(path_str) = req.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let mut rec = self
                .fs_seeds
                .index_path_zero_copy(
                    &self.store,
                    Path::new(path_str),
                    SeedSourceKind::Manual,
                    bloom,
                )
                .await?;
            if let Some(name) = req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                rec.name = name.to_string();
                self.fs_seeds.upsert_source(rec.clone(), bloom)?;
            }
            if let Some(fips) = &self.fips {
                fips.notify_bloom_changed();
            }
            return Ok(rec);
        }

        // Case 2: Explicit manual pin (`nhash`, `infohash`, `infohashV2`, or `magnet`).
        let nhash_clean = req
            .nhash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let infohash_clean = req
            .infohash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
        let infohash_v2_clean = req
            .infohash_v2
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
        let magnet_clean = req
            .magnet
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        if nhash_clean.is_none()
            && infohash_clean.is_none()
            && infohash_v2_clean.is_none()
            && magnet_clean.is_none()
        {
            bail!("provide at least one of path, nhash, infohash, infohashV2, or magnet");
        }

        let (decoded_root, decoded_key): (Option<Hash>, Option<ObjectKey>) =
            match nhash_clean.as_deref().and_then(|n| nhash_decode(n).ok()) {
                Some(d) => (Some(d.hash), d.decrypt_key),
                None => (
                    infohash_v2_clean.as_deref().and_then(|h| from_hex(h).ok()),
                    None,
                ),
            };

        let id_seed = nhash_clean
            .as_deref()
            .or(infohash_v2_clean.as_deref())
            .or(infohash_clean.as_deref())
            .or(magnet_clean.as_deref())
            .unwrap_or("manual");
        let id = format!("node:{}", &to_hex(&sha256(id_seed.as_bytes()))[..16]);

        let has_torrent_fields =
            infohash_clean.is_some() || infohash_v2_clean.is_some() || magnet_clean.is_some();
        let content_kind = req.content_kind.unwrap_or(if has_torrent_fields {
            SeedContentKind::Torrent
        } else {
            SeedContentKind::Hashtree
        });

        let now = now_secs();
        let name = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| infohash_clean.clone())
            .or_else(|| nhash_clean.clone())
            .unwrap_or_else(|| "Seeded content".to_string());

        let already_local = match decoded_root {
            Some(h) => self.store.store_arc().exists(&h).unwrap_or(false),
            None => false,
        };
        let record = SeededTorrentRecord {
            id: id.clone(),
            name,
            nhash: nhash_clean,
            root_hash_hex: decoded_root.map(|h| to_hex(&h)),
            infohash_v1: infohash_clean,
            infohash_v2: infohash_v2_clean,
            btinfo_hash_hex: None,
            magnet: magnet_clean,
            path: None,
            source_kind: SeedSourceKind::Manual,
            content_kind,
            size_bytes: req.size_bytes.unwrap_or(0),
            chunk_count: 0,
            pinned: req.pin.unwrap_or(true),
            status: if already_local {
                "seeding".to_string()
            } else {
                "fetching".to_string()
            },
            error: None,
            added_at: now,
            last_served_at: 0,
            bytes_served: 0,
            earned_msat: 0,
        };
        self.fs_seeds.upsert_source(record.clone(), bloom)?;
        if let Some(fips) = &self.fips {
            fips.notify_bloom_changed();
        }

        if let Some(root_hash) = decoded_root {
            let max_bytes = {
                let s = self.settings.read().unwrap_or_else(|p| p.into_inner());
                s.max_disk_gb.saturating_mul(1_000_000_000)
            };
            let seeder = Arc::clone(self);
            let record_id = id.clone();
            tokio::spawn(async move {
                seeder
                    .fetch_and_pin_root(&record_id, root_hash, decoded_key, max_bytes)
                    .await;
            });
        }
        Ok(record)
    }

    async fn fetch_blob_bytes(&self, hash: &Hash, fetcher: &Fetcher) -> Option<Vec<u8>> {
        if let Ok(Some(local)) = self.store.store_arc().get_sync(hash) {
            if local.len() <= BLOB_MAX_BYTES && sha256(&local) == *hash {
                return Some(local);
            }
        }
        if let Some(fips) = &self.fips {
            if let Ok(Some(bytes)) = fips.blob_resolver.get(hash, None).await {
                if bytes.len() <= BLOB_MAX_BYTES && sha256(&bytes) == *hash {
                    let _ = self.store.store_arc().put_sync(*hash, &bytes);
                    return Some(bytes);
                }
            }
        }
        if let Ok(bytes) = fetcher.fetch_chunk(&to_hex(hash)).await {
            if bytes.len() <= BLOB_MAX_BYTES && sha256(&bytes) == *hash {
                let _ = self.store.store_arc().put_sync(*hash, &bytes);
                return Some(bytes);
            }
        }
        None
    }

    async fn fetch_and_pin_root(
        &self,
        record_id: &str,
        root_hash: Hash,
        root_key: Option<ObjectKey>,
        max_bytes: u64,
    ) -> bool {
        let fetcher = Fetcher::new(FetchConfig::default());
        let mut queue: VecDeque<(Hash, Option<ObjectKey>)> = VecDeque::new();
        let mut visited: HashSet<Hash> = HashSet::new();
        let mut fetched_hashes: Vec<Hash> = Vec::new();
        let mut total_bytes: u64 = 0;
        let mut root_fetched = false;
        let mut oversized = false;
        let mut complete = true;

        queue.push_back((root_hash, root_key));

        while let Some((hash, key)) = queue.pop_front() {
            if !visited.insert(hash) {
                continue;
            }
            if fetched_hashes.len() >= MAX_TREE_BLOBS_PER_SEED {
                oversized = true;
                break;
            }
            let Some(bytes) = self.fetch_blob_bytes(&hash, &fetcher).await else {
                complete = false;
                if hash == root_hash {
                    break;
                }
                continue;
            };
            if hash == root_hash {
                root_fetched = true;
            }
            total_bytes = total_bytes.saturating_add(bytes.len() as u64);
            if max_bytes > 0 && total_bytes > max_bytes {
                oversized = true;
                break;
            }
            fetched_hashes.push(hash);

            let cid = Cid { hash, key };
            if let Ok(Some(node)) = decode_tree_node_by_cid(&cid, bytes) {
                for link in node.links {
                    if !visited.contains(&link.hash) {
                        queue.push_back((link.hash, link.key));
                    }
                }
            }
        }

        if root_fetched && !oversized {
            let _ = self.store.pin(&root_hash);
            self.fs_seeds
                .register_source_hashes(record_id, &fetched_hashes);
            if root_key.is_none() {
                let tree = HashTree::new(HashTreeConfig::new(self.store.store_arc()).public());
                if let Ok(logical_size) = tree.get_size(&root_hash).await {
                    if logical_size > total_bytes {
                        total_bytes = logical_size;
                    }
                }
            }
            if let Some(fips) = &self.fips {
                fips.root_bloom.insert_local(root_hash);
                fips.notify_bloom_changed();
            }
        }

        if let Some(mut rec) = self.fs_seeds.get_source(record_id) {
            rec.status = if oversized {
                "too-large".to_string()
            } else if root_fetched && complete {
                "seeding".to_string()
            } else if root_fetched {
                "partial".to_string()
            } else {
                "queued".to_string()
            };
            if total_bytes > 0 {
                rec.size_bytes = total_bytes;
            }
            if !fetched_hashes.is_empty() {
                rec.chunk_count = fetched_hashes.len();
            }
            let bloom = self.fips.as_ref().map(|f| f.root_bloom.as_ref());
            let _ = self.fs_seeds.upsert_source(rec, bloom);
        }
        root_fetched && !oversized
    }

    pub fn remove_torrent(&self, id: &str) -> Result<bool> {
        let bloom = self.fips.as_ref().map(|f| f.root_bloom.as_ref());
        let removed = self.fs_seeds.remove_source(id, bloom)?;
        if removed {
            if let Some(fips) = &self.fips {
                fips.notify_bloom_changed();
            }
        }
        Ok(removed)
    }

    pub fn update_settings(
        self: &Arc<Self>,
        patch: NodeSettingsPatch,
    ) -> Result<NodeSeederSettings> {
        let updated = {
            let mut s = self.settings.write().unwrap_or_else(|p| p.into_inner());
            if let Some(v) = patch.enabled {
                s.enabled = v;
            }
            if let Some(v) = patch.retain_paid_hashes {
                s.retain_paid_hashes = v;
                self.paid_cache.set_enabled(v);
            }
            if let Some(v) = patch.max_disk_gb {
                s.max_disk_gb = v.clamp(1, 100_000);
            }
            if let Some(v) = patch.forwarding_enabled {
                s.forwarding_enabled = v;
            }
            if let Some(v) = patch.paying_only {
                s.paying_only = v;
            }
            s.watch_dirs = self
                .fs_seeds
                .watch_dirs()
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            s.clone()
        };
        self.persist_settings()?;
        if updated.enabled || updated.retain_paid_hashes {
            self.ensure_background_started(self.scan_interval_secs);
        }
        self.scan_notify.notify_one();
        Ok(updated)
    }

    fn refresh_watch_dirs_in_settings(&self) {
        let dirs: Vec<String> = self
            .fs_seeds
            .watch_dirs()
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if let Ok(mut s) = self.settings.write() {
            s.watch_dirs = dirs;
        }
    }

    fn persist_settings(&self) -> Result<()> {
        let snapshot = self
            .settings
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let path = self.data_dir.join(SEEDER_SETTINGS_FILE);
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&snapshot)?)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub async fn status_snapshot(&self) -> NodeStatusSnapshot {
        let fips_peers = match &self.fips {
            Some(f) => f
                .endpoint
                .peers()
                .await
                .map(|peers| peers.into_iter().filter(|p| p.connected).count())
                .unwrap_or(0),
            None => 0,
        };
        let (bloom_local_roots, bloom_neighbors) = match &self.fips {
            Some(f) => (
                f.root_bloom.local_root_count(),
                f.root_bloom.neighbor_count(),
            ),
            None => (0, 0),
        };
        let npub = self.fips.as_ref().map(|f| f.endpoint_npub.clone());
        let disk_used_bytes = self
            .store
            .get_storage_stats()
            .map(|s| s.total_bytes)
            .unwrap_or(0);
        let indexed_bytes = self.fs_seeds.total_indexed_bytes();
        let indexed_chunks = self.fs_seeds.chunk_count();
        let active_torrents = self.fs_seeds.list_sources().len();
        let fs_bytes_served = self.fs_seeds.total_bytes_served();
        let cache_stats = self.paid_cache.stats();

        let (
            paid_status_accounts,
            paid_held_msat,
            paid_metrics,
            credit_claims,
            credit_debts,
            credit_metrics,
        ) = match &self.paid {
            Some(p) => {
                let st = p.status();
                let accounts = st["provider"]["accounts"].as_u64().unwrap_or(0);
                let held = st["provider"]["held_msat"].as_i64().unwrap_or(0);
                let pm = p.provider_metrics().unwrap_or_default();
                let (claims, debts) = p.credit_balances_sat();
                let cm = p.credit_metrics().unwrap_or_default();
                (accounts, held, pm, claims, debts, cm)
            }
            None => (0, 0, Default::default(), 0, 0, Default::default()),
        };

        let cashu_earned_sats = paid_metrics.charged_msat_total / 1_000;
        let earned_sats = cashu_earned_sats.saturating_add(credit_metrics.earned_sat_total);
        let paid_seeding_active = self.paid.is_some();

        let mut settings = self
            .settings
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        settings.watch_dirs = self
            .fs_seeds
            .watch_dirs()
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        NodeStatusSnapshot {
            version: env!("CARGO_PKG_VERSION").to_string(),
            npub,
            fips_peers,
            bloom_local_roots,
            bloom_neighbors,
            paid_seeding_active,
            disk_used_bytes,
            indexed_bytes,
            indexed_chunks,
            active_torrents,
            cached_paid_hashes: cache_stats.entries,
            cached_paid_bytes: cache_stats.total_bytes,
            settings,
            earnings: NodeEarningsSnapshot {
                earned_sats,
                held_msat: paid_held_msat,
                paid_accounts: paid_status_accounts,
                paid_blobs_served: paid_metrics
                    .served_blobs
                    .saturating_add(credit_metrics.served_blobs),
                paid_bytes_served: paid_metrics
                    .served_bytes
                    .saturating_add(credit_metrics.served_bytes),
                forwarded_hits: paid_metrics
                    .forwarded_hits
                    .saturating_add(credit_metrics.forwarded_hits),
                credit_claims_sat: credit_claims,
                credit_debts_sat: credit_debts,
                credit_earned_sat: credit_metrics.earned_sat_total,
                fs_bytes_served,
            },
        }
    }

    pub async fn umbrel_widget_json(&self) -> serde_json::Value {
        let st = self.status_snapshot().await;
        let total_bytes = st.disk_used_bytes.saturating_add(st.indexed_bytes);
        let seeding_count = st.active_torrents.saturating_add(st.cached_paid_hashes);
        serde_json::json!({
            "type": "four-stats",
            "refresh": "30s",
            "items": [
                {
                    "title": "Status",
                    "text": if st.paid_seeding_active { "Earning" } else { "Online" }
                },
                {
                    "title": "Cached",
                    "text": seeding_count.to_string()
                },
                {
                    "title": "Storage",
                    "text": format_human_bytes(total_bytes)
                },
                {
                    "title": "Earned",
                    "text": format!("{} sats", st.earnings.earned_sats)
                }
            ]
        })
    }
}

fn format_human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.1} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

impl Drop for DaemonTorrentSeeder {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.bg_task.lock() {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
        let _ = self.paid_cache.flush_if_dirty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn demand_driven_paid_cache_retains_hot_paid_hashes_ignores_unpaid_and_evicts_coldest() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(HashtreeStore::new(tmp.path()).unwrap());
        let seeder = DaemonTorrentSeeder::open(
            tmp.path(),
            &TorrentSeederConfig::default(),
            Arc::clone(&store),
            None,
            None,
            true,
            false,
        )
        .unwrap();

        // Store three completely opaque blobs (no Nostr events, no titles, no magnets).
        let unpaid = vec![0x10u8; 16 * 1024];
        let cold_paid = vec![0x20u8; 48 * 1024];
        let hot_paid = vec![0x30u8; 32 * 1024];
        let h_unpaid = sha256(&unpaid);
        let h_cold = sha256(&cold_paid);
        let h_hot = sha256(&hot_paid);
        store.store_arc().put_sync(h_unpaid, &unpaid).unwrap();
        store.store_arc().put_sync(h_cold, &cold_paid).unwrap();
        store.store_arc().put_sync(h_hot, &hot_paid).unwrap();

        // 0 msat request -> never admitted.
        assert!(!store.record_paid_sale(&h_unpaid, unpaid.len() as u64, 0));
        // 1 small payment on a bigger blob.
        assert!(store.record_paid_sale(&h_cold, cold_paid.len() as u64, 15));
        // 12 repeat payments on a hotter blob.
        for _ in 0..12 {
            assert!(store.record_paid_sale(&h_hot, hot_paid.len() as u64, 200));
        }

        let snap = seeder.status_snapshot().await;
        assert_eq!(snap.cached_paid_hashes, 2);
        assert_eq!(snap.cached_paid_bytes, (48 + 32) * 1024);

        // Enforce 40 KiB cache budget -> cold_paid evicted, hot_paid retained!
        assert_eq!(seeder.evict_to_budget(40 * 1024), 1);
        assert!(store.store_arc().exists(&h_hot).unwrap());
        assert!(!store.store_arc().exists(&h_cold).unwrap());

        let snap2 = seeder.status_snapshot().await;
        assert_eq!(snap2.cached_paid_hashes, 1);
        assert_eq!(snap2.cached_paid_bytes, 32 * 1024);
    }
}
