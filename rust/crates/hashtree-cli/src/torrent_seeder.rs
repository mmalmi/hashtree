//! Daemon-managed torrent & Hashtree seedbox controller (`[torrent_seeder]`) with
//! zero-copy watch folders, manual "Seed on my node" requests (torrents, `nhash`,
//! or `npub/tree`), optional NIP-35 + public Hashtree (`kind:30078`) hot-content
//! auto-curation, revenue-aware eviction, and live Neighbor Root Bloom updates.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use hashtree_core::{
    decode_tree_node_by_cid, from_hex, nhash_decode, nhash_encode, sha256, to_hex, Cid, Hash,
    HashTree, HashTreeConfig, ObjectKey, BLOB_MAX_BYTES,
};
use nostr::{Event, Filter, Kind, PublicKey, SingleLetterTag, TagKind, Timestamp};
use nostr::nips::nip19::FromBech32;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::fetch::{FetchConfig, Fetcher};
use crate::fips_transport::DaemonFipsHandle;
use crate::fs_seed::{FsSeedStore, SeedContentKind, SeedSourceKind, SeededTorrentRecord};
use crate::paid_retrieval::DaemonPaidRetrieval;
use crate::storage::HashtreeStore;

const SEEDER_SETTINGS_FILE: &str = "torrent-seeder.json";
const NIP35_TORRENT_KIND: u16 = 2003;
const HASHTREE_ROOT_KIND: u16 = 30078;
const REACTION_KIND: u16 = 7;
const ZAP_RECEIPT_KIND: u16 = 9735;
const MAX_NOSTR_EVENT_BYTES: usize = 65_536;
const MAX_TREE_BLOBS_PER_SEED: usize = 16_384;
const MAX_AUTO_CURATE_PER_CYCLE: usize = 3;
const RELAY_QUERY_TIMEOUT: Duration = Duration::from_secs(8);

fn default_true() -> bool {
    true
}

