//! Bounded, social-graph-prioritized plaintext/raw-media storage bucket.
//!
//! Admits plaintext/raw-media Blossom uploads from non-overmuted social-graph
//! authors without granting them unbounded durable ownership (`blob_owners`).
//! Metadata and per-author claims are tracked incrementally in a crash-safe
//! SQLite WAL database (`social-plaintext-bucket.sqlite`), while physical blob
//! bytes stay in the shared content-addressed [`HashtreeStore`].
//!
//! Capacity & eviction guarantees:
//! - Total bucket usage is capped at `max_size_bytes` (e.g., 1 TB) and evicted
//!   down to a 90% low-watermark by social-graph priority, author-share
//!   fairness, read popularity, size, and recency.
//! - Each individual author is bounded by `per_author_hard_cap_bytes` (evicting
//!   that author's own coldest blobs first) and penalized quadratically above
//!   `per_author_soft_cap_bytes`, preventing one account from flushing other
//!   users' media.
//! - When `purge_removed_authors` is enabled, authors who become overmuted or
//!   drop out of the social graph have their claims purged; physical bytes are
//!   deleted ONLY when no other social-plaintext owner, explicit durable owner
//!   (`blob_owners`), hosted storage grant, local pin, tree ref, or fs-seed
//!   retains them.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::http::StatusCode;
use hashtree_buckets::BucketManager;
use hashtree_core::{to_hex, Hash};
use nostr::nips::nip19::FromBech32;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::blob_cache::BlobCache;
use crate::config::SocialPlaintextBucketConfig;
use crate::server::blossom::BlobDescriptor;
use crate::socialgraph::SocialGraphAccessControl;
use crate::storage::HashtreeStore;

const DB_FILENAME: &str = "social-plaintext-bucket.sqlite";
const ALLOWLIST_CACHE_FILENAME: &str = "social-plaintext-allowlist.txt";
const MAX_PENDING_TOUCHES: usize = 65_536;
const ALLOWLIST_HTTP_TIMEOUT_SECS: u64 = 30;
const ALLOWLIST_RETRY_BACKOFF_SECS: u64 = 10;

#[derive(Debug, Clone)]
pub struct SocialPlaintextBucketOptions {
    pub max_size_bytes: u64,
    pub per_author_soft_cap_bytes: u64,
    pub per_author_hard_cap_bytes: u64,
    pub allowlist_url: Option<String>,
    pub allowlist_refresh_secs: u64,
    pub eviction_interval_secs: u64,
    pub purge_removed_authors: bool,
}

