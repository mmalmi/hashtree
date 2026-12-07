//! Persistent multi-relay Nostr subscription worker with strict event verification,
//! durable-public filtering, optional author allowlisting, and bounded deduplication.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use hashtree_nostr::catchup::is_durable_public_event;
use hashtree_nostr::{
    is_parameterized_replaceable_kind, is_replaceable_kind, stored_event_from_nostr_sdk_event,
    StoredNostrEvent, VerifiedStoredNostrEvent,
};
use lru::LruCache;
use nostr::{Filter, Keys, Kind, PublicKey, RelayMessage, Timestamp};
use nostr_sdk::{pool::RelayLimits, prelude::RelayPoolNotification, Client, ClientOptions};
use tokio::sync::{mpsc, watch};

const MAX_EVENT_JSON_BYTES: usize = 128 * 1024;
const MAX_FUTURE_SKEW_SECS: u64 = 60;
const DIRECT_FILTER_MAX_AUTHORS: usize = 512;
const DIRECT_FILTER_AUTHOR_CHUNK: usize = 256;
const RECENT_SEEN_IDS_CAP: usize = 65_536;
const LIVE_RATE_LIMITER_AUTHORS_CAP: usize = 65_536;
const LIVE_REGULAR_WINDOW_SECS: u64 = 86_400;
const LIVE_META_WINDOW_SECS: u64 = 3_600;
const LIVE_META_LIMIT_PER_HOUR: u32 = 24;

#[derive(Debug, Clone)]
pub(in crate::app::nostr_index) struct AuthorAllowlist {
    pub(in crate::app::nostr_index) pubkeys: Arc<HashSet<[u8; 32]>>,
    pub(in crate::app::nostr_index) distances: Arc<HashMap<[u8; 32], u32>>,
    pub(in crate::app::nostr_index) ordered_hex: Vec<String>,
}

impl AuthorAllowlist {
    /// Parse either plain newline-delimited lowercase 64-hex pubkeys OR
    /// tab-separated `<pubkey>\t<distance>` rows.
    pub(in crate::app::nostr_index) fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("read sync authors file {}", path.display()))?;
        if bytes.len() > 64 * 1024 * 1024 {
            bail!("sync authors file exceeds 64 MiB");
        }
        let text = std::str::from_utf8(&bytes).context("sync authors file must be UTF-8")?;
        Self::parse_str(text)
    }

    pub(super) fn parse_str(text: &str) -> Result<Self> {
        let mut pubkeys = HashSet::new();
        let mut distances = HashMap::new();
        let mut ordered_hex = Vec::new();
        for (line_no, raw_line) in text.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut parts = trimmed.split('\t');
            let hex_pk = parts.next().unwrap_or("").trim();
            let parsed_dist = parts
                .next()
                .map(str::trim)
                .filter(|col| !col.is_empty())
                .and_then(|col| col.parse::<u32>().ok());
            if hex_pk.len() != 64
                || hex_pk
                    .bytes()
                    .any(|b| !b.is_ascii_digit() && !(b'a'..=b'f').contains(&b))
            {
                bail!(
                    "invalid lowercase hex pubkey in authors file at line {}",
                    line_no + 1
                );
            }
            let decoded = hashtree_core::from_hex(hex_pk)
                .with_context(|| format!("decode hex pubkey at line {}", line_no + 1))?;
            if pubkeys.insert(decoded) {
                ordered_hex.push(hex_pk.to_owned());
            }
            if let Some(dist) = parsed_dist {
                distances
                    .entry(decoded)
                    .and_modify(|existing: &mut u32| *existing = (*existing).min(dist))
                    .or_insert(dist);
            }
        }
        if pubkeys.is_empty() {
            bail!("sync authors file contains no valid pubkeys");
        }
        Ok(Self {
            pubkeys: Arc::new(pubkeys),
            distances: Arc::new(distances),
            ordered_hex,
        })
    }

    pub(super) fn contains_hex(&self, pubkey_hex: &str) -> bool {
        hashtree_core::from_hex(pubkey_hex)
            .ok()
            .is_some_and(|bytes| self.pubkeys.contains(&bytes))
    }

    pub(in crate::app::nostr_index) fn distance_hex(&self, pubkey_hex: &str) -> Option<u32> {
        hashtree_core::from_hex(pubkey_hex)
            .ok()
            .and_then(|bytes| self.distances.get(&bytes).copied())
    }

    pub(super) fn distance_bytes(&self, pubkey: &[u8; 32]) -> Option<u32> {
        self.distances.get(pubkey).copied()
    }
}

/// Sliding two-bucket counter with O(1) memory and O(1) updates.
#[derive(Debug, Clone, Copy, Default)]
struct SlidingCounter {
    bucket_start: u64,
    prev_count: u32,
    cur_count: u32,
}