fn default_auto_seed_interval_secs() -> u64 {
    600
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TorrentSeederConfig {
    pub enabled: bool,
    pub watch_dirs: Vec<String>,
    pub max_disk_gb: u64,
    pub auto_seed_popular: bool,
    /// Also auto-curate popular public Hashtree trees (`kind:30078`, `#l: ["hashtree"]`)
    /// such as Iris Video, Iris Sites, and public Iris Drive trees alongside NIP-35 torrents.
    #[serde(default = "default_true")]
    pub auto_seed_hashtree: bool,
    pub auto_seed_max_torrents: usize,
    pub auto_seed_max_torrent_gb: u64,
    pub auto_seed_relays: Vec<String>,
    #[serde(default = "default_auto_seed_interval_secs")]
    pub auto_seed_interval_secs: u64,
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
            auto_seed_hashtree: true,
            auto_seed_max_torrents: 50,
            auto_seed_max_torrent_gb: 10,
            auto_seed_relays: vec![
                "wss://temp.iris.to".to_string(),
                "wss://vault.iris.to".to_string(),
                "wss://relay.ditto.pub".to_string(),
            ],
            auto_seed_interval_secs: default_auto_seed_interval_secs(),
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
    #[serde(default = "default_true")]
    pub auto_seed_hashtree: bool,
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
    pub auto_seed_hashtree: Option<bool>,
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
    /// Optional Hashtree tree URI (`npub1.../tree-name` or `htree://npub1.../tree-name`).
    pub tree_uri: Option<String>,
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
    pub settings: NodeSeederSettings,
    pub earnings: NodeEarningsSnapshot,
}

pub struct DaemonTorrentSeeder {
    data_dir: PathBuf,
    store: Arc<HashtreeStore>,
    fs_seeds: Arc<FsSeedStore>,
    fips: Option<Arc<DaemonFipsHandle>>,
    paid: Option<Arc<DaemonPaidRetrieval>>,
    auto_seed_relays: Vec<String>,
    auto_seed_interval_secs: u64,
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
        // all serve zero-copy seeded files immediately!
        store.set_fs_seed_store(Some(Arc::clone(&fs_seeds)));

        if let Some(fips) = &fips {
            fs_seeds.populate_bloom(&fips.root_bloom);
        }

        let settings_path = data_dir.join(SEEDER_SETTINGS_FILE);
        let mut settings = NodeSeederSettings {
            enabled: cfg.enabled,
            auto_seed_popular: cfg.auto_seed_popular,
            auto_seed_hashtree: cfg.auto_seed_hashtree,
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
                    settings.auto_seed_hashtree = saved.auto_seed_hashtree;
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
            auto_seed_relays: cfg
                .auto_seed_relays
                .iter()
                .map(|r| r.trim().to_string())
                .filter(|r| !r.is_empty())
                .collect(),
            auto_seed_interval_secs: cfg.auto_seed_interval_secs.clamp(30, 86_400),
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

    pub fn should_run_background(&self) -> bool {
        let s = self.settings.read().unwrap_or_else(|p| p.into_inner());
        s.enabled || s.auto_seed_popular || !self.fs_seeds.watch_dirs().is_empty()
    }

    /// Start background watch-directory scanning, popular torrent/Hashtree
    /// auto-curation, and revenue-aware eviction loop.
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
        let curate_interval = Duration::from_secs(seeder.auto_seed_interval_secs);
        let handle = rt.spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_curate: Option<Instant> = None;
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
                let (auto_popular, max_bytes) = {
                    let s = seeder.settings.read().unwrap_or_else(|p| p.into_inner());
                    (
                        s.auto_seed_popular,
                        s.max_disk_gb.saturating_mul(1_000_000_000),
                    )
                };
                if auto_popular
                    && !seeder.auto_seed_relays.is_empty()
                    && last_curate
                        .is_none_or(|prev| prev.elapsed() >= curate_interval)
                {
                    last_curate = Some(Instant::now());
                    match seeder.curate_popular_once().await {
                        Ok(curated) if curated > 0 => {
                            tracing::info!(
                                "torrent_seeder: auto-curated {curated} popular torrent/hashtree item(s)"
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::debug!("torrent_seeder: auto-curation round skipped: {err}");
                        }
                    }
                } else if !auto_popular {
                    last_curate = None;
                }
                seeder.evict_to_budget(max_bytes);
            }
        });
        *slot = Some(handle);
    }

    pub fn evict_to_budget(&self, max_bytes: u64) -> usize {
        let bloom = self.fips.as_ref().map(|f| f.root_bloom.as_ref());
        let Ok(evicted) = self
            .fs_seeds
            .evict_auto_curated_records_to_budget(max_bytes, bloom)
        else {
            return 0;
        };
        if evicted.is_empty() {
            return 0;
        }
        for rec in &evicted {
            if let Some(hex) = &rec.root_hash_hex {
                if let Ok(hash) = from_hex(hex) {
                    let _ = self.store.unpin(&hash);
                }
            }
        }
        tracing::info!(
            "torrent_seeder: revenue-evicted {} auto-curated item(s)",
            evicted.len()
        );
        if let Some(fips) = &self.fips {
            fips.notify_bloom_changed();
        }
        evicted.len()
    }

    pub async fn shutdown(&self) {
        if let Some(task) = self.bg_task.lock().unwrap_or_else(|p| p.into_inner()).take() {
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

        // Case 2: Remote torrent or general Hashtree tree (`nhash`, `treeUri`, `infohash`, `infohashV2`, or `magnet`).
        let mut nhash_clean = req
            .nhash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let tree_uri_clean = req
            .tree_uri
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

        let mut resolved_root: Option<(Hash, Option<ObjectKey>)> = None;
        let mut resolved_tree_name: Option<String> = None;
        if nhash_clean.is_none() {
            if let Some(uri) = &tree_uri_clean {
                let (hash, key, label) = self.resolve_tree_uri(uri).await?;
                nhash_clean = Some(if let Some(k) = key {
                    hashtree_core::nhash_encode_full(&hashtree_core::NHashData {
                        hash,
                        decrypt_key: Some(k),
                    })
                    .unwrap_or_else(|_| to_hex(&hash))
                } else {
                    nhash_encode(&hash).unwrap_or_else(|_| to_hex(&hash))
                });
                resolved_root = Some((hash, key));
                resolved_tree_name = Some(label);
            }
        }

        if nhash_clean.is_none()
            && infohash_clean.is_none()
            && infohash_v2_clean.is_none()
            && magnet_clean.is_none()
        {
            bail!("provide at least one of path, nhash, treeUri, infohash, infohashV2, or magnet");
        }

        let (decoded_root, decoded_key): (Option<Hash>, Option<ObjectKey>) = match resolved_root {
            Some((h, k)) => (Some(h), k),
            None => match nhash_clean.as_deref().and_then(|n| nhash_decode(n).ok()) {
                Some(d) => (Some(d.hash), d.decrypt_key),
                None => (
                    infohash_v2_clean.as_deref().and_then(|h| from_hex(h).ok()),
                    None,
                ),
            },
        };

        let id_seed = nhash_clean
            .as_deref()
            .or(infohash_v2_clean.as_deref())
            .or(infohash_clean.as_deref())
            .or(magnet_clean.as_deref())
            .unwrap_or("manual");
        let id = format!("node:{}", &to_hex(&sha256(id_seed.as_bytes()))[..16]);

        let has_torrent_fields = infohash_clean.is_some()
            || infohash_v2_clean.is_some()
            || magnet_clean.is_some();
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
            .or(resolved_tree_name)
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

        // Kick off background fetch & pin if we have a root hash.
        if let Some(root_hash) = decoded_root {
            let max_bytes = {
                let s = self.settings.read().unwrap_or_else(|p| p.into_inner());
                s.max_disk_gb.saturating_mul(1_000_000_000)
            };
            let seeder = Arc::clone(self);
            let record_id = id.clone();
            tokio::spawn(async move {
                seeder
                    .fetch_and_pin_root(&record_id, root_hash, decoded_key, max_bytes, false)
                    .await;
            });
        }
        Ok(record)
    }

    async fn resolve_tree_uri(&self, raw: &str) -> Result<(Hash, Option<ObjectKey>, String)> {
        let stripped = raw
            .trim()
            .strip_prefix("htree://")
            .unwrap_or(raw.trim())
            .trim_start_matches('/');
        let (npub_part, tree_name) = stripped
            .split_once('/')
            .filter(|(a, b)| !a.is_empty() && !b.is_empty())
            .ok_or_else(|| anyhow::anyhow!("treeUri must be in 'npub1.../tree-name' format"))?;
        let pubkey = PublicKey::from_bech32(npub_part)
            .or_else(|_| PublicKey::from_hex(npub_part))
            .map_err(|_| anyhow::anyhow!("invalid npub/pubkey in treeUri"))?;
        if self.auto_seed_relays.is_empty() {
            bail!("no Nostr relays configured to resolve treeUri");
        }
        let client = nostr_sdk::Client::default();
        for relay in &self.auto_seed_relays {
            let _ = client.add_relay(relay.as_str()).await;
        }
        client.connect().await;
        let filter = Filter::new()
            .kind(Kind::Custom(HASHTREE_ROOT_KIND))
            .author(pubkey)
            .custom_tag(SingleLetterTag::lowercase(nostr::Alphabet::D), tree_name)
            .limit(5);
        let events = client.fetch_events(filter, RELAY_QUERY_TIMEOUT).await;
        client.disconnect().await;
        let mut best: Option<Event> = None;
        if let Ok(set) = events {
            for ev in set.into_iter() {
                if !is_valid_bounded_event(&ev) || is_private_hashtree_event(&ev) {
                    continue;
                }
                if best
                    .as_ref()
                    .is_none_or(|b| ev.created_at > b.created_at)
                {
                    best = Some(ev);
                }
            }
        }
        let Some(ev) = best else {
            bail!("public hashtree root not found for {stripped}");
        };
        let hash = tag_value(&ev, "hash")
            .and_then(|h| from_hex(h).ok())
            .ok_or_else(|| anyhow::anyhow!("hashtree root event missing valid hash tag"))?;
        let key = tag_value(&ev, "key").and_then(|k| from_hex(k).ok()).map(ObjectKey::from);
        Ok((hash, key, tree_name.to_string()))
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

    /// Walk and pin a full Hashtree Merkle tree (bounded by `max_bytes` and
    /// `MAX_TREE_BLOBS_PER_SEED`), verifying every SHA-256 hash, registering all
    /// fetched hashes for per-source paid earning attribution, and updating the
    /// Neighbor Root Bloom table.
    pub(crate) async fn fetch_and_pin_root(
        &self,
        record_id: &str,
        root_hash: Hash,
        root_key: Option<ObjectKey>,
        max_bytes: u64,
        remove_if_oversized: bool,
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

        if oversized && remove_if_oversized {
            let bloom = self.fips.as_ref().map(|f| f.root_bloom.as_ref());
            let _ = self.fs_seeds.remove_source(record_id, bloom);
            let _ = self.store.unpin(&root_hash);
            if let Some(fips) = &self.fips {
                fips.notify_bloom_changed();
            }
            return false;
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

    /// Query configured Nostr relays for popular NIP-35 torrents (`kind:2003`)
    /// and public Hashtree trees (`kind:30078`, `#l: ["hashtree"]`), strictly
    /// verify signatures, rank by unique engagement, and fetch top missing items.
    pub async fn curate_popular_once(self: &Arc<Self>) -> Result<usize> {
        let (auto_popular, include_hashtree, max_items, max_item_gb) = {
            let s = self.settings.read().unwrap_or_else(|p| p.into_inner());
            (
                s.auto_seed_popular,
                s.auto_seed_hashtree,
                s.auto_seed_max_torrents,
                s.auto_seed_max_torrent_gb,
            )
        };
        if !auto_popular || self.auto_seed_relays.is_empty() {
            return Ok(0);
        }
        let current_auto = self.fs_seeds.auto_curated_count();
        if current_auto >= max_items {
            return Ok(0);
        }

        let client = nostr_sdk::Client::default();
        for relay in &self.auto_seed_relays {
            let _ = client.add_relay(relay.as_str()).await;
        }
        client.connect().await;

        let since = Timestamp::from(now_secs().saturating_sub(14 * 86_400));
        let mut collected: Vec<Event> = Vec::new();

        let torrent_filter = Filter::new()
            .kind(Kind::Custom(NIP35_TORRENT_KIND))
            .since(since)
            .limit(200);
        if let Ok(events) = client.fetch_events(torrent_filter, RELAY_QUERY_TIMEOUT).await {
            collected.extend(events.into_iter());
        }

        if include_hashtree {
            let tree_filter = Filter::new()
                .kind(Kind::Custom(HASHTREE_ROOT_KIND))
                .custom_tag(SingleLetterTag::lowercase(nostr::Alphabet::L), "hashtree")
                .since(since)
                .limit(200);
            if let Ok(events) = client.fetch_events(tree_filter, RELAY_QUERY_TIMEOUT).await {
                collected.extend(events.into_iter());
            }
        }

        let engagement_filter = Filter::new()
            .kinds([Kind::Custom(REACTION_KIND), Kind::Custom(ZAP_RECEIPT_KIND)])
            .since(since)
            .limit(400);
        if let Ok(events) = client
            .fetch_events(engagement_filter, RELAY_QUERY_TIMEOUT)
            .await
        {
            collected.extend(events.into_iter());
        }

        client.disconnect().await;

        let max_item_bytes = max_item_gb.saturating_mul(1_000_000_000);
        let slots = max_items
            .saturating_sub(current_auto)
            .min(MAX_AUTO_CURATE_PER_CYCLE);
        Ok(self
            .curate_from_events(&collected, include_hashtree, max_item_bytes, slots)
            .await)
    }

    /// Pure-input curation entry point (also used directly by tests): ranks
    /// verified candidates from `events` and fetches up to `max_new` missing items.
    pub async fn curate_from_events(
        self: &Arc<Self>,
        events: &[Event],
        include_hashtree: bool,
        max_item_bytes: u64,
        max_new: usize,
    ) -> usize {
        if max_new == 0 {
            return 0;
        }
        let candidates = rank_popular_candidates(events, include_hashtree, max_item_bytes, now_secs());
        let bloom = self.fips.as_ref().map(|f| f.root_bloom.as_ref());
        let mut added = 0usize;

        for cand in candidates {
            if added >= max_new {
                break;
            }
            let root_hex = to_hex(&cand.root_hash);
            if self.fs_seeds.has_root_or_infohash(
                Some(&root_hex),
                cand.infohash_v1.as_deref(),
                cand.infohash_v2.as_deref(),
            ) {
                continue;
            }
            let id = format!("auto:{}", &root_hex[..16]);
            let record = SeededTorrentRecord {
                id: id.clone(),
                name: cand.name.clone(),
                nhash: Some(cand.nhash.clone()),
                root_hash_hex: Some(root_hex),
                infohash_v1: cand.infohash_v1.clone(),
                infohash_v2: cand.infohash_v2.clone(),
                btinfo_hash_hex: None,
                magnet: cand.magnet.clone(),
                path: None,
                source_kind: SeedSourceKind::AutoCurated,
                content_kind: cand.content_kind,
                size_bytes: cand.declared_size_bytes,
                chunk_count: 0,
                pinned: false,
                status: "fetching".to_string(),
                error: None,
                added_at: now_secs(),
                last_served_at: 0,
                bytes_served: 0,
                earned_msat: 0,
            };
            if self.fs_seeds.upsert_source(record, bloom).is_err() {
                continue;
            }
            if self
                .fetch_and_pin_root(&id, cand.root_hash, cand.root_key, max_item_bytes, true)
                .await
            {
                added += 1;
            } else {
                // Avoid filling auto-curated slots with unreachable roots.
                let _ = self.fs_seeds.remove_source(&id, bloom);
            }
        }
        added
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

    pub fn update_settings(self: &Arc<Self>, patch: NodeSettingsPatch) -> Result<NodeSeederSettings> {
        let updated = {
            let mut s = self.settings.write().unwrap_or_else(|p| p.into_inner());
            if let Some(v) = patch.enabled {
                s.enabled = v;
            }
            if let Some(v) = patch.auto_seed_popular {
                s.auto_seed_popular = v;
            }
            if let Some(v) = patch.auto_seed_hashtree {
                s.auto_seed_hashtree = v;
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
        if updated.enabled || updated.auto_seed_popular {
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

#[derive(Debug, Clone)]
pub struct PopularSeedCandidate {
    pub root_hash: Hash,
    pub root_key: Option<ObjectKey>,
    pub nhash: String,
    pub name: String,
    pub content_kind: SeedContentKind,
    pub infohash_v1: Option<String>,
    pub infohash_v2: Option<String>,
    pub magnet: Option<String>,
    pub declared_size_bytes: u64,
    pub score: f64,
    pub created_at: u64,
}

fn is_valid_bounded_event(event: &Event) -> bool {
    let tag_bytes: usize = event
        .tags
        .iter()
        .map(|t| t.as_slice().iter().map(|s| s.len()).sum::<usize>())
        .sum();
    if event.content.len().saturating_add(tag_bytes) > MAX_NOSTR_EVENT_BYTES {
        return false;
    }
    event.verify().is_ok()
}

fn tag_value<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
    event.tags.iter().find_map(|tag| {
        let slice = tag.as_slice();
        (slice.first().map(String::as_str) == Some(name))
            .then(|| slice.get(1).map(|s| s.trim()).filter(|s| !s.is_empty()))
            .flatten()
    })
}

fn has_tag_value(event: &Event, name: &str, expected: &str) -> bool {
    event.tags.iter().any(|tag| {
        let slice = tag.as_slice();
        slice.first().map(String::as_str) == Some(name)
            && slice
                .get(1)
                .is_some_and(|v| v.trim().eq_ignore_ascii_case(expected))
    })
}

fn is_private_hashtree_event(event: &Event) -> bool {
    event.tags.iter().any(|tag| {
        matches!(
            tag.as_slice().first().map(String::as_str),
            Some("encryptedKey" | "selfEncryptedKey")
        )
    })
}

fn is_internal_hashtree_d_tag(d: &str) -> bool {
    let lower = d.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower.starts_with("nostr-event-index")
        || lower.starts_with("social-graph")
        || lower.starts_with("app-data")
        || matches!(
            lower.as_str(),
            "follows" | "mutes" | "blossom" | "profile" | "dm" | "settings"
        )
}

fn parse_nip35_size_bytes(event: &Event) -> u64 {
    if let Some(raw) = tag_value(event, "size") {
        if let Ok(sz) = raw.parse::<u64>() {
            return sz;
        }
    }
    let mut sum = 0u64;
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.first().map(String::as_str) == Some("file") {
            if let Some(sz) = slice.get(2).and_then(|v| v.trim().parse::<u64>().ok()) {
                sum = sum.saturating_add(sz);
            }
        }
    }
    sum
}

/// Verify incoming Nostr events strictly, aggregate distinct engagement
/// (`kind:7` reactions, `kind:9735` zap receipts, distinct publishers), and
/// return ranked popular NIP-35 torrents & public Hashtree trees.
pub fn rank_popular_candidates(
    events: &[Event],
    include_hashtree: bool,
    max_item_bytes: u64,
    now: u64,
) -> Vec<PopularSeedCandidate> {
    let mut reactions_by_e: HashMap<String, HashSet<String>> = HashMap::new();
    let mut reactions_by_a: HashMap<String, HashSet<String>> = HashMap::new();
    let mut zaps_by_e: HashMap<String, HashSet<String>> = HashMap::new();
    let mut zaps_by_a: HashMap<String, HashSet<String>> = HashMap::new();
    let mut content_events: Vec<&Event> = Vec::new();

    for ev in events {
        if !is_valid_bounded_event(ev) {
            continue;
        }
        let kind = ev.kind.as_u16();
        if kind == REACTION_KIND || kind == ZAP_RECEIPT_KIND {
            let actor = ev.pubkey.to_hex();
            let target_e = ev.tags.iter().find_map(|t| {
                (t.kind() == TagKind::e())
                    .then(|| t.content().map(str::trim).filter(|s| !s.is_empty()))
                    .flatten()
            });
            let target_a = ev.tags.iter().find_map(|t| {
                (t.kind() == TagKind::a())
                    .then(|| t.content().map(str::trim).filter(|s| !s.is_empty()))
                    .flatten()
            });
            let (e_map, a_map) = if kind == REACTION_KIND {
                (&mut reactions_by_e, &mut reactions_by_a)
            } else {
                (&mut zaps_by_e, &mut zaps_by_a)
            };
            if let Some(eid) = target_e {
                e_map.entry(eid.to_ascii_lowercase()).or_default().insert(actor.clone());
            }
            if let Some(coord) = target_a {
                a_map.entry(coord.to_string()).or_default().insert(actor);
            }
        } else if kind == NIP35_TORRENT_KIND
            || (include_hashtree && kind == HASHTREE_ROOT_KIND)
        {
            content_events.push(ev);
        }
    }

    struct Acc {
        candidate: PopularSeedCandidate,
        publishers: HashSet<String>,
        reactors: HashSet<String>,
        zappers: HashSet<String>,
    }

    let mut by_root: HashMap<Hash, Acc> = HashMap::new();

    for ev in content_events {
        let kind = ev.kind.as_u16();
        let extracted = if kind == NIP35_TORRENT_KIND {
            let nhash_str = tag_value(ev, "nhash").map(str::to_owned);
            let infohash_v1 = tag_value(ev, "x")
                .map(|s| s.to_ascii_lowercase())
                .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()));
            let infohash_v2 = tag_value(ev, "btmh")
                .and_then(|s| s.strip_prefix("1220").or(Some(s)))
                .or_else(|| {
                    tag_value(ev, "x").filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                })
                .map(|s| s.to_ascii_lowercase())
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));

            let (root_hash, root_key, nhash) = match nhash_str
                .as_deref()
                .and_then(|n| nhash_decode(n).ok())
            {
                Some(d) => (d.hash, d.decrypt_key, nhash_str.unwrap()),
                None => match infohash_v2.as_deref().and_then(|h| from_hex(h).ok()) {
                    Some(h) => (h, None, nhash_encode(&h).unwrap_or_else(|_| to_hex(&h))),
                    None => continue,
                },
            };
            let size = parse_nip35_size_bytes(ev);
            if max_item_bytes > 0 && size > max_item_bytes {
                continue;
            }
            let name = tag_value(ev, "title")
                .or_else(|| tag_value(ev, "d"))
                .unwrap_or(&nhash)
                .chars()
                .take(180)
                .collect::<String>();
            let magnet = tag_value(ev, "magnet").map(str::to_owned);
            Some((
                PopularSeedCandidate {
                    root_hash,
                    root_key,
                    nhash,
                    name,
                    content_kind: SeedContentKind::Torrent,
                    infohash_v1,
                    infohash_v2,
                    magnet,
                    declared_size_bytes: size,
                    score: 0.0,
                    created_at: ev.created_at.as_secs(),
                },
                None::<String>,
            ))
        } else {
            // General public Hashtree tree (`kind:30078` with `#l: ["hashtree"]`).
            if !has_tag_value(ev, "l", "hashtree") || is_private_hashtree_event(ev) {
                continue;
            }
            let Some(d_tag) = tag_value(ev, "d") else {
                continue;
            };
            if is_internal_hashtree_d_tag(d_tag) {
                continue;
            }
            let Some(root_hash) = tag_value(ev, "hash").and_then(|h| from_hex(h).ok()) else {
                continue;
            };
            let root_key = tag_value(ev, "key")
                .and_then(|k| from_hex(k).ok())
                .map(ObjectKey::from);
            let size = tag_value(ev, "size")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            if max_item_bytes > 0 && size > max_item_bytes {
                continue;
            }
            let nhash = match root_key {
                Some(k) => hashtree_core::nhash_encode_full(&hashtree_core::NHashData {
                    hash: root_hash,
                    decrypt_key: Some(k),
                })
                .unwrap_or_else(|_| to_hex(&root_hash)),
                None => nhash_encode(&root_hash).unwrap_or_else(|_| to_hex(&root_hash)),
            };
            let name = tag_value(ev, "title")
                .unwrap_or(d_tag)
                .chars()
                .take(180)
                .collect::<String>();
            let coord = format!("{HASHTREE_ROOT_KIND}:{}:{d_tag}", ev.pubkey.to_hex());
            Some((
                PopularSeedCandidate {
                    root_hash,
                    root_key,
                    nhash,
                    name,
                    content_kind: SeedContentKind::Hashtree,
                    infohash_v1: None,
                    infohash_v2: None,
                    magnet: None,
                    declared_size_bytes: size,
                    score: 0.0,
                    created_at: ev.created_at.as_secs(),
                },
                Some(coord),
            ))
        };

        let Some((cand, coord)) = extracted else {
            continue;
        };
        let event_id_hex = ev.id.to_hex();
        let entry = by_root.entry(cand.root_hash).or_insert_with(|| Acc {
            candidate: cand.clone(),
            publishers: HashSet::new(),
            reactors: HashSet::new(),
            zappers: HashSet::new(),
        });
        entry.publishers.insert(ev.pubkey.to_hex());
        if cand.created_at > entry.candidate.created_at {
            entry.candidate.created_at = cand.created_at;
        }
        if entry.candidate.declared_size_bytes == 0 && cand.declared_size_bytes > 0 {
            entry.candidate.declared_size_bytes = cand.declared_size_bytes;
        }
        if let Some(set) = reactions_by_e.get(&event_id_hex) {
            entry.reactors.extend(set.iter().cloned());
        }
        if let Some(set) = zaps_by_e.get(&event_id_hex) {
            entry.zappers.extend(set.iter().cloned());
        }
        if let Some(c) = coord {
            if let Some(set) = reactions_by_a.get(&c) {
                entry.reactors.extend(set.iter().cloned());
            }
            if let Some(set) = zaps_by_a.get(&c) {
                entry.zappers.extend(set.iter().cloned());
            }
        }
    }

    let mut ranked: Vec<PopularSeedCandidate> = by_root
        .into_values()
        .map(|mut acc| {
            let engagement = acc.reactors.len() as f64 * 2.0
                + acc.zappers.len() as f64 * 5.0
                + acc.publishers.len() as f64 * 3.0
                + 1.0;
            let age_hours = (now.saturating_sub(acc.candidate.created_at) as f64 / 3600.0).max(1.0);
            acc.candidate.score = engagement / age_hours.powf(0.35);
            acc.candidate
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.root_hash.cmp(&b.root_hash))
    });
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Tag};

    fn signed_torrent(keys: &Keys, title: &str, root: Hash, size: u64, created_at: u64) -> Event {
        let nhash = nhash_encode(&root).unwrap();
        EventBuilder::new(Kind::Custom(NIP35_TORRENT_KIND), "description")
            .tags([
                Tag::custom(TagKind::custom("title"), [title]),
                Tag::custom(TagKind::custom("nhash"), [nhash]),
                Tag::custom(TagKind::custom("size"), [size.to_string()]),
            ])
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(keys)
            .unwrap()
    }

    fn signed_hashtree(keys: &Keys, d: &str, root: Hash, extra_tags: Vec<Tag>, created_at: u64) -> Event {
        let mut tags = vec![
            Tag::custom(TagKind::custom("d"), [d]),
            Tag::custom(TagKind::custom("l"), ["hashtree"]),
            Tag::custom(TagKind::custom("hash"), [to_hex(&root)]),
        ];
        tags.extend(extra_tags);
        EventBuilder::new(Kind::Custom(HASHTREE_ROOT_KIND), "")
            .tags(tags)
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(keys)
            .unwrap()
    }

    fn signed_reaction(keys: &Keys, target: &Event, created_at: u64) -> Event {
        EventBuilder::new(Kind::Custom(REACTION_KIND), "+")
            .tags([Tag::event(target.id)])
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(keys)
            .unwrap()
    }

    #[test]
    fn rank_popular_candidates_scores_torrents_and_hashtree_rejects_forged_private_and_oversized() {
        let now = 1_750_000_000u64;
        let k1 = Keys::generate();
        let k2 = Keys::generate();
        let k3 = Keys::generate();
        let k4 = Keys::generate();

        let torrent_root = sha256(b"popular-torrent");
        let video_root = sha256(b"popular-iris-video");
        let private_root = sha256(b"private-drive");
        let index_root = sha256(b"event-index");
        let huge_root = sha256(b"oversized-iso");
        let forged_root = sha256(b"forged-torrent");

        let ev_torrent = signed_torrent(&k1, "Ubuntu ISO", torrent_root, 500_000_000, now - 3600);
        let ev_video = signed_hashtree(
            &k2,
            "videos/solar-eclipse",
            video_root,
            vec![Tag::custom(TagKind::custom("title"), ["Solar Eclipse 4K"])],
            now - 3600,
        );
        let ev_private = signed_hashtree(
            &k1,
            "private/diary",
            private_root,
            vec![Tag::custom(TagKind::custom("encryptedKey"), ["deadbeef"])],
            now - 60,
        );
        let ev_index = signed_hashtree(&k1, "nostr-event-index", index_root, vec![], now - 60);
        let ev_huge = signed_torrent(&k1, "Huge Pack", huge_root, 50_000_000_000, now - 60);

        // Tamper a signed event's content so `verify()` MUST reject it.
        let mut ev_forged = signed_torrent(&k1, "Forged", forged_root, 1000, now - 60);
        ev_forged.content = "tampered".to_string();

        // Give the Iris Video 3 distinct reactions; give the torrent 1 reaction + 1 spam dup.
        let r1 = signed_reaction(&k1, &ev_video, now - 100);
        let r2 = signed_reaction(&k3, &ev_video, now - 90);
        let r3 = signed_reaction(&k4, &ev_video, now - 80);
        let rt1 = signed_reaction(&k2, &ev_torrent, now - 100);
        let rt_dup = signed_reaction(&k2, &ev_torrent, now - 50);

        let all = vec![
            ev_torrent, ev_video, ev_private, ev_index, ev_huge, ev_forged, r1, r2, r3, rt1, rt_dup,
        ];
        let ranked = rank_popular_candidates(&all, true, 10_000_000_000, now);

        assert_eq!(ranked.len(), 2, "must filter private, index, oversized, and forged");
        assert_eq!(ranked[0].root_hash, video_root);
        assert_eq!(ranked[0].content_kind, SeedContentKind::Hashtree);
        assert_eq!(ranked[0].name, "Solar Eclipse 4K");
        assert_eq!(ranked[1].root_hash, torrent_root);
        assert_eq!(ranked[1].content_kind, SeedContentKind::Torrent);

        // When `include_hashtree = false`, only NIP-35 torrents are curated.
        let torrents_only = rank_popular_candidates(&all, false, 10_000_000_000, now);
        assert_eq!(torrents_only.len(), 1);
        assert_eq!(torrents_only[0].root_hash, torrent_root);
    }

    #[tokio::test]
    async fn auto_curate_walks_hashtree_credits_paid_earnings_and_evicts_coldest() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(HashtreeStore::new(tmp.path()).unwrap());

        // Build two multi-blob public Hashtree trees directly in local store (simulating fetched content).
        let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
        let hot_chunk_a = vec![0xAAu8; 4096];
        let hot_chunk_b = vec![0xBBu8; 4096];
        let hot_a_cid = tree.put_file(&hot_chunk_a).await.unwrap().0;
        let hot_b_cid = tree.put_file(&hot_chunk_b).await.unwrap().0;
        let hot_root = tree
            .put_directory(vec![
                hashtree_core::DirEntry::from_cid("video.mp4", &hot_a_cid).with_size(4096),
                hashtree_core::DirEntry::from_cid("thumb.jpg", &hot_b_cid).with_size(4096),
            ])
            .await
            .unwrap()
            .hash;

        let cold_chunk = vec![0xCCu8; 8192];
        let cold_root = tree.put_file(&cold_chunk).await.unwrap().0.hash;

        let mut cfg = TorrentSeederConfig::default();
        cfg.auto_seed_popular = true;
        cfg.auto_seed_hashtree = true;
        cfg.auto_seed_relays.clear();
        let seeder = DaemonTorrentSeeder::open(
            tmp.path(),
            &cfg,
            Arc::clone(&store),
            None,
            None,
            true,
            false,
        )
        .unwrap();

        let keys = Keys::generate();
        let now = now_secs();
        let ev_hot = signed_hashtree(&keys, "videos/hot-clip", hot_root, vec![], now);
        let ev_cold = signed_torrent(&keys, "Cold Release", cold_root, 8192, now);

        let added = seeder
            .curate_from_events(&[ev_hot, ev_cold], true, 10_000_000, 5)
            .await;
        assert_eq!(added, 2);

        // Credit a paid sale against a CHILD blob of `hot_root` via `HashtreeStore::record_hash_earning`!
        assert!(
            store.record_hash_earning(&hot_a_cid.hash, 25_000),
            "child blob hash must resolve back to auto-curated Hashtree source"
        );

        let sources = seeder.list_torrents();
        let hot_rec = sources
            .iter()
            .find(|s| s.root_hash_hex.as_deref() == Some(&to_hex(&hot_root)))
            .unwrap();
        assert_eq!(hot_rec.content_kind, SeedContentKind::Hashtree);
        assert_eq!(hot_rec.status, "seeding");
        assert_eq!(hot_rec.earned_msat, 25_000);
        assert!(hot_rec.chunk_count >= 3, "must walk root + both children");

        // Evict auto-curated items down to 10_000 bytes -> cold item evicted, earning Hashtree kept!
        let evicted = seeder.evict_to_budget(10_000);
        assert_eq!(evicted, 1);
        let remaining = seeder.list_torrents();
        assert_eq!(remaining.len(), 1);
        assert_eq!(
            remaining[0].root_hash_hex.as_deref(),
            Some(to_hex(&hot_root).as_str())
        );
    }
}