impl From<&SocialPlaintextBucketConfig> for SocialPlaintextBucketOptions {
    fn from(cfg: &SocialPlaintextBucketConfig) -> Self {
        Self {
            max_size_bytes: cfg.max_size_gb.saturating_mul(1024 * 1024 * 1024),
            per_author_soft_cap_bytes: cfg.per_author_soft_cap_mb.saturating_mul(1024 * 1024),
            per_author_hard_cap_bytes: cfg.per_author_hard_cap_mb.saturating_mul(1024 * 1024),
            allowlist_url: cfg
                .allowlist_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            allowlist_refresh_secs: cfg.allowlist_refresh_secs.max(10),
            eviction_interval_secs: cfg.eviction_interval_secs.max(5),
            purge_removed_authors: cfg.purge_removed_authors,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlaintextUploadRecord {
    pub hash: Hash,
    pub size_bytes: u64,
    pub mime_type: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SocialPlaintextSweepReport {
    pub flushed_touches: usize,
    pub purged_authors: usize,
    pub purged_blobs: usize,
    pub purged_bytes: u64,
    pub author_cap_evicted_blobs: usize,
    pub author_cap_evicted_bytes: u64,
    pub budget_evicted_blobs: usize,
    pub budget_evicted_bytes: u64,
    pub physical_deleted_blobs: usize,
}

#[derive(Debug, Default)]
struct OrderedAllowlistSnapshot {
    ranks: HashMap<[u8; 32], u32>,
    refreshed_at: u64,
    loaded: bool,
    consecutive_failures: u64,
    last_error: Option<String>,
}

struct BlobRow {
    hash: Hash,
    size_bytes: u64,
    last_accessed_at: u64,
    access_count: u64,
}

type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

fn system_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Trust weight in `(0.0, 1.0]` for an author at 0-based `rank` in an ordered
/// social-graph allowlist (root = 0, direct follows next, then hops 2+,
/// already excluding overmuted authors and bad bridges).
pub fn trust_weight_for_allowlist_rank(rank: u32) -> f64 {
    let denom = 1.0 + (1.0 + (rank as f64 / 50.0)).ln().powi(2);
    1.0 / denom
}

/// Trust weight in `(0.0, 1.0]` for an author at local follow distance `d`.
pub fn trust_weight_for_follow_distance(distance: u32) -> f64 {
    1.0 / (1.0 + distance as f64).powi(2)
}

/// Retention priority score (higher = keep, lower = evict first).
///
/// Combines best claiming author's social-graph trust (penalized quadratically
/// above `per_author_soft_cap_bytes`), read popularity, sublinear blob size,
/// and recency since last access.
pub fn retention_score(
    best_owner_priority: f64,
    size_bytes: u64,
    last_accessed_at: u64,
    access_count: u64,
    now_secs: u64,
) -> f64 {
    if best_owner_priority <= 0.0 {
        return 0.0;
    }
    let age_days = (now_secs.saturating_sub(last_accessed_at) as f64 / 86_400.0).max(0.25);
    let size_mb = (size_bytes.max(16_384) as f64) / 1_048_576.0;
    let size_factor = size_mb.sqrt();
    let popularity = 1.0 + (access_count as f64).ln_1p();
    (best_owner_priority * popularity) / (size_factor * age_days)
}

/// Parse newline-delimited hex pubkeys or `npub1...` strings in priority order.
/// Preserves the first (highest-priority) rank for duplicate entries and skips
/// blank lines and `#` comments.
pub fn parse_ordered_allowlist(text: &str) -> Vec<[u8; 32]> {
    let mut seen = HashSet::new();
    let mut ordered = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let token = trimmed.split_whitespace().next().unwrap_or("");
        let parsed = if token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit()) {
            hex::decode(token)
                .ok()
                .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
        } else if token.starts_with("npub1") {
            nostr::PublicKey::from_bech32(token)
                .ok()
                .map(|pk| pk.to_bytes())
        } else {
            None
        };
        if let Some(pk) = parsed {
            if seen.insert(pk) {
                ordered.push(pk);
            }
        }
    }
    ordered
}

pub struct SocialPlaintextBucket {
    options: SocialPlaintextBucketOptions,
    allowlist_cache_path: PathBuf,
    http_client: reqwest::Client,
    social_graph: Option<Arc<SocialGraphAccessControl>>,
    allowlist: RwLock<OrderedAllowlistSnapshot>,
    db: Mutex<Connection>,
    sweep_lock: Mutex<()>,
    known_hashes: RwLock<HashSet<Hash>>,
    pending_touches: Mutex<HashMap<Hash, (u64, u64)>>,
    total_bytes: AtomicU64,
    blob_count: AtomicU64,
    evicted_blobs_total: AtomicU64,
    evicted_bytes_total: AtomicU64,
    purged_authors_total: AtomicU64,
    evict_notify: Arc<Notify>,
    clock: ClockFn,
}

impl SocialPlaintextBucket {
    pub fn open_from_config(
        data_dir: &Path,
        config: &SocialPlaintextBucketConfig,
        social_graph: Option<Arc<SocialGraphAccessControl>>,
    ) -> Result<Self> {
        Self::open(
            data_dir,
            SocialPlaintextBucketOptions::from(config),
            social_graph,
        )
    }

    pub fn open(
        data_dir: &Path,
        options: SocialPlaintextBucketOptions,
        social_graph: Option<Arc<SocialGraphAccessControl>>,
    ) -> Result<Self> {
        Self::open_with_clock(data_dir, options, social_graph, Arc::new(system_now_secs))
    }

    pub fn open_with_clock(
        data_dir: &Path,
        options: SocialPlaintextBucketOptions,
        social_graph: Option<Arc<SocialGraphAccessControl>>,
        clock: ClockFn,
    ) -> Result<Self> {
        fs::create_dir_all(data_dir).context("create data dir for social plaintext bucket")?;
        let db_path = data_dir.join(DB_FILENAME);
        let conn = Connection::open(&db_path)
            .with_context(|| format!("open social plaintext bucket db at {}", db_path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("enable SQLite WAL mode")?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .context("configure SQLite synchronous mode")?;
        conn.busy_timeout(Duration::from_secs(5))
            .context("configure SQLite busy timeout")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS blobs (
                 hash BLOB PRIMARY KEY,
                 size_bytes INTEGER NOT NULL,
                 mime_type TEXT NOT NULL,
                 first_uploaded_at INTEGER NOT NULL,
                 last_accessed_at INTEGER NOT NULL,
                 access_count INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS claims (
                 owner_pubkey BLOB NOT NULL,
                 hash BLOB NOT NULL,
                 uploaded_at INTEGER NOT NULL,
                 PRIMARY KEY (owner_pubkey, hash)
             );
             CREATE INDEX IF NOT EXISTS idx_claims_hash ON claims(hash);
             CREATE INDEX IF NOT EXISTS idx_claims_owner_uploaded ON claims(owner_pubkey, uploaded_at);",
        )
        .context("initialize social plaintext bucket schema")?;

        let mut known_hashes = HashSet::new();
        let mut total_bytes = 0u64;
        {
            let mut stmt = conn.prepare("SELECT hash, size_bytes FROM blobs")?;
            let rows = stmt.query_map([], |row| {
                let hash_vec: Vec<u8> = row.get(0)?;
                let size: i64 = row.get(1)?;
                Ok((hash_vec, size))
            })?;
            for row in rows {
                let (hash_vec, size) = row?;
                if let Ok(hash) = <[u8; 32]>::try_from(hash_vec.as_slice()) {
                    known_hashes.insert(hash);
                    total_bytes = total_bytes.saturating_add(size.max(0) as u64);
                }
            }
        }
        let blob_count = known_hashes.len() as u64;

        let allowlist_cache_path = data_dir.join(ALLOWLIST_CACHE_FILENAME);
        let mut initial_allowlist = OrderedAllowlistSnapshot::default();
        if options.allowlist_url.is_some() && allowlist_cache_path.exists() {
            if let Ok(raw) = fs::read_to_string(&allowlist_cache_path) {
                let parsed = parse_ordered_allowlist(&raw);
                if !parsed.is_empty() {
                    let mut ranks = HashMap::with_capacity(parsed.len());
                    for (idx, pk) in parsed.into_iter().enumerate() {
                        ranks.insert(pk, idx as u32);
                    }
                    initial_allowlist.ranks = ranks;
                    initial_allowlist.loaded = true;
                    initial_allowlist.refreshed_at = fs::metadata(&allowlist_cache_path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or_else(|| (clock)());
                }
            }
        }

        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(ALLOWLIST_HTTP_TIMEOUT_SECS))
            .build()
            .context("build HTTP client for social plaintext allowlist")?;

        Ok(Self {
            options,
            allowlist_cache_path,
            http_client,
            social_graph,
            allowlist: RwLock::new(initial_allowlist),
            db: Mutex::new(conn),
            sweep_lock: Mutex::new(()),
            known_hashes: RwLock::new(known_hashes),
            pending_touches: Mutex::new(HashMap::new()),
            total_bytes: AtomicU64::new(total_bytes),
            blob_count: AtomicU64::new(blob_count),
            evicted_blobs_total: AtomicU64::new(0),
            evicted_bytes_total: AtomicU64::new(0),
            purged_authors_total: AtomicU64::new(0),
            evict_notify: Arc::new(Notify::new()),
            clock,
        })
    }

    fn now_secs(&self) -> u64 {
        (self.clock)()
    }

    pub fn options(&self) -> &SocialPlaintextBucketOptions {
        &self.options
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes.load(Ordering::Relaxed)
    }

    pub fn blob_count(&self) -> u64 {
        self.blob_count.load(Ordering::Relaxed)
    }

    pub fn has_any_claim(&self, hash: &Hash) -> bool {
        if self.blob_count.load(Ordering::Relaxed) == 0 {
            return false;
        }
        self.known_hashes
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .contains(hash)
    }

    pub fn has_owner_claim(&self, owner: &[u8; 32], hash: &Hash) -> Result<bool> {
        if !self.has_any_claim(hash) {
            return Ok(false);
        }
        let conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM claims WHERE owner_pubkey = ?1 AND hash = ?2",
                params![owner.as_slice(), hash.as_slice()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    /// Replace the in-memory external ordered allowlist (e.g., from a fetched
    /// snapshot or in tests) and wake the maintenance sweeper if any author was
    /// removed.
    pub fn set_ordered_allowlist(&self, pubkeys: Vec<[u8; 32]>) {
        let now = self.now_secs();
        let mut ranks = HashMap::with_capacity(pubkeys.len());
        for (idx, pk) in pubkeys.into_iter().enumerate() {
            ranks.entry(pk).or_insert(idx as u32);
        }
        let removed_any = {
            let mut guard = self.allowlist.write().unwrap_or_else(|p| p.into_inner());
            let removed = guard.loaded && guard.ranks.keys().any(|pk| !ranks.contains_key(pk));
            guard.ranks = ranks;
            guard.refreshed_at = now;
            guard.loaded = true;
            guard.consecutive_failures = 0;
            guard.last_error = None;
            removed
        };
        if removed_any && self.options.purge_removed_authors {
            self.evict_notify.notify_one();
        }
    }

    /// Fetch and reload the configured external ordered allowlist.
    pub async fn refresh_allowlist(&self) -> Result<usize> {
        let Some(source) = self.options.allowlist_url.as_deref() else {
            return Ok(0);
        };
        let raw_result: Result<String> =
            if source.starts_with("http://") || source.starts_with("https://") {
                match self.http_client.get(source).send().await {
                    Ok(resp) => {
                        if !resp.status().is_success() {
                            Err(anyhow::anyhow!(
                                "allowlist endpoint {} returned HTTP {}",
                                source,
                                resp.status()
                            ))
                        } else {
                            resp.text()
                                .await
                                .with_context(|| format!("read allowlist body from {source}"))
                        }
                    }
                    Err(err) => Err(err).with_context(|| format!("fetch allowlist from {source}")),
                }
            } else {
                let path = source.strip_prefix("file://").unwrap_or(source);
                tokio::fs::read_to_string(path)
                    .await
                    .with_context(|| format!("read allowlist file {path}"))
            };

        let raw = match raw_result {
            Ok(raw) => raw,
            Err(err) => {
                let mut guard = self.allowlist.write().unwrap_or_else(|p| p.into_inner());
                guard.consecutive_failures = guard.consecutive_failures.saturating_add(1);
                guard.last_error = Some(err.to_string());
                return Err(err);
            }
        };

        let parsed = parse_ordered_allowlist(&raw);
        if parsed.is_empty() {
            let err = anyhow::anyhow!(
                "allowlist from {source} contained 0 valid pubkeys; retaining previous snapshot"
            );
            let mut guard = self.allowlist.write().unwrap_or_else(|p| p.into_inner());
            guard.consecutive_failures = guard.consecutive_failures.saturating_add(1);
            guard.last_error = Some(err.to_string());
            return Err(err);
        }

        let count = parsed.len();
        let tmp_path = self.allowlist_cache_path.with_extension("txt.tmp");
        if let Err(err) = tokio::fs::write(&tmp_path, raw.as_bytes())
            .await
            .and_then(|_| Ok(fs::rename(&tmp_path, &self.allowlist_cache_path)?))
        {
            tracing::warn!(
                "Failed to persist social plaintext allowlist cache at {}: {}",
                self.allowlist_cache_path.display(),
                err
            );
        }
        self.set_ordered_allowlist(parsed);
        Ok(count)
    }

    /// Returns the author's social-graph trust weight in `(0.0, 1.0]` if
    /// admitted (non-overmuted and within the social graph), or `None`.
    pub fn author_trust_weight(&self, pk: &[u8; 32]) -> Option<f64> {
        if self.options.allowlist_url.is_some() {
            let guard = self.allowlist.read().unwrap_or_else(|p| p.into_inner());
            return guard
                .ranks
                .get(pk)
                .map(|&rank| trust_weight_for_allowlist_rank(rank));
        }

        self.social_graph
            .as_deref()
            .and_then(|sg| sg.admitted_follow_distance_bytes(pk))
            .map(trust_weight_for_follow_distance)
    }

    pub fn can_admit_author(&self, pk: &[u8; 32]) -> bool {
        self.author_trust_weight(pk).is_some()
    }

    fn authority_ready_for_purge(&self) -> bool {
        if self.options.allowlist_url.is_some() {
            let guard = self.allowlist.read().unwrap_or_else(|p| p.into_inner());
            guard.loaded && !guard.ranks.is_empty()
        } else {
            self.social_graph.is_some()
        }
    }

    pub fn check_incoming_size(
        &self,
        size_bytes: u64,
    ) -> std::result::Result<(), (StatusCode, String)> {
        if self.options.max_size_bytes == 0 {
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                "Social plaintext bucket capacity is 0".to_string(),
            ));
        }
        if size_bytes > self.options.max_size_bytes {
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                format!(
                    "Upload ({} bytes) exceeds social plaintext bucket limit ({} bytes)",
                    size_bytes, self.options.max_size_bytes
                ),
            ));
        }
        if self.options.per_author_hard_cap_bytes > 0
            && size_bytes > self.options.per_author_hard_cap_bytes
        {
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                format!(
                    "Upload ({} bytes) exceeds per-author plaintext storage cap ({} bytes)",
                    size_bytes, self.options.per_author_hard_cap_bytes
                ),
            ));
        }
        Ok(())
    }

