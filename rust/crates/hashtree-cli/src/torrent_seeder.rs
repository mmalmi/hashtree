//! Daemon-managed torrent seedbox controller (`[torrent_seeder]`) with
//! zero-copy watch folders, manual "Seed on my node" requests, optional
//! NIP-35 hot-torrent auto-curation, revenue-aware eviction, and live
//! Neighbor Root Bloom updates.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use hashtree_core::{from_hex, nhash_decode, sha256, to_hex, Hash, HashTree, HashTreeConfig};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::fetch::{FetchConfig, Fetcher};
use crate::fips_transport::DaemonFipsHandle;
use crate::fs_seed::{FsSeedStore, SeedSourceKind, SeededTorrentRecord};
use crate::paid_retrieval::DaemonPaidRetrieval;
use crate::storage::HashtreeStore;

const SEEDER_SETTINGS_FILE: &str = "torrent-seeder.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TorrentSeederConfig {
    pub enabled: bool,
    pub watch_dirs: Vec<String>,
    pub max_disk_gb: u64,
    pub auto_seed_popular: bool,
    pub auto_seed_max_torrents: usize,
    pub auto_seed_max_torrent_gb: u64,
    pub auto_seed_relays: Vec<String>,
    pub via_nvpn: bool,
    pub scan_interval_secs: u64,
}