impl SlidingCounter {
    fn try_consume(&mut self, now_secs: u64, window_secs: u64, limit: u32) -> bool {
        let bucket = now_secs / window_secs;
        let current_bucket = self.bucket_start / window_secs;
        if self.bucket_start == 0 || bucket > current_bucket.saturating_add(1) {
            self.bucket_start = bucket * window_secs;
            self.prev_count = 0;
            self.cur_count = 0;
        } else if bucket == current_bucket.saturating_add(1) {
            self.bucket_start = bucket * window_secs;
            self.prev_count = self.cur_count;
            self.cur_count = 0;
        }
        let elapsed_in_bucket = now_secs.saturating_sub(self.bucket_start);
        let prev_weight = window_secs.saturating_sub(elapsed_in_bucket) as f64 / window_secs as f64;
        let effective = (self.prev_count as f64) * prev_weight + (self.cur_count as f64);
        if effective >= f64::from(limit) {
            return false;
        }
        self.cur_count = self.cur_count.saturating_add(1);
        true
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct AuthorRateWindow {
    regular: SlidingCounter,
    meta: SlidingCounter,
}

/// Bounded per-author sliding-window rate limiter for live relay intake.
/// Scales daily regular-event budgets by social-graph distance while giving
/// replaceable metadata updates and kind-5 deletions their own hourly bucket.
pub(in crate::app::nostr_index) struct LiveAuthorRateLimiter {
    windows: LruCache<[u8; 32], AuthorRateWindow>,
}

impl LiveAuthorRateLimiter {
    pub(in crate::app::nostr_index) fn new() -> Self {
        Self {
            windows: LruCache::new(
                NonZeroUsize::new(LIVE_RATE_LIMITER_AUTHORS_CAP).expect("non-zero rate cap"),
            ),
        }
    }

    pub(in crate::app::nostr_index) fn regular_daily_limit(distance: Option<u32>) -> Option<u32> {
        match distance {
            Some(0) => None,
            Some(1) => Some(500),
            Some(2) => Some(200),
            Some(3) => Some(60),
            Some(_) | None => Some(25),
        }
    }

    pub(in crate::app::nostr_index) fn allow(
        &mut self,
        pubkey: [u8; 32],
        distance: Option<u32>,
        kind: u32,
        now_secs: u64,
    ) -> bool {
        if distance == Some(0) {
            return true;
        }
        let is_meta_or_delete =
            kind == 5 || is_replaceable_kind(kind) || is_parameterized_replaceable_kind(kind);
        let entry = self
            .windows
            .get_or_insert_mut(pubkey, AuthorRateWindow::default);
        if is_meta_or_delete {
            entry
                .meta
                .try_consume(now_secs, LIVE_META_WINDOW_SECS, LIVE_META_LIMIT_PER_HOUR)
        } else {
            let Some(limit) = Self::regular_daily_limit(distance) else {
                return true;
            };
            entry
                .regular
                .try_consume(now_secs, LIVE_REGULAR_WINDOW_SECS, limit)
        }
    }
}

#[derive(Debug, Clone)]
pub(in crate::app::nostr_index) struct LiveSubscriptionConfig {
    pub(in crate::app::nostr_index) relays: Vec<String>,
    pub(in crate::app::nostr_index) authors: Option<AuthorAllowlist>,
    pub(in crate::app::nostr_index) kinds: Vec<u16>,
    pub(in crate::app::nostr_index) since: u64,
    pub(in crate::app::nostr_index) channel_capacity: usize,
    pub(in crate::app::nostr_index) enable_author_rate_limit: bool,
}

#[derive(Debug)]
pub(in crate::app::nostr_index) enum IntakeSignal {
    Event(StoredNostrEvent),
    RelayEose(String),
}

pub(in crate::app::nostr_index) struct LiveRelayIntake {
    pub(in crate::app::nostr_index) rx: mpsc::Receiver<IntakeSignal>,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl LiveRelayIntake {
    pub(in crate::app::nostr_index) async fn start(config: LiveSubscriptionConfig) -> Result<Self> {
        let mut limits = RelayLimits::default();
        limits.events.max_size = Some(MAX_EVENT_JSON_BYTES as u32);
        let client = Client::builder()
            .signer(Keys::generate())
            .opts(ClientOptions::new().relay_limits(limits))
            .build();
        for relay in &config.relays {
            client
                .add_relay(relay)
                .await
                .with_context(|| format!("add sync source relay {relay}"))?;
        }
        let mut notifications = client.notifications();
        client.connect().await;

        let filters = build_subscription_filters(&config);
        for filter in filters {
            let _ = client.subscribe(filter, None).await;
        }

        let (tx, rx) = mpsc::channel(config.channel_capacity.max(64));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let allowed_kinds: Option<BTreeSet<u32>> = if config.kinds.is_empty() {
            None
        } else {
            Some(config.kinds.iter().copied().map(u32::from).collect())
        };
        let authors = config.authors.clone();
        let since_floor = config.since;
        let enable_author_rate_limit = config.enable_author_rate_limit;

        let task = tokio::spawn(async move {
            let mut seen = LruCache::<[u8; 32], ()>::new(
                NonZeroUsize::new(RECENT_SEEN_IDS_CAP).expect("non-zero seen cap"),
            );
            let mut rate_limiter = enable_author_rate_limit.then(LiveAuthorRateLimiter::new);
            let mut rate_limited_count = 0u64;
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    notice = notifications.recv() => {
                        match notice {
                            Ok(RelayPoolNotification::Event { event, .. }) => {
                                let stored = stored_event_from_nostr_sdk_event(&event);
                                let now_secs = unix_now_secs();
                                if !admit_live_event(
                                    &stored,
                                    authors.as_ref(),
                                    allowed_kinds.as_ref(),
                                    since_floor,
                                    now_secs,
                                ) {
                                    continue;
                                }
                                let Ok(id_bytes) = hashtree_core::from_hex(&stored.id) else {
                                    continue;
                                };
                                if seen.contains(&id_bytes) {
                                    continue;
                                }
                                let Ok(verified) = VerifiedStoredNostrEvent::try_from(stored.clone()) else {
                                    continue;
                                };
                                if verified.as_stored() != &stored {
                                    continue;
                                }
                                // Enforce rate limit AFTER signature verification so forged
                                // events cannot exhaust a legitimate author's quota.
                                if let Some(limiter) = rate_limiter.as_mut() {
                                    if let Ok(pubkey_bytes) = hashtree_core::from_hex(&stored.pubkey) {
                                        let distance = authors
                                            .as_ref()
                                            .and_then(|list| list.distance_bytes(&pubkey_bytes));
                                        if !limiter.allow(pubkey_bytes, distance, stored.kind, now_secs) {
                                            seen.put(id_bytes, ());
                                            rate_limited_count = rate_limited_count.saturating_add(1);
                                            if rate_limited_count <= 5 || rate_limited_count % 1000 == 0 {
                                                tracing::warn!(
                                                    rate_limited = rate_limited_count,
                                                    distance = ?distance,
                                                    kind = stored.kind,
                                                    "Rate-limited high-volume author during live Nostr sync"
                                                );
                                            }
                                            continue;
                                        }
                                    }
                                }
                                seen.put(id_bytes, ());
                                if tx.send(IntakeSignal::Event(stored)).await.is_err() {
                                    break;
                                }
                            }
                            Ok(RelayPoolNotification::Message { relay_url, message }) => {
                                if matches!(message, RelayMessage::EndOfStoredEvents(_)) {
                                    let _ = tx
                                        .send(IntakeSignal::RelayEose(relay_url.to_string()))
                                        .await;
                                }
                            }
                            Ok(RelayPoolNotification::Shutdown) => break,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                tracing::warn!(skipped, "Nostr sync notification stream lagged");
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), client.disconnect()).await;
        });

        Ok(Self {
            rx,
            shutdown_tx,
            task,
        })
    }

    pub(in crate::app::nostr_index) async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
}

fn build_subscription_filters(config: &LiveSubscriptionConfig) -> Vec<Filter> {
    let base = || {
        let mut filter = Filter::new().since(Timestamp::from(config.since));
        if !config.kinds.is_empty() {
            filter = filter.kinds(config.kinds.iter().copied().map(Kind::from));
        }
        filter
    };
    if let Some(authors) = &config.authors {
        if authors.ordered_hex.len() <= DIRECT_FILTER_MAX_AUTHORS {
            let pks: Vec<PublicKey> = authors
                .ordered_hex
                .iter()
                .filter_map(|hex| PublicKey::from_hex(hex).ok())
                .collect();
            if !pks.is_empty() {
                return pks
                    .chunks(DIRECT_FILTER_AUTHOR_CHUNK)
                    .map(|chunk| base().authors(chunk.iter().copied()))
                    .collect();
            }
        }
    }
    vec![base()]
}

pub(super) fn admit_live_event(
    event: &StoredNostrEvent,
    authors: Option<&AuthorAllowlist>,
    allowed_kinds: Option<&BTreeSet<u32>>,
    since_floor: u64,
    now_secs: u64,
) -> bool {
    if event.created_at < since_floor
        || event.created_at > now_secs.saturating_add(MAX_FUTURE_SKEW_SECS)
    {
        return false;
    }
    if !is_durable_public_event(event) {
        return false;
    }
    if let Some(kinds) = allowed_kinds {
        if !kinds.contains(&event.kind) {
            return false;
        }
    }
    if let Some(allowlist) = authors {
        if !allowlist.contains_hex(&event.pubkey) {
            return false;
        }
    }
    if serde_json::to_vec(event).map_or(true, |bytes| bytes.len() > MAX_EVENT_JSON_BYTES) {
        return false;
    }
    true
}

pub(in crate::app::nostr_index) fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