    /// Zero-I/O read-path access touch for recency & popularity scoring.
    pub fn touch_access(&self, hash: &Hash) {
        if !self.has_any_claim(hash) {
            return;
        }
        let now = self.now_secs();
        let mut pending = self
            .pending_touches
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if pending.len() >= MAX_PENDING_TOUCHES && !pending.contains_key(hash) {
            return;
        }
        pending
            .entry(*hash)
            .and_modify(|(ts, count)| {
                *ts = (*ts).max(now);
                *count = count.saturating_add(1);
            })
            .or_insert((now, 1));
    }

    /// Record one or more plaintext uploads for `owner`, enforce `owner`'s
    /// per-author hard cap immediately (rotating out `owner`'s own coldest
    /// blobs), and wake/run bucket eviction when over `max_size_bytes`.
    pub(crate) fn record_uploads(
        &self,
        owner: [u8; 32],
        items: &[PlaintextUploadRecord],
        store: &HashtreeStore,
        buckets: Option<&BucketManager>,
        blob_cache: Option<&BlobCache>,
    ) -> Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let now = self.now_secs();
        let protected: HashSet<Hash> = items.iter().map(|i| i.hash).collect();

        let (newly_inserted, author_evicted) = {
            let mut conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
            let tx = conn.transaction()?;
            let mut inserted = Vec::new();

            for item in items {
                let existed: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM blobs WHERE hash = ?1",
                        params![item.hash.as_slice()],
                        |r| r.get(0),
                    )
                    .optional()?;
                if existed.is_none() {
                    tx.execute(
                        "INSERT INTO blobs (hash, size_bytes, mime_type, first_uploaded_at, last_accessed_at, access_count)
                         VALUES (?1, ?2, ?3, ?4, ?4, 0)",
                        params![
                            item.hash.as_slice(),
                            item.size_bytes as i64,
                            item.mime_type.as_str(),
                            now as i64
                        ],
                    )?;
                    inserted.push((item.hash, item.size_bytes));
                } else {
                    tx.execute(
                        "UPDATE blobs SET last_accessed_at = MAX(last_accessed_at, ?1) WHERE hash = ?2",
                        params![now as i64, item.hash.as_slice()],
                    )?;
                }
                tx.execute(
                    "INSERT OR IGNORE INTO claims (owner_pubkey, hash, uploaded_at)
                     VALUES (?1, ?2, ?3)",
                    params![owner.as_slice(), item.hash.as_slice(), now as i64],
                )?;
            }

            let author_evicted = if self.options.per_author_hard_cap_bytes > 0 {
                enforce_author_hard_cap_tx(
                    &tx,
                    &owner,
                    self.options.per_author_hard_cap_bytes,
                    &protected,
                )?
            } else {
                Vec::new()
            };

