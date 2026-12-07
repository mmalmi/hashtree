//! Persistent multi-relay Nostr subscription worker with strict event verification,
//! durable-public filtering, optional author allowlisting, and bounded deduplication.

use std::collections::{BTreeSet, HashSet};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use hashtree_nostr::catchup::is_durable_public_event;
use hashtree_nostr::{
    stored_event_from_nostr_sdk_event, StoredNostrEvent, VerifiedStoredNostrEvent,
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

#[derive(Debug, Clone)]
pub(in crate::app::nostr_index) struct AuthorAllowlist {
    pub(in crate::app::nostr_index) pubkeys: Arc<HashSet<[u8; 32]>>,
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
        let mut ordered_hex = Vec::new();
        for (line_no, raw_line) in text.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let hex_pk = trimmed.split('\t').next().unwrap_or("").trim();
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
        }
        if pubkeys.is_empty() {
            bail!("sync authors file contains no valid pubkeys");
        }
        Ok(Self {
            pubkeys: Arc::new(pubkeys),
            ordered_hex,
        })
    }

    pub(super) fn contains_hex(&self, pubkey_hex: &str) -> bool {
        hashtree_core::from_hex(pubkey_hex)
            .ok()
            .is_some_and(|bytes| self.pubkeys.contains(&bytes))
    }
}

#[derive(Debug, Clone)]
pub(in crate::app::nostr_index) struct LiveSubscriptionConfig {
    pub(in crate::app::nostr_index) relays: Vec<String>,
    pub(in crate::app::nostr_index) authors: Option<AuthorAllowlist>,
    pub(in crate::app::nostr_index) kinds: Vec<u16>,
    pub(in crate::app::nostr_index) since: u64,
    pub(in crate::app::nostr_index) channel_capacity: usize,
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

        let task = tokio::spawn(async move {
            let mut seen = LruCache::<[u8; 32], ()>::new(
                NonZeroUsize::new(RECENT_SEEN_IDS_CAP).expect("non-zero seen cap"),
            );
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
                                if !admit_live_event(
                                    &stored,
                                    authors.as_ref(),
                                    allowed_kinds.as_ref(),
                                    since_floor,
                                    unix_now_secs(),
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