impl Default for TorrentSeederConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            watch_dirs: Vec::new(),
            max_disk_gb: 100,
            auto_seed_popular: false,
            auto_seed_max_torrents: 50,
            auto_seed_max_torrent_gb: 10,
            auto_seed_relays: vec![
                "wss://temp.iris.to".to_string(),
                "wss://vault.iris.to".to_string(),
                "wss://relay.ditto.pub".to_string(),
            ],
            via_nvpn: true,
            scan_interval_secs: 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeSeederSettings {
    pub enabled: bool,
    pub auto_seed_popular: bool,
    pub max_disk_gb: u64,
    pub auto_seed_max_torrents: usize,
    pub auto_seed_max_torrent_gb: u64,
    pub forwarding_enabled: bool,
    pub paying_only: bool,
    pub watch_dirs: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeSettingsPatch {
    pub enabled: Option<bool>,
    pub auto_seed_popular: Option<bool>,
    pub max_disk_gb: Option<u64>,
    pub auto_seed_max_torrents: Option<usize>,
    pub auto_seed_max_torrent_gb: Option<u64>,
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
    pub settings: NodeSeederSettings,
    pub earnings: NodeEarningsSnapshot,
}

pub struct DaemonTorrentSeeder {
    data_dir: PathBuf,
    store: Arc<HashtreeStore>,
    fs_seeds: Arc<FsSeedStore>,
    fips: Option<Arc<DaemonFipsHandle>>,
    paid: Option<Arc<DaemonPaidRetrieval>>,
    settings: RwLock<NodeSeederSettings>,
    scan_notify: Arc<Notify>,
    bg_task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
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
        // all serve zero-copy seeded files immediately!
        store.set_fs_seed_store(Some(Arc::clone(&fs_seeds)));

        if let Some(fips) = &fips {
            fs_seeds.populate_bloom(&fips.root_bloom);
        }

        let settings_path = data_dir.join(SEEDER_SETTINGS_FILE);
        let mut settings = NodeSeederSettings {
            enabled: cfg.enabled,
            auto_seed_popular: cfg.auto_seed_popular,
            max_disk_gb: cfg.max_disk_gb.max(1),
            auto_seed_max_torrents: cfg.auto_seed_max_torrents.max(1),
            auto_seed_max_torrent_gb: cfg.auto_seed_max_torrent_gb.max(1),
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
                    settings.auto_seed_popular = saved.auto_seed_popular;
                    settings.max_disk_gb = saved.max_disk_gb.max(1);
                    settings.auto_seed_max_torrents = saved.auto_seed_max_torrents.max(1);
                    settings.auto_seed_max_torrent_gb = saved.auto_seed_max_torrent_gb.max(1);
                    if saved.enabled {
                        settings.enabled = true;
                    }
                }
            }
        }

        let seeder = Arc::new(Self {
            data_dir: data_dir.to_path_buf(),
            store,
            fs_seeds,
            fips,
            paid,
            settings: RwLock::new(settings),
            scan_notify: Arc::new(Notify::new()),
            bg_task: tokio::sync::Mutex::new(None),
        });
        Ok(seeder)
    }

    pub fn fs_seeds(&self) -> Arc<FsSeedStore> {
        Arc::clone(&self.fs_seeds)
    }

    /// Start background watch-directory scanning & revenue-aware eviction loop.
    pub async fn start_background(self: &Arc<Self>, scan_interval_secs: u64) {
        let mut slot = self.bg_task.lock().await;
        if slot.is_some() {
            return;
        }
        let seeder = Arc::clone(self);
        let interval = Duration::from_secs(scan_interval_secs.clamp(5, 3600));
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = seeder.scan_notify.notified() => {}
                }
                if let Ok(added) = seeder.scan_now().await {
                    if added > 0 {
                        tracing::info!("torrent_seeder: indexed {added} new watch-dir entries zero-copy");
                    }
                }
                let max_bytes = {
                    let s = seeder.settings.read().unwrap_or_else(|p| p.into_inner());
                    s.max_disk_gb.saturating_mul(1_000_000_000)
                };
                let bloom = seeder.fips.as_ref().map(|f| f.root_bloom.as_ref());
                if let Ok(evicted) = seeder.fs_seeds.evict_auto_curated_to_budget(max_bytes, bloom) {
                    if !evicted.is_empty() {
                        tracing::info!(
                            "torrent_seeder: revenue-evicted {} auto-curated torrents",
                            evicted.len()
                        );
                        if let Some(fips) = &seeder.fips {
                            fips.notify_bloom_changed();
                        }
                    }
                }
            }
        });
        *slot = Some(handle);
    }

    pub async fn shutdown(&self) {
        if let Some(task) = self.bg_task.lock().await.take() {
            task.abort();
        }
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

    pub async fn add_watch_dir(&self, path: PathBuf) -> Result<usize> {
        if !path.is_dir() {
            bail!("watch directory does not exist: {}", path.display());
        }
        self.fs_seeds.add_watch_dir(path)?;
        self.refresh_watch_dirs_in_settings();
        self.persist_settings()?;
        let added = self.scan_now().await?;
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
                .index_path_zero_copy(&self.store, Path::new(path_str), SeedSourceKind::Manual, bloom)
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

        // Case 2: Remote torrent (`nhash`, `infohash`, `infohash_v2`, or `magnet`) -> record & fetch.
        let nhash_clean = req.nhash.as_deref().map(str::trim).filter(|s| !s.is_empty());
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

        let decoded_root: Option<Hash> = nhash_clean
            .and_then(|n| nhash_decode(n).ok().map(|d| d.hash))
            .or_else(|| infohash_v2_clean.as_deref().and_then(|h| from_hex(h).ok()));

        let id_seed = nhash_clean
            .or(infohash_v2_clean.as_deref())
            .or(infohash_clean.as_deref())
            .or(magnet_clean.as_deref())
            .unwrap_or("manual");
        let id = format!("node:{}", &to_hex(&sha256(id_seed.as_bytes()))[..16]);

        let now = now_secs();
        let name = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| infohash_clean.clone())
            .or_else(|| nhash_clean.map(str::to_owned))
            .unwrap_or_else(|| "Seeded torrent".to_string());

        let already_local = match decoded_root {
            Some(h) => self.store.store_arc().exists(&h).unwrap_or(false),
            None => false,
        };
        let record = SeededTorrentRecord {
            id: id.clone(),
            name,
            nhash: nhash_clean.map(str::to_owned),
            root_hash_hex: decoded_root.map(|h| to_hex(&h)),
            infohash_v1: infohash_clean,
            infohash_v2: infohash_v2_clean,
            btinfo_hash_hex: None,
            magnet: magnet_clean,
            path: None,
            source_kind: SeedSourceKind::Manual,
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

        // Kick off background fetch & pin if we have a root hash not yet fully local.
        if let Some(root_hash) = decoded_root {
            let seeder = Arc::clone(self);
            let record_id = id.clone();
            tokio::spawn(async move {
                seeder.fetch_and_pin_root(&record_id, root_hash).await;
            });
        }
        Ok(record)
    }

    async fn fetch_and_pin_root(&self, record_id: &str, root_hash: Hash) {
        let mut fetched_ok = self.store.store_arc().exists(&root_hash).unwrap_or(false);
        if !fetched_ok {
            if let Some(fips) = &self.fips {
                if let Ok(Some(bytes)) = fips.blob_resolver.get(&root_hash, None).await {
                    let _ = self.store.store_arc().put_sync(root_hash, &bytes);
                    fetched_ok = true;
                }
            }
        }
        if !fetched_ok {
            let fetcher = Fetcher::new(FetchConfig::default());
            if let Ok(bytes) = fetcher.fetch_chunk(&to_hex(&root_hash)).await {
                if sha256(&bytes) == root_hash {
                    let _ = self.store.store_arc().put_sync(root_hash, &bytes);
                    fetched_ok = true;
                }
            }
        }
        // Walk tree links to warm child blobs into local store when root is a Hashtree node.
        let mut total_bytes = 0u64;
        if fetched_ok {
            let _ = self.store.pin(&root_hash);
            let tree = HashTree::new(HashTreeConfig::new(self.store.store_arc()).public());
            if let Ok(size) = tree.get_size(&root_hash).await {
                total_bytes = size;
            }
            if let Some(fips) = &self.fips {
                fips.root_bloom.insert_local(root_hash);
                fips.notify_bloom_changed();
            }
        }
        if let Some(mut rec) = self.fs_seeds.get_source(record_id) {
            rec.status = if fetched_ok {
                "seeding".to_string()
            } else {
                "queued".to_string()
            };
            if total_bytes > 0 {
                rec.size_bytes = total_bytes;
            }
            let bloom = self.fips.as_ref().map(|f| f.root_bloom.as_ref());
            let _ = self.fs_seeds.upsert_source(rec, bloom);
        }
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

    pub fn update_settings(&self, patch: NodeSettingsPatch) -> Result<NodeSeederSettings> {
        let updated = {
            let mut s = self.settings.write().unwrap_or_else(|p| p.into_inner());
            if let Some(v) = patch.enabled {
                s.enabled = v;
            }
            if let Some(v) = patch.auto_seed_popular {
                s.auto_seed_popular = v;
            }
            if let Some(v) = patch.max_disk_gb {
                s.max_disk_gb = v.clamp(1, 100_000);
            }
            if let Some(v) = patch.auto_seed_max_torrents {
                s.auto_seed_max_torrents = v.clamp(1, 10_000);
            }
            if let Some(v) = patch.auto_seed_max_torrent_gb {
                s.auto_seed_max_torrent_gb = v.clamp(1, 1_000);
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
            Some(f) => (f.root_bloom.local_root_count(), f.root_bloom.neighbor_count()),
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

        let (paid_status_accounts, paid_held_msat, paid_metrics, credit_claims, credit_debts, credit_metrics) =
            match &self.paid {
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
            settings,
            earnings: NodeEarningsSnapshot {
                earned_sats,
                held_msat: paid_held_msat,
                paid_accounts: paid_status_accounts,
                paid_blobs_served: paid_metrics.served_blobs.saturating_add(credit_metrics.served_blobs),
                paid_bytes_served: paid_metrics.served_bytes.saturating_add(credit_metrics.served_bytes),
                forwarded_hits: paid_metrics.forwarded_hits.saturating_add(credit_metrics.forwarded_hits),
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
        serde_json::json!({
            "type": "four-stats",
            "refresh": "30s",
            "items": [
                {
                    "title": "Status",
                    "text": if st.paid_seeding_active { "Earning" } else { "Online" }
                },
                {
                    "title": "Seeding",
                    "text": st.active_torrents.to_string()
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