            tx.commit()?;
            (inserted, author_evicted)
        };

        let inserted_count = newly_inserted.len();
        if !newly_inserted.is_empty() || !author_evicted.is_empty() {
            let mut hashes = self.known_hashes.write().unwrap_or_else(|p| p.into_inner());
            for (h, sz) in &newly_inserted {
                if hashes.insert(*h) {
                    self.total_bytes.fetch_add(*sz, Ordering::Relaxed);
                    self.blob_count.fetch_add(1, Ordering::Relaxed);
                }
            }
            for (h, sz) in &author_evicted {
                if hashes.remove(h) {
                    self.total_bytes.fetch_sub(
                        (*sz).min(self.total_bytes.load(Ordering::Relaxed)),
                        Ordering::Relaxed,
                    );
                    self.blob_count.fetch_sub(
                        1u64.min(self.blob_count.load(Ordering::Relaxed)),
                        Ordering::Relaxed,
                    );
                }
            }
        }

        if !author_evicted.is_empty() {
            let evicted_bytes: u64 = author_evicted.iter().map(|(_, s)| *s).sum();
            self.evicted_blobs_total
                .fetch_add(author_evicted.len() as u64, Ordering::Relaxed);
            self.evicted_bytes_total
                .fetch_add(evicted_bytes, Ordering::Relaxed);
            for (hash, _) in &author_evicted {
                self.delete_physical_if_unclaimed(hash, store, buckets, blob_cache);
            }
        }

        let current_bytes = self.total_bytes();
        if current_bytes > self.options.max_size_bytes {
            self.evict_notify.notify_one();
            // Hard inline ceiling (+5%, capped at +1 GiB) prevents upload floods
            // from outrunning the background sweeper.
            let headroom = (self.options.max_size_bytes / 20).clamp(1, 1024 * 1024 * 1024);
            let inline_ceiling = self.options.max_size_bytes.saturating_add(headroom);
            if current_bytes > inline_ceiling {
                let _ = self.run_maintenance_sweep(store, buckets, blob_cache);
            }
        }

        Ok(inserted_count)
    }

    /// Release `owner`'s claim on `hash`. Returns `true` if `hash` no longer
    /// has any claims in this bucket.
    pub fn release_owner_claim(&self, owner: &[u8; 32], hash: &Hash) -> Result<bool> {
        let removed_blob_size: Option<u64> = {
            let mut conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM claims WHERE owner_pubkey = ?1 AND hash = ?2",
                params![owner.as_slice(), hash.as_slice()],
            )?;
            let remaining: i64 = tx.query_row(
                "SELECT COUNT(*) FROM claims WHERE hash = ?1",
                params![hash.as_slice()],
                |row| row.get(0),
            )?;
            let removed = if remaining == 0 {
                let sz: Option<i64> = tx
                    .query_row(
                        "SELECT size_bytes FROM blobs WHERE hash = ?1",
                        params![hash.as_slice()],
                        |row| row.get(0),
                    )
                    .optional()?;
                tx.execute(
                    "DELETE FROM blobs WHERE hash = ?1",
                    params![hash.as_slice()],
                )?;
                sz.map(|s| s.max(0) as u64)
            } else {
                None
            };
            tx.commit()?;
            removed
        };

        if let Some(sz) = removed_blob_size {
            let mut hashes = self.known_hashes.write().unwrap_or_else(|p| p.into_inner());
            if hashes.remove(hash) {
                self.total_bytes.fetch_sub(
                    sz.min(self.total_bytes.load(Ordering::Relaxed)),
                    Ordering::Relaxed,
                );
                self.blob_count.fetch_sub(
                    1u64.min(self.blob_count.load(Ordering::Relaxed)),
                    Ordering::Relaxed,
                );
            }
            return Ok(true);
        }
        Ok(!self.has_any_claim(hash))
    }

    pub fn list_blobs_by_owner(&self, owner: &[u8; 32]) -> Result<Vec<BlobDescriptor>> {
        let conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = conn.prepare(
            "SELECT b.hash, b.size_bytes, b.mime_type, c.uploaded_at
             FROM claims c
             JOIN blobs b ON b.hash = c.hash
             WHERE c.owner_pubkey = ?1
             ORDER BY c.uploaded_at DESC",
        )?;
        let rows = stmt.query_map(params![owner.as_slice()], |row| {
            let hash_vec: Vec<u8> = row.get(0)?;
            let size: i64 = row.get(1)?;
            let mime_type: String = row.get(2)?;
            let uploaded: i64 = row.get(3)?;
            Ok((hash_vec, size, mime_type, uploaded))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (hash_vec, size, mime_type, uploaded) = row?;
            if let Ok(hash) = <[u8; 32]>::try_from(hash_vec.as_slice()) {
                let sha256 = to_hex(&hash);
                out.push(BlobDescriptor {
                    url: format!("/{sha256}"),
                    sha256,
                    size: size.max(0) as u64,
                    mime_type,
                    uploaded: uploaded.max(0) as u64,
                });
            }
        }
        Ok(out)
    }

    fn delete_physical_if_unclaimed(
        &self,
        hash: &Hash,
        store: &HashtreeStore,
        buckets: Option<&BucketManager>,
        blob_cache: Option<&BlobCache>,
    ) -> bool {
        // Re-check claims right before physical deletion in case a concurrent
        // upload re-claimed this hash after the DB transaction committed.
        if self.has_any_claim(hash) {
            return false;
        }
        if buckets.is_some_and(|b| b.has_any_claim(hash)) {
            return false;
        }
        match store.delete_unowned_cached_blob(hash) {
            Ok(true) => {
                if let Some(cache) = blob_cache {
                    cache.remove(&to_hex(hash));
                }
                true
            }
            Ok(false) => false,
            Err(err) => {
                tracing::debug!(
                    "Skipped physical delete for evicted social plaintext blob {}: {}",
                    &to_hex(hash)[..8],
                    err
                );
                false
            }
        }
    }

    /// Run one complete maintenance pass:
    /// 1. Flush pending read-access touches to SQLite.
    /// 2. Purge claims belonging to authors who became overmuted / dropped out
    ///    of the social graph (when `purge_removed_authors` is true).
    /// 3. Enforce per-author hard caps.
    /// 4. Evict lowest social-graph-priority blobs down to 90% of
    ///    `max_size_bytes` when over budget.
    pub(crate) fn run_maintenance_sweep(
        &self,
        store: &HashtreeStore,
        buckets: Option<&BucketManager>,
        blob_cache: Option<&BlobCache>,
    ) -> Result<SocialPlaintextSweepReport> {
        let _sweep_guard = self.sweep_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut report = SocialPlaintextSweepReport::default();

        // 1. Flush buffered read touches.
        let touches: Vec<(Hash, (u64, u64))> = {
            let mut pending = self
                .pending_touches
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            pending.drain().collect()
        };
        if !touches.is_empty() {
            let mut conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare(
                    "UPDATE blobs
                     SET last_accessed_at = MAX(last_accessed_at, ?1),
                         access_count = access_count + ?2
                     WHERE hash = ?3",
                )?;
                for (hash, (ts, hits)) in &touches {
                    stmt.execute(params![*ts as i64, *hits as i64, hash.as_slice()])?;
                }
            }
            tx.commit()?;
            report.flushed_touches = touches.len();
        }

        let mut hashes_to_delete: Vec<Hash> = Vec::new();

        // 2. Purge authors removed from the social graph / newly overmuted.
        if self.options.purge_removed_authors && self.authority_ready_for_purge() {
            let distinct_owners: Vec<[u8; 32]> = {
                let conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
                let mut stmt = conn.prepare("SELECT DISTINCT owner_pubkey FROM claims")?;
                let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
                let mut owners = Vec::new();
                for row in rows {
                    if let Ok(pk) = <[u8; 32]>::try_from(row?.as_slice()) {
                        owners.push(pk);
                    }
                }
                owners
            };

            let removed_owners: Vec<[u8; 32]> = distinct_owners
                .into_iter()
                .filter(|pk| self.author_trust_weight(pk).is_none())
                .collect();

            if !removed_owners.is_empty() {
                let purged: Vec<(Hash, u64)> = {
                    let mut conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
                    let tx = conn.transaction()?;
                    {
                        let mut del_claims =
                            tx.prepare("DELETE FROM claims WHERE owner_pubkey = ?1")?;
                        for pk in &removed_owners {
                            del_claims.execute(params![pk.as_slice()])?;
                        }
                    }
                    let orphans: Vec<(Hash, u64)> = {
                        let mut stmt = tx.prepare(
                            "SELECT b.hash, b.size_bytes
                             FROM blobs b
                             WHERE NOT EXISTS (SELECT 1 FROM claims c WHERE c.hash = b.hash)",
                        )?;
                        let rows = stmt.query_map([], |row| {
                            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
                        })?;
                        let mut list = Vec::new();
                        for row in rows {
                            let (hv, sz) = row?;
                            if let Ok(h) = <[u8; 32]>::try_from(hv.as_slice()) {
                                list.push((h, sz.max(0) as u64));
                            }
                        }
                        list
                    };
                    if !orphans.is_empty() {
                        let mut del_blob = tx.prepare("DELETE FROM blobs WHERE hash = ?1")?;
                        for (h, _) in &orphans {
                            del_blob.execute(params![h.as_slice()])?;
                        }
                    }
                    tx.commit()?;
                    orphans
                };

                report.purged_authors = removed_owners.len();
                report.purged_blobs = purged.len();
                report.purged_bytes = purged.iter().map(|(_, s)| *s).sum();
                self.purged_authors_total
                    .fetch_add(removed_owners.len() as u64, Ordering::Relaxed);
                self.remove_hashes_from_memory(&purged);
                hashes_to_delete.extend(purged.into_iter().map(|(h, _)| h));
            }
        }

        // 3. Enforce per-author hard cap across all authors (handles config tightenings).
        if self.options.per_author_hard_cap_bytes > 0 {
            let cap = self.options.per_author_hard_cap_bytes;
            let over_cap_owners: Vec<[u8; 32]> = {
                let conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
                let mut stmt = conn.prepare(
                    "SELECT c.owner_pubkey
                     FROM claims c
                     JOIN blobs b ON b.hash = c.hash
                     GROUP BY c.owner_pubkey
                     HAVING SUM(b.size_bytes) > ?1",
                )?;
                let rows = stmt.query_map(params![cap as i64], |row| row.get::<_, Vec<u8>>(0))?;
                let mut owners = Vec::new();
                for row in rows {
                    if let Ok(pk) = <[u8; 32]>::try_from(row?.as_slice()) {
                        owners.push(pk);
                    }
                }
                owners
            };
            if !over_cap_owners.is_empty() {
                let empty_protected = HashSet::new();
                let evicted: Vec<(Hash, u64)> = {
                    let mut conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
                    let tx = conn.transaction()?;
                    let mut all = Vec::new();
                    for owner in &over_cap_owners {
                        all.extend(enforce_author_hard_cap_tx(
                            &tx,
                            owner,
                            cap,
                            &empty_protected,
                        )?);
                    }
                    tx.commit()?;
                    all
                };
                report.author_cap_evicted_blobs = evicted.len();
                report.author_cap_evicted_bytes = evicted.iter().map(|(_, s)| *s).sum();
                self.remove_hashes_from_memory(&evicted);
                hashes_to_delete.extend(evicted.into_iter().map(|(h, _)| h));
            }
        }

        // 4. Priority-based eviction down to 90% low-watermark when over total budget.
        let current_bytes = self.total_bytes();
        if current_bytes > self.options.max_size_bytes {
            let target_bytes = if self.options.max_size_bytes == 0 {
                0
            } else {
                (self.options.max_size_bytes / 10).saturating_mul(9)
            };
            let now = self.now_secs();
            let (blobs, claims_by_hash) = {
                let conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
                let blobs = load_all_blobs(&conn)?;
                let claims_by_hash = load_all_claims(&conn)?;
                (blobs, claims_by_hash)
            };

            let mut size_by_hash: HashMap<Hash, u64> = HashMap::with_capacity(blobs.len());
            let mut computed_total = 0u64;
            for b in &blobs {
                size_by_hash.insert(b.hash, b.size_bytes);
                computed_total = computed_total.saturating_add(b.size_bytes);
            }

            if computed_total > self.options.max_size_bytes {
                let mut author_bytes: HashMap<[u8; 32], u64> = HashMap::new();
                for (hash, owners) in &claims_by_hash {
                    if let Some(&sz) = size_by_hash.get(hash) {
                        for owner in owners {
                            let entry = author_bytes.entry(*owner).or_insert(0);
                            *entry = entry.saturating_add(sz);
                        }
                    }
                }

                let soft_cap = self.options.per_author_soft_cap_bytes;
                let mut author_effective_weight: HashMap<[u8; 32], f64> =
                    HashMap::with_capacity(author_bytes.len());
                for (&owner, &bytes) in &author_bytes {
                    let trust = self.author_trust_weight(&owner).unwrap_or(0.0);
                    let penalty = if soft_cap > 0 && bytes > soft_cap {
                        (bytes as f64 / soft_cap as f64).powi(2)
                    } else {
                        1.0
                    };
                    author_effective_weight.insert(owner, trust / penalty);
                }

                let mut scored: Vec<(f64, u64, Reverse<u64>, Hash, u64)> = blobs
                    .into_iter()
                    .map(|b| {
                        let best_owner_priority = claims_by_hash
                            .get(&b.hash)
                            .map(|owners| {
                                owners
                                    .iter()
                                    .filter_map(|pk| author_effective_weight.get(pk).copied())
                                    .fold(0.0_f64, f64::max)
                            })
                            .unwrap_or(0.0);
                        let score = retention_score(
                            best_owner_priority,
                            b.size_bytes,
                            b.last_accessed_at,
                            b.access_count,
                            now,
                        );
                        (
                            score,
                            b.last_accessed_at,
                            Reverse(b.size_bytes),
                            b.hash,
                            b.size_bytes,
                        )
                    })
                    .collect();

                // Lowest score evicted first; deterministic tie-breakers:
                // oldest last_accessed_at, largest size, lexicographical hash.
                scored.sort_by(|a, b| {
                    a.0.total_cmp(&b.0)
                        .then_with(|| a.1.cmp(&b.1))
                        .then_with(|| a.2.cmp(&b.2))
                        .then_with(|| a.3.cmp(&b.3))
                });

                let mut victims: Vec<(Hash, u64)> = Vec::new();
                let mut remaining_bytes = computed_total;
                for (_, _, _, hash, sz) in scored {
                    if remaining_bytes <= target_bytes {
                        break;
                    }
                    remaining_bytes = remaining_bytes.saturating_sub(sz);
                    victims.push((hash, sz));
                }

                if !victims.is_empty() {
                    let mut conn = self.db.lock().unwrap_or_else(|p| p.into_inner());
                    let tx = conn.transaction()?;
                    {
                        let mut del_claims = tx.prepare("DELETE FROM claims WHERE hash = ?1")?;
                        let mut del_blobs = tx.prepare("DELETE FROM blobs WHERE hash = ?1")?;
                        for (h, _) in &victims {
                            del_claims.execute(params![h.as_slice()])?;
                            del_blobs.execute(params![h.as_slice()])?;
                        }
                    }
                    tx.commit()?;
                }

                report.budget_evicted_blobs = victims.len();
                report.budget_evicted_bytes = victims.iter().map(|(_, s)| *s).sum();
                self.remove_hashes_from_memory(&victims);
                hashes_to_delete.extend(victims.into_iter().map(|(h, _)| h));
            } else {
                // Reconcile atomic total if drifted.
                self.total_bytes.store(computed_total, Ordering::Relaxed);
            }
        }

        let total_evicted_blobs =
            report.purged_blobs + report.author_cap_evicted_blobs + report.budget_evicted_blobs;
        let total_evicted_bytes =
            report.purged_bytes + report.author_cap_evicted_bytes + report.budget_evicted_bytes;
        if total_evicted_blobs > 0 {
            self.evicted_blobs_total
                .fetch_add(total_evicted_blobs as u64, Ordering::Relaxed);
            self.evicted_bytes_total
                .fetch_add(total_evicted_bytes, Ordering::Relaxed);
        }

        // Delete physical bytes outside all DB locks.
        for hash in hashes_to_delete {
            if self.delete_physical_if_unclaimed(&hash, store, buckets, blob_cache) {
                report.physical_deleted_blobs += 1;
            }
        }

        Ok(report)
    }

    fn remove_hashes_from_memory(&self, removed: &[(Hash, u64)]) {
        if removed.is_empty() {
            return;
        }
        let mut hashes = self.known_hashes.write().unwrap_or_else(|p| p.into_inner());
        for (h, sz) in removed {
            if hashes.remove(h) {
                self.total_bytes.fetch_sub(
                    (*sz).min(self.total_bytes.load(Ordering::Relaxed)),
                    Ordering::Relaxed,
                );
                self.blob_count.fetch_sub(
                    1u64.min(self.blob_count.load(Ordering::Relaxed)),
                    Ordering::Relaxed,
                );
            }
        }
    }

    /// Spawn background allowlist refresher (when `allowlist_url` is set) and
    /// maintenance/eviction sweeper tasks.
    pub(crate) fn spawn_background_tasks(
        self: &Arc<Self>,
        store: Arc<HashtreeStore>,
        buckets: Option<Arc<BucketManager>>,
        blob_cache: Option<Arc<BlobCache>>,
        shutdown: Arc<Notify>,
    ) -> Vec<JoinHandle<()>> {
        let mut handles = Vec::new();

        if self.options.allowlist_url.is_some() {
            let bucket = Arc::clone(self);
            let stop = Arc::clone(&shutdown);
            handles.push(tokio::spawn(async move {
                let normal_interval = Duration::from_secs(bucket.options.allowlist_refresh_secs);
                let retry_interval = Duration::from_secs(ALLOWLIST_RETRY_BACKOFF_SECS);
                loop {
                    let wait = match bucket.refresh_allowlist().await {
                        Ok(count) => {
                            tracing::info!(
                                "Social plaintext allowlist refreshed: {} authors",
                                count
                            );
                            normal_interval
                        }
                        Err(err) => {
                            tracing::warn!("Social plaintext allowlist refresh failed: {}", err);
                            let loaded = bucket
                                .allowlist
                                .read()
                                .unwrap_or_else(|p| p.into_inner())
                                .loaded;
                            if loaded {
                                normal_interval
                            } else {
                                retry_interval
                            }
                        }
                    };
                    tokio::select! {
                        _ = stop.notified() => break,
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }));
        }

        {
            let bucket = Arc::clone(self);
            let stop = Arc::clone(&shutdown);
            let notify = Arc::clone(&self.evict_notify);
            let interval = Duration::from_secs(self.options.eviction_interval_secs);
            handles.push(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = stop.notified() => break,
                        _ = notify.notified() => {}
                        _ = ticker.tick() => {}
                    }
                    let b = Arc::clone(&bucket);
                    let s = Arc::clone(&store);
                    let bm = buckets.clone();
                    let bc = blob_cache.clone();
                    match tokio::task::spawn_blocking(move || {
                        b.run_maintenance_sweep(s.as_ref(), bm.as_deref(), bc.as_deref())
                    })
                    .await
                    {
                        Ok(Ok(report)) => {
                            let total = report.purged_blobs
                                + report.author_cap_evicted_blobs
                                + report.budget_evicted_blobs;
                            if total > 0 || report.purged_authors > 0 {
                                tracing::info!(
                                    purged_authors = report.purged_authors,
                                    purged_blobs = report.purged_blobs,
                                    author_cap_evicted = report.author_cap_evicted_blobs,
                                    budget_evicted = report.budget_evicted_blobs,
                                    physical_deleted = report.physical_deleted_blobs,
                                    "Social plaintext bucket sweep completed"
                                );
                            }
                        }
                        Ok(Err(err)) => {
                            tracing::warn!("Social plaintext bucket sweep failed: {}", err);
                        }
                        Err(err) => {
                            tracing::warn!("Social plaintext bucket sweep task panicked: {}", err);
                        }
                    }
                }
            }));
        }

        handles
    }

    pub fn status_json(&self) -> Value {
        let (author_count, allowlist_loaded, allowlist_authors, last_refresh_at, last_error) = {
            let author_count: u64 = self
                .db
                .lock()
                .ok()
                .and_then(|conn| {
                    conn.query_row("SELECT COUNT(DISTINCT owner_pubkey) FROM claims", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .ok()
                })
                .map(|v| v.max(0) as u64)
                .unwrap_or(0);
            let guard = self.allowlist.read().unwrap_or_else(|p| p.into_inner());
            (
                author_count,
                guard.loaded,
                guard.ranks.len(),
                guard.refreshed_at,
                guard.last_error.clone(),
            )
        };
        json!({
            "enabled": true,
            "max_size_bytes": self.options.max_size_bytes,
            "used_bytes": self.total_bytes(),
            "blob_count": self.blob_count(),
            "author_count": author_count,
            "per_author_soft_cap_bytes": self.options.per_author_soft_cap_bytes,
            "per_author_hard_cap_bytes": self.options.per_author_hard_cap_bytes,
            "purge_removed_authors": self.options.purge_removed_authors,
            "authority": if self.options.allowlist_url.is_some() {
                json!({
                    "kind": "ordered_allowlist",
                    "loaded": allowlist_loaded,
                    "admitted_authors": allowlist_authors,
                    "last_refresh_at": last_refresh_at,
                    "last_error": last_error,
                })
            } else {
                json!({
                    "kind": "local_social_graph",
                    "loaded": self.social_graph.is_some(),
                })
            },
            "evicted_blobs_total": self.evicted_blobs_total.load(Ordering::Relaxed),
            "evicted_bytes_total": self.evicted_bytes_total.load(Ordering::Relaxed),
            "purged_authors_total": self.purged_authors_total.load(Ordering::Relaxed),
        })
    }
}

fn load_all_blobs(conn: &Connection) -> Result<Vec<BlobRow>> {
    let mut stmt =
        conn.prepare("SELECT hash, size_bytes, last_accessed_at, access_count FROM blobs")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, Vec<u8>>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (hv, sz, last_acc, acc_cnt) = row?;
        if let Ok(hash) = <[u8; 32]>::try_from(hv.as_slice()) {
            out.push(BlobRow {
                hash,
                size_bytes: sz.max(0) as u64,
                last_accessed_at: last_acc.max(0) as u64,
                access_count: acc_cnt.max(0) as u64,
            });
        }
    }
    Ok(out)
}

fn load_all_claims(conn: &Connection) -> Result<HashMap<Hash, Vec<[u8; 32]>>> {
    let mut stmt = conn.prepare("SELECT owner_pubkey, hash FROM claims")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut by_hash: HashMap<Hash, Vec<[u8; 32]>> = HashMap::new();
    for row in rows {
        let (pk_vec, hash_vec) = row?;
        if let (Ok(pk), Ok(hash)) = (
            <[u8; 32]>::try_from(pk_vec.as_slice()),
            <[u8; 32]>::try_from(hash_vec.as_slice()),
        ) {
            by_hash.entry(hash).or_default().push(pk);
        }
    }
    Ok(by_hash)
}

/// Evict `owner`'s coldest/oldest claims (excluding `protected` hashes just
/// uploaded in the same request) until `owner`'s claimed bytes `<= hard_cap`.
/// Returns any `(hash, size_bytes)` pairs whose last bucket claim was removed.
fn enforce_author_hard_cap_tx(
    tx: &rusqlite::Transaction<'_>,
    owner: &[u8; 32],
    hard_cap: u64,
    protected: &HashSet<Hash>,
) -> Result<Vec<(Hash, u64)>> {
    let total: i64 = tx.query_row(
        "SELECT COALESCE(SUM(b.size_bytes), 0)
         FROM claims c
         JOIN blobs b ON b.hash = c.hash
         WHERE c.owner_pubkey = ?1",
        params![owner.as_slice()],
        |row| row.get(0),
    )?;
    let mut author_total = total.max(0) as u64;
    if author_total <= hard_cap {
        return Ok(Vec::new());
    }

    let candidates: Vec<(Hash, u64)> = {
        let mut stmt = tx.prepare(
            "SELECT b.hash, b.size_bytes
             FROM claims c
             JOIN blobs b ON b.hash = c.hash
             WHERE c.owner_pubkey = ?1
             ORDER BY b.last_accessed_at ASC, b.access_count ASC, b.size_bytes DESC, b.hash ASC",
        )?;
        let rows = stmt.query_map(params![owner.as_slice()], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut list = Vec::new();
        for row in rows {
            let (hv, sz) = row?;
            if let Ok(hash) = <[u8; 32]>::try_from(hv.as_slice()) {
                list.push((hash, sz.max(0) as u64));
            }
        }
        list
    };

    let mut dropped_claims = Vec::new();
    for (hash, sz) in candidates {
        if author_total <= hard_cap {
            break;
        }
        if protected.contains(&hash) {
            continue;
        }
        tx.execute(
            "DELETE FROM claims WHERE owner_pubkey = ?1 AND hash = ?2",
            params![owner.as_slice(), hash.as_slice()],
        )?;
        author_total = author_total.saturating_sub(sz);
        dropped_claims.push((hash, sz));
    }

    let mut evicted_blobs = Vec::new();
    for (hash, sz) in dropped_claims {
        let remaining: i64 = tx.query_row(
            "SELECT COUNT(*) FROM claims WHERE hash = ?1",
            params![hash.as_slice()],
            |row| row.get(0),
        )?;
        if remaining == 0 {
            tx.execute(
                "DELETE FROM blobs WHERE hash = ?1",
                params![hash.as_slice()],
            )?;
            evicted_blobs.push((hash, sz));
        }
    }
    Ok(evicted_blobs)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use hashtree_core::sha256;
    use nostr::ToBech32;
    use tempfile::TempDir;

    use super::*;

    fn test_options(
        max_size_bytes: u64,
        soft_cap: u64,
        hard_cap: u64,
    ) -> SocialPlaintextBucketOptions {
        SocialPlaintextBucketOptions {
            max_size_bytes,
            per_author_soft_cap_bytes: soft_cap,
            per_author_hard_cap_bytes: hard_cap,
            allowlist_url: Some("file:///test-allowlist".to_string()),
            allowlist_refresh_secs: 300,
            eviction_interval_secs: 60,
            purge_removed_authors: true,
        }
    }

    fn pk(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    #[test]
    fn parse_ordered_allowlist_handles_hex_npub_comments_and_dedup() {
        let keys = nostr::Keys::generate();
        let npub = keys.public_key().to_bech32().unwrap();
        let hex_a = hex::encode(pk(0x11));
        let hex_b = hex::encode(pk(0x22));
        let raw = format!("# comment\n\n{hex_a}\n{npub}\n{hex_b} 0.00123\n{hex_a}\ninvalid-line\n");
        let parsed = parse_ordered_allowlist(&raw);
        assert_eq!(
            parsed,
            vec![pk(0x11), keys.public_key().to_bytes(), pk(0x22)]
        );
    }

    #[test]
    fn social_graph_rank_beats_distant_author_during_eviction() {
        let tmp = TempDir::new().unwrap();
        let store = HashtreeStore::new(tmp.path()).unwrap();
        let now = Arc::new(AtomicU64::new(1_700_000_000));
        let clock_now = Arc::clone(&now);
        let bucket = SocialPlaintextBucket::open_with_clock(
            tmp.path(),
            test_options(25_000, 100_000, 100_000),
            None,
            Arc::new(move || clock_now.load(Ordering::Relaxed)),
        )
        .unwrap();

        // Build allowlist: close_author at rank 1, distant_author at rank 10_000.
        let close_author = pk(0x01);
        let distant_author = pk(0x02);
        let mut list = vec![pk(0x00), close_author];
        for i in 2..10_000u32 {
            let mut id = [0u8; 32];
            id[..4].copy_from_slice(&i.to_be_bytes());
            id[31] = 0xfe;
            list.push(id);
        }
        list.push(distant_author);
        bucket.set_ordered_allowlist(list);

        let close_data = vec![b'A'; 10_000];
        let close_hash = sha256(&close_data);
        store.put_cached_blob_with_inserted(&close_data).unwrap();
        bucket
            .record_uploads(
                close_author,
                &[PlaintextUploadRecord {
                    hash: close_hash,
                    size_bytes: close_data.len() as u64,
                    mime_type: "text/plain".to_string(),
                }],
                &store,
                None,
                None,
            )
            .unwrap();

        let distant_1 = vec![b'B'; 10_000];
        let distant_1_hash = sha256(&distant_1);
        store.put_cached_blob_with_inserted(&distant_1).unwrap();
        let distant_2 = vec![b'C'; 10_000];
        let distant_2_hash = sha256(&distant_2);
        store.put_cached_blob_with_inserted(&distant_2).unwrap();

        // Advance time slightly so distant uploads are actually slightly newer
        // than close_author's upload — rank must still keep close_author's blob!
        now.fetch_add(300, Ordering::Relaxed);
        bucket
            .record_uploads(
                distant_author,
                &[
                    PlaintextUploadRecord {
                        hash: distant_1_hash,
                        size_bytes: distant_1.len() as u64,
                        mime_type: "text/plain".to_string(),
                    },
                    PlaintextUploadRecord {
                        hash: distant_2_hash,
                        size_bytes: distant_2.len() as u64,
                        mime_type: "text/plain".to_string(),
                    },
                ],
                &store,
                None,
                None,
            )
            .unwrap();

        // Total reached 30_000 > inline ceiling (26_250), so inline eviction already
        // brought the bucket down to <= 90% watermark (22_500), keeping close_author!
        let _ = bucket.run_maintenance_sweep(&store, None, None).unwrap();
        assert!(bucket.total_bytes() <= 22_500);
        assert!(bucket.has_any_claim(&close_hash));
        assert!(store.get_blob(&close_hash).unwrap().is_some());
        let distant_remaining = usize::from(bucket.has_any_claim(&distant_1_hash))
            + usize::from(bucket.has_any_claim(&distant_2_hash));
        assert_eq!(distant_remaining, 1);

        // Now push just above max_size_bytes (below the +5% inline ceiling) and
        // verify explicit run_maintenance_sweep evicts the remaining distant blob.
        let tiny_distant = vec![b'D'; 5_500];
        let tiny_distant_hash = sha256(&tiny_distant);
        store.put_cached_blob_with_inserted(&tiny_distant).unwrap();
        bucket
            .record_uploads(
                distant_author,
                &[PlaintextUploadRecord {
                    hash: tiny_distant_hash,
                    size_bytes: tiny_distant.len() as u64,
                    mime_type: "text/plain".to_string(),
                }],
                &store,
                None,
                None,
            )
            .unwrap();
        assert_eq!(bucket.total_bytes(), 25_500);
        let sweep = bucket.run_maintenance_sweep(&store, None, None).unwrap();
        assert!(sweep.budget_evicted_blobs >= 1);
        assert!(bucket.total_bytes() <= 22_500);
        assert!(bucket.has_any_claim(&close_hash));
        assert!(store.get_blob(&close_hash).unwrap().is_some());
    }

    #[test]
    fn per_author_hard_cap_rotates_only_that_authors_oldest_blobs() {
        let tmp = TempDir::new().unwrap();
        let store = HashtreeStore::new(tmp.path()).unwrap();
        let now = Arc::new(AtomicU64::new(1_700_000_000));
        let clock_now = Arc::clone(&now);
        let bucket = SocialPlaintextBucket::open_with_clock(
            tmp.path(),
            test_options(100_000, 15_000, 20_000),
            None,
            Arc::new(move || clock_now.load(Ordering::Relaxed)),
        )
        .unwrap();

        let flooder = pk(0x10);
        let bystander = pk(0x20);
        bucket.set_ordered_allowlist(vec![flooder, bystander]);

        // Bystander uploads 10 KB.
        let bystander_blob = vec![b'X'; 10_000];
        let bystander_hash = sha256(&bystander_blob);
        store
            .put_cached_blob_with_inserted(&bystander_blob)
            .unwrap();
        bucket
            .record_uploads(
                bystander,
                &[PlaintextUploadRecord {
                    hash: bystander_hash,
                    size_bytes: 10_000,
                    mime_type: "image/png".to_string(),
                }],
                &store,
                None,
                None,
            )
            .unwrap();

        // Flooder uploads three 10 KB blobs in sequence (hard cap = 20 KB).
        let mut flood_hashes = Vec::new();
        for i in 0..3u8 {
            now.fetch_add(60, Ordering::Relaxed);
            let data = vec![b'0' + i; 10_000];
            let hash = sha256(&data);
            store.put_cached_blob_with_inserted(&data).unwrap();
            bucket
                .record_uploads(
                    flooder,
                    &[PlaintextUploadRecord {
                        hash,
                        size_bytes: 10_000,
                        mime_type: "image/png".to_string(),
                    }],
                    &store,
                    None,
                    None,
                )
                .unwrap();
            flood_hashes.push(hash);
        }

        // Flooder's oldest blob (0) rotated out immediately; 1 and 2 + bystander remain.
        assert!(!bucket.has_any_claim(&flood_hashes[0]));
        assert!(store.get_blob(&flood_hashes[0]).unwrap().is_none());
        assert!(bucket.has_any_claim(&flood_hashes[1]));
        assert!(bucket.has_any_claim(&flood_hashes[2]));
        assert!(bucket.has_any_claim(&bystander_hash));
        assert!(store.get_blob(&bystander_hash).unwrap().is_some());
    }

    #[test]
    fn overmuted_or_removed_author_purges_only_unprotected_blobs() {
        let tmp = TempDir::new().unwrap();
        let store = HashtreeStore::new(tmp.path()).unwrap();
        let bucket =
            SocialPlaintextBucket::open(tmp.path(), test_options(100_000, 50_000, 50_000), None)
                .unwrap();

        let bad_actor = pk(0x31);
        let good_user = pk(0x32);
        let durable_owner = pk(0x33);
        bucket.set_ordered_allowlist(vec![good_user, bad_actor]);

        // 1. Blob only claimed by bad_actor -> must be purged and deleted.
        let solo_blob = b"bad actor solo plaintext blob payload".to_vec();
        let solo_hash = sha256(&solo_blob);
        store.put_cached_blob_with_inserted(&solo_blob).unwrap();

        // 2. Blob shared by bad_actor AND good_user -> must stay claimed and present.
        let shared_blob = b"shared plaintext blob between good and bad".to_vec();
        let shared_hash = sha256(&shared_blob);
        store.put_cached_blob_with_inserted(&shared_blob).unwrap();

        // 3. Blob claimed by bad_actor AND owned in blob_owners by durable_owner ->
        //    bucket claim purged, physical bytes preserved!
        let owned_blob = b"durable operator owned plaintext blob".to_vec();
        let owned_hash = sha256(&owned_blob);
        store
            .put_owned_blob_with_inserted(&owned_blob, &durable_owner)
            .unwrap();

        bucket
            .record_uploads(
                bad_actor,
                &[
                    PlaintextUploadRecord {
                        hash: solo_hash,
                        size_bytes: solo_blob.len() as u64,
                        mime_type: "text/plain".to_string(),
                    },
                    PlaintextUploadRecord {
                        hash: shared_hash,
                        size_bytes: shared_blob.len() as u64,
                        mime_type: "text/plain".to_string(),
                    },
                    PlaintextUploadRecord {
                        hash: owned_hash,
                        size_bytes: owned_blob.len() as u64,
                        mime_type: "text/plain".to_string(),
                    },
                ],
                &store,
                None,
                None,
            )
            .unwrap();
        bucket
            .record_uploads(
                good_user,
                &[PlaintextUploadRecord {
                    hash: shared_hash,
                    size_bytes: shared_blob.len() as u64,
                    mime_type: "text/plain".to_string(),
                }],
                &store,
                None,
                None,
            )
            .unwrap();

        // Remove bad_actor from allowlist (e.g. became overmuted).
        bucket.set_ordered_allowlist(vec![good_user]);
        let report = bucket.run_maintenance_sweep(&store, None, None).unwrap();

        assert_eq!(report.purged_authors, 1);
        assert_eq!(report.purged_blobs, 2); // solo + owned removed from bucket
        assert_eq!(report.physical_deleted_blobs, 1); // only solo physically deleted!
        assert!(!bucket.has_any_claim(&solo_hash));
        assert!(store.get_blob(&solo_hash).unwrap().is_none());
        assert!(bucket.has_any_claim(&shared_hash));
        assert!(store.get_blob(&shared_hash).unwrap().is_some());
        assert!(!bucket.has_any_claim(&owned_hash));
        assert!(store.get_blob(&owned_hash).unwrap().is_some());
    }

    #[test]
    fn reopen_restores_persisted_total_bytes_and_claims() {
        let tmp = TempDir::new().unwrap();
        let store = HashtreeStore::new(tmp.path()).unwrap();
        let author = pk(0x41);
        let data = b"persisted plaintext blob across restart".to_vec();
        let hash = sha256(&data);
        store.put_cached_blob_with_inserted(&data).unwrap();

        {
            let bucket = SocialPlaintextBucket::open(
                tmp.path(),
                test_options(100_000, 50_000, 50_000),
                None,
            )
            .unwrap();
            bucket.set_ordered_allowlist(vec![author]);
            bucket
                .record_uploads(
                    author,
                    &[PlaintextUploadRecord {
                        hash,
                        size_bytes: data.len() as u64,
                        mime_type: "text/plain".to_string(),
                    }],
                    &store,
                    None,
                    None,
                )
                .unwrap();
            assert_eq!(bucket.total_bytes(), data.len() as u64);
        }

        let reopened =
            SocialPlaintextBucket::open(tmp.path(), test_options(100_000, 50_000, 50_000), None)
                .unwrap();
        assert_eq!(reopened.total_bytes(), data.len() as u64);
        assert_eq!(reopened.blob_count(), 1);
        assert!(reopened.has_any_claim(&hash));
        assert!(reopened.has_owner_claim(&author, &hash).unwrap());
    }

    fn make_blossom_auth(keys: &nostr::Keys, action: &str, hash: Option<&str>) -> String {
        use base64::Engine;
        let expires = nostr::Timestamp::now().as_secs() + 300;
        let mut tags = vec![
            nostr::Tag::custom(nostr::TagKind::Custom("t".into()), [action]),
            nostr::Tag::custom(
                nostr::TagKind::Custom("expiration".into()),
                [expires.to_string()],
            ),
        ];
        if let Some(h) = hash {
            tags.push(nostr::Tag::custom(nostr::TagKind::Custom("x".into()), [h]));
        }
        let event = nostr::EventBuilder::new(
            nostr::Kind::Custom(crate::server::blossom::BLOSSOM_AUTH_KIND),
            "",
        )
        .tags(tags)
        .sign_with_keys(keys)
        .unwrap();
        format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event).unwrap())
        )
    }

    #[tokio::test]
    async fn http_blossom_social_plaintext_upload_read_list_delete_and_evict() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(HashtreeStore::new(tmp.path()).unwrap());
        let allowed_keys = nostr::Keys::generate();
        let social_keys = nostr::Keys::generate();
        let stranger_keys = nostr::Keys::generate();

        let bucket = Arc::new(
            SocialPlaintextBucket::open(tmp.path(), test_options(50_000, 30_000, 30_000), None)
                .unwrap(),
        );
        bucket.set_ordered_allowlist(vec![social_keys.public_key().to_bytes()]);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::HashtreeServer::new(Arc::clone(&store), addr.to_string())
            .with_allowed_pubkeys([allowed_keys.public_key().to_hex()].into())
            .with_public_writes(true)
            .with_require_random_untrusted_ingest(true)
            .with_social_plaintext_bucket(Arc::clone(&bucket));
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_listener_until(listener, async {
            let _ = stopped.await;
        }));

        let base = format!("http://{addr}");
        let http = reqwest::Client::new();

        // 1. Stranger cannot upload raw media (HEAD /upload -> 403, PUT /upload -> 403).
        let png_bytes = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0x42u8; 256]].concat();
        let png_hash = to_hex(&sha256(&png_bytes));
        let head_stranger = http
            .head(format!("{base}/upload"))
            .header(
                "Authorization",
                make_blossom_auth(&stranger_keys, "upload", Some(&png_hash)),
            )
            .header("X-SHA-256", &png_hash)
            .header("X-Content-Length", png_bytes.len().to_string())
            .header("X-Content-Type", "image/png")
            .send()
            .await
            .unwrap();
        assert_eq!(head_stranger.status(), StatusCode::FORBIDDEN);

        let put_stranger = http
            .put(format!("{base}/upload"))
            .header(
                "Authorization",
                make_blossom_auth(&stranger_keys, "upload", Some(&png_hash)),
            )
            .header("Content-Type", "image/png")
            .body(png_bytes.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(put_stranger.status(), StatusCode::FORBIDDEN);

        // Stranger also cannot upload low-entropy application/octet-stream (415).
        let low_entropy = vec![b'z'; 512];
        let low_hash = to_hex(&sha256(&low_entropy));
        let put_stranger_plain = http
            .put(format!("{base}/upload"))
            .header(
                "Authorization",
                make_blossom_auth(&stranger_keys, "upload", Some(&low_hash)),
            )
            .header("Content-Type", "application/octet-stream")
            .body(low_entropy.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(
            put_stranger_plain.status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );

        // 2. Social-graph user succeeds on HEAD /upload and PUT /upload with image/png,
        //    tracked in the bounded bucket (not in durable blob_owners).
        let head_social = http
            .head(format!("{base}/upload"))
            .header(
                "Authorization",
                make_blossom_auth(&social_keys, "upload", Some(&png_hash)),
            )
            .header("X-SHA-256", &png_hash)
            .header("X-Content-Length", png_bytes.len().to_string())
            .header("X-Content-Type", "image/png")
            .send()
            .await
            .unwrap();
        assert_eq!(head_social.status(), StatusCode::OK);

        let put_social = http
            .put(format!("{base}/upload"))
            .header(
                "Authorization",
                make_blossom_auth(&social_keys, "upload", Some(&png_hash)),
            )
            .header("Content-Type", "image/png")
            .body(png_bytes.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(put_social.status(), StatusCode::CREATED);
        assert_eq!(bucket.blob_count(), 1);
        assert_eq!(bucket.total_bytes(), png_bytes.len() as u64);
        assert!(!store
            .is_blob_owner(&sha256(&png_bytes), &social_keys.public_key().to_bytes())
            .unwrap());

        // 3. GET /<sha256>.png serves the uploaded plaintext blob and touches read access.
        let get_resp = http
            .get(format!("{base}/{png_hash}.png"))
            .send()
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        assert_eq!(
            get_resp.bytes().await.unwrap().as_ref(),
            png_bytes.as_slice()
        );

        // 4. GET /list/<pubkey> includes the bucket-tracked blob.
        let list_resp = http
            .get(format!("{base}/list/{}", social_keys.public_key().to_hex()))
            .header(
                "Authorization",
                make_blossom_auth(&social_keys, "list", None),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let listed: Vec<BlobDescriptor> = list_resp.json().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].sha256, png_hash);

        // 5. Explicit allowed_npubs user bypasses the social-plaintext bucket completely.
        let allowed_blob = b"explicit operator allowed plaintext payload".to_vec();
        let allowed_hash = to_hex(&sha256(&allowed_blob));
        let put_allowed = http
            .put(format!("{base}/upload"))
            .header(
                "Authorization",
                make_blossom_auth(&allowed_keys, "upload", Some(&allowed_hash)),
            )
            .header("Content-Type", "text/plain")
            .body(allowed_blob.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(put_allowed.status(), StatusCode::CREATED);
        assert_eq!(bucket.blob_count(), 1); // unchanged!
        assert!(store
            .is_blob_owner(
                &sha256(&allowed_blob),
                &allowed_keys.public_key().to_bytes()
            )
            .unwrap());

        // 6. Encrypted CHK upload from social-graph user does NOT consume the plaintext bucket.
        let chk_bytes: Vec<u8> = (0..512u32)
            .map(|i| ((i.wrapping_mul(167) ^ (i >> 1) ^ 0x5a) & 0xff) as u8)
            .collect();
        let chk_hash = to_hex(&sha256(&chk_bytes));
        let put_chk = http
            .put(format!("{base}/upload"))
            .header(
                "Authorization",
                make_blossom_auth(&social_keys, "upload", Some(&chk_hash)),
            )
            .header("Content-Type", "application/octet-stream")
            .body(chk_bytes.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(put_chk.status(), StatusCode::CREATED);
        assert_eq!(bucket.blob_count(), 1); // still only the PNG!

        // 7. Social-graph user can DELETE their own bucket blob; physical bytes deleted.
        let del_resp = http
            .delete(format!("{base}/{png_hash}"))
            .header(
                "Authorization",
                make_blossom_auth(&social_keys, "delete", Some(&png_hash)),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(del_resp.status(), StatusCode::OK);
        assert_eq!(bucket.blob_count(), 0);
        assert_eq!(bucket.total_bytes(), 0);
        assert!(store.get_blob(&sha256(&png_bytes)).unwrap().is_none());

        // 8. Batch upload from social-graph user records plaintext blobs and rejects oversized batches.
        use base64::Engine;
        let batch_body = serde_json::json!({
            "blobs": [
                {
                    "sha256": low_hash,
                    "content_type": "application/octet-stream",
                    "data": base64::engine::general_purpose::STANDARD.encode(&low_entropy),
                }
            ]
        });
        let put_batch = http
            .post(format!("{base}/upload/batch"))
            .header(
                "Authorization",
                make_blossom_auth(&social_keys, "upload", Some(&low_hash)),
            )
            .json(&batch_body)
            .send()
            .await
            .unwrap();
        assert_eq!(put_batch.status(), StatusCode::OK);
        assert_eq!(bucket.blob_count(), 1);
        assert_eq!(bucket.total_bytes(), low_entropy.len() as u64);

        let _ = stop.send(());
        let _ = task.await;
    }

    #[tokio::test]
    async fn local_social_graph_mode_denies_and_purges_newly_overmuted_author() {
        let _guard = crate::socialgraph::test_lock().await;
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(HashtreeStore::new(tmp.path()).unwrap());
        let graph_store = crate::socialgraph::open_test_social_graph_store(tmp.path()).unwrap();

        let root_keys = nostr::Keys::generate();
        let friend_keys = nostr::Keys::generate();
        crate::socialgraph::set_social_graph_root(&graph_store, &root_keys.public_key().to_bytes());
        let follow = nostr::EventBuilder::new(nostr::Kind::ContactList, "")
            .tags([nostr::Tag::public_key(friend_keys.public_key())])
            .custom_created_at(nostr::Timestamp::from_secs(10))
            .sign_with_keys(&root_keys)
            .unwrap();
        crate::socialgraph::ingest_parsed_event(&graph_store, &follow).unwrap();

        let sg_access = Arc::new(
            SocialGraphAccessControl::new(graph_store.clone(), 2, HashSet::new())
                .with_overmute_threshold(1.0),
        );
        let bucket = Arc::new(
            SocialPlaintextBucket::open(
                tmp.path(),
                SocialPlaintextBucketOptions {
                    max_size_bytes: 50_000,
                    per_author_soft_cap_bytes: 25_000,
                    per_author_hard_cap_bytes: 25_000,
                    allowlist_url: None,
                    allowlist_refresh_secs: 300,
                    eviction_interval_secs: 60,
                    purge_removed_authors: true,
                },
                Some(Arc::clone(&sg_access)),
            )
            .unwrap(),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::HashtreeServer::new(Arc::clone(&store), addr.to_string())
            .with_public_writes(true)
            .with_require_random_untrusted_ingest(true)
            .with_social_graph(sg_access)
            .with_social_plaintext_bucket(Arc::clone(&bucket));
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_listener_until(listener, async {
            let _ = stopped.await;
        }));

        let base = format!("http://{addr}");
        let http = reqwest::Client::new();
        let body = b"friend plaintext image bytes payload".to_vec();
        let hash = sha256(&body);
        let hash_hex = to_hex(&hash);

        let resp1 = http
            .put(format!("{base}/upload"))
            .header(
                "Authorization",
                make_blossom_auth(&friend_keys, "upload", Some(&hash_hex)),
            )
            .header("Content-Type", "image/webp")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::CREATED);
        assert_eq!(bucket.blob_count(), 1);

        // Root mutes friend => overmuted => new uploads rejected and sweep purges old blob!
        let mute = nostr::EventBuilder::new(nostr::Kind::MuteList, "")
            .tags([nostr::Tag::public_key(friend_keys.public_key())])
            .custom_created_at(nostr::Timestamp::from_secs(20))
            .sign_with_keys(&root_keys)
            .unwrap();
        crate::socialgraph::ingest_parsed_event(&graph_store, &mute).unwrap();

        let body2 = b"another plaintext payload after mute".to_vec();
        let hash2_hex = to_hex(&sha256(&body2));
        let resp2 = http
            .put(format!("{base}/upload"))
            .header(
                "Authorization",
                make_blossom_auth(&friend_keys, "upload", Some(&hash2_hex)),
            )
            .header("Content-Type", "image/webp")
            .body(body2)
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::FORBIDDEN);

        let sweep = bucket.run_maintenance_sweep(&store, None, None).unwrap();
        assert_eq!(sweep.purged_authors, 1);
        assert_eq!(sweep.physical_deleted_blobs, 1);
        assert_eq!(bucket.blob_count(), 0);
        assert!(store.get_blob(&hash).unwrap().is_none());

        let _ = stop.send(());
        let _ = task.await;
    }
}
