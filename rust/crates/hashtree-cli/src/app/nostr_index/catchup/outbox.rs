//! Opt-in, bounded author write-relay supplementation (NIP-65 kind 10002 with
//! legacy kind 3 fallback) using `nostr-pubsub`'s pure outbox planner and
//! conditional NIP-77 negentropy reconciliation.
//!
//! Supplemental write-relay results are best-effort observations merged by
//! verified event ID; they never alter `CatchupPolicy`, relay coverage proofs,
//! or fail an author whose required core relays succeeded.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, RwLock,
};
use std::time::Duration;

use hashtree_nostr::{catchup::CatchupPolicy, StoredNostrEvent};
use nostr::PublicKey;
use nostr_pubsub::{plan_author_relays, AuthorRelayPlan, AuthorRelayPlanOptions, RelayListUse};
use tokio::time::Instant;

mod transport;

#[cfg(test)]
mod tests;

use transport::{
    connect_socket, fetch_relay_lists_from_core_relays, query_author_ids, query_author_req,
    reconcile_negentropy, NegOutcome, NegentropySupport, OutboxSocket,
};

const DEFAULT_MAX_TOTAL_RELAYS: usize = 24;
const DEFAULT_MAX_RELAYS_PER_AUTHOR_LIST: usize = 10;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const RELAY_QUERY_TIMEOUT: Duration = Duration::from_secs(4);
const NEG_FIRST_REPLY_TIMEOUT: Duration = Duration::from_secs(2);
const AUTHOR_OUTBOX_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_SUPPLEMENT_EVENTS_PER_RELAY: usize = 1000;

#[derive(Debug, Clone)]
pub(super) struct OutboxConfig {
    pub relays_per_author: usize,
    pub max_total_relays: usize,
    pub discovery_timeout: Duration,
    pub connect_timeout: Duration,
    pub query_timeout: Duration,
    pub neg_first_reply_timeout: Duration,
    pub author_timeout: Duration,
    #[cfg(test)]
    pub allow_private_for_test: bool,
}

impl OutboxConfig {
    pub(super) fn new(relays_per_author: usize) -> Self {
        Self {
            relays_per_author,
            max_total_relays: DEFAULT_MAX_TOTAL_RELAYS,
            discovery_timeout: DISCOVERY_TIMEOUT,
            connect_timeout: CONNECT_TIMEOUT,
            query_timeout: RELAY_QUERY_TIMEOUT,
            neg_first_reply_timeout: NEG_FIRST_REPLY_TIMEOUT,
            author_timeout: AUTHOR_OUTBOX_TIMEOUT,
            #[cfg(test)]
            allow_private_for_test: false,
        }
    }
}

#[derive(Default)]
struct OutboxMetrics {
    neg_used: AtomicU64,
    neg_zero_missing: AtomicU64,
    neg_unsupported: AtomicU64,
    req_used: AtomicU64,
    events_added: AtomicU64,
}

#[derive(Default)]
struct OutboxRelayConn {
    socket: Option<OutboxSocket>,
    sequence: u64,
}

impl OutboxRelayConn {
    fn next_sub_id(&mut self, prefix: &str) -> String {
        self.sequence += 1;
        format!("{prefix}-{}", self.sequence)
    }
}

pub(super) struct OutboxSession {
    plan: AuthorRelayPlan,
    config: OutboxConfig,
    connections: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<OutboxRelayConn>>>>,
    quarantined: RwLock<BTreeMap<String, String>>,
    negentropy: RwLock<BTreeMap<String, NegentropySupport>>,
    metrics: OutboxMetrics,
}

impl OutboxSession {
    /// Discover NIP-65 (`kind: 10002`) and legacy `kind: 3` relay lists for the
    /// run's authors via one batched query against `core_relays`, then compute
    /// a deterministic greedy-coverage outbox plan via `nostr-pubsub`.
    pub(super) async fn discover(
        core_relays: &[String],
        authors: &[String],
        config: OutboxConfig,
    ) -> Option<Arc<Self>> {
        if config.relays_per_author == 0 || authors.is_empty() {
            return None;
        }
        let author_pks: BTreeSet<PublicKey> = authors
            .iter()
            .filter_map(|hex_pk| PublicKey::from_hex(hex_pk).ok())
            .collect();
        if author_pks.is_empty() {
            return None;
        }
        let events =
            fetch_relay_lists_from_core_relays(core_relays, authors, config.discovery_timeout)
                .await;
        let plan_options = AuthorRelayPlanOptions {
            authors: Some(author_pks),
            use_kind: RelayListUse::Write,
            relays_per_author: config.relays_per_author,
            max_relays: config.max_total_relays,
            max_relays_per_author_list: DEFAULT_MAX_RELAYS_PER_AUTHOR_LIST,
            exclude: core_relays.iter().cloned().collect(),
            fallback_to_contact_list: true,
        };
        let plan = match plan_author_relays(&events, &plan_options) {
            Ok(plan) => plan,
            Err(error) => {
                tracing::warn!(%error, "Failed to build outbox relay plan; skipping write relays");
                return None;
            }
        };
        eprintln!(
            "Nostr catchup outbox plan: authors_with_write_relays={}/{} supplemental_relays={} relay_list_events={}",
            plan.by_author.len(),
            authors.len(),
            plan.relays.len(),
            events.len(),
        );
        if plan.relays.is_empty() {
            return None;
        }
        let session = Arc::new(Self::from_plan(plan, config));
        // Concurrently pre-connect planned supplemental relays once at startup
        // (while core relays are already prefetching!) so dead write relays are
        // quarantined in one bounded 2s wave instead of stalling author slots.
        session.prewarm_connections().await;
        Some(session)
    }

    async fn prewarm_connections(&self) {
        let futs = self.plan.relays.iter().map(|relay| {
            let relay = relay.clone();
            async move {
                let conn_lock = self.relay_conn(&relay);
                let mut conn = conn_lock.lock().await;
                if conn.socket.is_some() || self.is_quarantined(&relay) {
                    return;
                }
                #[cfg(test)]
                let connected = connect_socket(
                    &relay,
                    self.config.connect_timeout,
                    self.config.allow_private_for_test,
                )
                .await;
                #[cfg(not(test))]
                let connected = connect_socket(&relay, self.config.connect_timeout).await;
                match connected {
                    Ok(socket) => conn.socket = Some(socket),
                    Err(error) => self.quarantine(&relay, error.to_string()),
                }
            }
        });
        let _ = futures::future::join_all(futs).await;
    }

    pub(super) fn from_plan(plan: AuthorRelayPlan, config: OutboxConfig) -> Self {
        Self {
            plan,
            config,
            connections: Mutex::new(BTreeMap::new()),
            quarantined: RwLock::new(BTreeMap::new()),
            negentropy: RwLock::new(BTreeMap::new()),
            metrics: OutboxMetrics::default(),
        }
    }

    pub(super) fn log_summary(&self) {
        let quarantined = self
            .quarantined
            .read()
            .map(|map| map.len())
            .unwrap_or_default();
        eprintln!(
            "Nostr catchup outbox summary: authors_planned={} relays_planned={} relays_quarantined={} neg_used={} neg_zero_missing={} neg_unsupported={} req_used={} events_added={}",
            self.plan.by_author.len(),
            self.plan.relays.len(),
            quarantined,
            self.metrics.neg_used.load(Ordering::Relaxed),
            self.metrics.neg_zero_missing.load(Ordering::Relaxed),
            self.metrics.neg_unsupported.load(Ordering::Relaxed),
            self.metrics.req_used.load(Ordering::Relaxed),
            self.metrics.events_added.load(Ordering::Relaxed),
        );
    }

    fn is_quarantined(&self, relay: &str) -> bool {
        self.quarantined
            .read()
            .is_ok_and(|map| map.contains_key(relay))
    }

    fn quarantine(&self, relay: &str, reason: String) {
        if let Ok(mut map) = self.quarantined.write() {
            map.entry(relay.to_owned()).or_insert(reason);
        }
    }

    fn negentropy_support(&self, relay: &str) -> NegentropySupport {
        self.negentropy
            .read()
            .ok()
            .and_then(|map| map.get(relay).copied())
            .unwrap_or(NegentropySupport::Unknown)
    }

    fn set_negentropy_support(&self, relay: &str, support: NegentropySupport) {
        if let Ok(mut map) = self.negentropy.write() {
            map.insert(relay.to_owned(), support);
        }
    }

    fn relay_conn(&self, relay: &str) -> Arc<tokio::sync::Mutex<OutboxRelayConn>> {
        let mut map = self
            .connections
            .lock()
            .expect("outbox connection map lock poisoned");
        map.entry(relay.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(OutboxRelayConn::default())))
            .clone()
    }

    /// Supplement `relay_events` from the author's planned write relays within
    /// bounded timeouts and byte/event limits. Returns how many new events were
    /// merged. Never fails the author or modifies required relay coverage.
    pub(super) async fn supplement_author(
        &self,
        author: &str,
        policy: &CatchupPolicy,
        since: u64,
        until: u64,
        relay_events: &mut Vec<StoredNostrEvent>,
    ) -> usize {
        let Ok(pubkey) = PublicKey::from_hex(author) else {
            return 0;
        };
        let Some(write_relays) = self.plan.by_author.get(&pubkey) else {
            return 0;
        };
        let active_relays: Vec<String> = write_relays
            .iter()
            .filter(|relay| !self.is_quarantined(relay))
            .cloned()
            .collect();
        if active_relays.is_empty() {
            return 0;
        }

        // Snapshot already-known events in memory (core relays + P2P) so
        // conditional NIP-77 can skip downloading duplicates with zero disk I/O.
        let known_snapshot: Vec<StoredNostrEvent> = relay_events.clone();
        let remaining_events = policy
            .max_events_per_author
            .saturating_sub(known_snapshot.len());
        if remaining_events == 0 {
            return 0;
        }
        let existing_bytes: usize = known_snapshot
            .iter()
            .filter_map(|event| serde_json::to_vec(event).ok().map(|v| v.len()))
            .sum();
        let remaining_bytes = policy.max_bytes_per_author.saturating_sub(existing_bytes);
        if remaining_bytes == 0 {
            return 0;
        }

        let per_relay_limit = remaining_events.min(MAX_SUPPLEMENT_EVENTS_PER_RELAY);
        let futs = active_relays.iter().map(|relay| {
            self.query_one_write_relay(
                relay,
                author,
                &policy.kinds,
                since,
                until,
                &known_snapshot,
                per_relay_limit,
                remaining_bytes,
            )
        });
        let results =
            match tokio::time::timeout(self.config.author_timeout, futures::future::join_all(futs))
                .await
            {
                Ok(results) => results,
                Err(_) => return 0,
            };

        let mut existing_ids: BTreeSet<String> =
            relay_events.iter().map(|event| event.id.clone()).collect();
        let mut added = 0usize;
        let mut total_bytes = existing_bytes;
        for events in results.into_iter().flatten() {
            for event in events {
                if existing_ids.contains(&event.id) {
                    continue;
                }
                let Ok(encoded_len) = serde_json::to_vec(&event).map(|v| v.len()) else {
                    continue;
                };
                if relay_events.len() >= policy.max_events_per_author
                    || total_bytes.saturating_add(encoded_len) > policy.max_bytes_per_author
                {
                    break;
                }
                existing_ids.insert(event.id.clone());
                total_bytes = total_bytes.saturating_add(encoded_len);
                relay_events.push(event);
                added += 1;
            }
        }
        if added > 0 {
            relay_events.sort_by(|left, right| left.id.cmp(&right.id));
            self.metrics
                .events_added
                .fetch_add(added as u64, Ordering::Relaxed);
        }
        added
    }

    #[allow(clippy::too_many_arguments)]
    async fn query_one_write_relay(
        &self,
        relay: &str,
        author: &str,
        kinds: &[u16],
        since: u64,
        until: u64,
        known_events: &[StoredNostrEvent],
        limit: usize,
        max_bytes: usize,
    ) -> Option<Vec<StoredNostrEvent>> {
        if self.is_quarantined(relay) {
            return None;
        }
        let conn_lock = self.relay_conn(relay);
        let mut conn =
            match tokio::time::timeout(self.config.author_timeout, conn_lock.lock()).await {
                Ok(guard) => guard,
                Err(_) => return None,
            };
        if self.is_quarantined(relay) {
            return None;
        }

        if conn.socket.is_none() {
            #[cfg(test)]
            let connected = connect_socket(
                relay,
                self.config.connect_timeout,
                self.config.allow_private_for_test,
            )
            .await;
            #[cfg(not(test))]
            let connected = connect_socket(relay, self.config.connect_timeout).await;
            match connected {
                Ok(socket) => conn.socket = Some(socket),
                Err(error) => {
                    self.quarantine(relay, error.to_string());
                    return None;
                }
            }
        }

        let deadline = Instant::now() + self.config.query_timeout;
        // Only use NIP-77 negentropy when we already hold >= 1 verified event
        // for this author in memory AND the relay hasn't rejected NIP-77.
        // With an empty local set, plain 1-RTT REQ is strictly faster.
        let use_negentropy = !known_events.is_empty()
            && self.negentropy_support(relay) != NegentropySupport::Unsupported;

        if use_negentropy {
            let sub_id = conn.next_sub_id("outbox-neg");
            let neg_result = {
                let socket = conn.socket.as_mut().expect("connected outbox socket");
                reconcile_negentropy(
                    socket,
                    &sub_id,
                    author,
                    kinds,
                    since,
                    until,
                    known_events,
                    deadline,
                    self.config.neg_first_reply_timeout,
                )
                .await
            };
            match neg_result {
                Ok(NegOutcome::Reconciled(mut missing_ids)) => {
                    self.set_negentropy_support(relay, NegentropySupport::Supported);
                    self.metrics.neg_used.fetch_add(1, Ordering::Relaxed);
                    if missing_ids.is_empty() {
                        self.metrics
                            .neg_zero_missing
                            .fetch_add(1, Ordering::Relaxed);
                        return Some(Vec::new());
                    }
                    missing_ids.truncate(limit);
                    let fetch_sub = conn.next_sub_id("outbox-get");
                    let socket = conn.socket.as_mut().expect("connected outbox socket");
                    match query_author_ids(
                        socket,
                        &fetch_sub,
                        author,
                        kinds,
                        since,
                        until,
                        &missing_ids,
                        max_bytes,
                        deadline,
                    )
                    .await
                    {
                        Ok(events) => return Some(events),
                        Err(error) => {
                            conn.socket = None;
                            self.quarantine(relay, error.to_string());
                            return None;
                        }
                    }
                }
                Ok(NegOutcome::Unsupported) => {
                    self.set_negentropy_support(relay, NegentropySupport::Unsupported);
                    self.metrics.neg_unsupported.fetch_add(1, Ordering::Relaxed);
                }
                Ok(NegOutcome::SilentTimeout) => {
                    self.set_negentropy_support(relay, NegentropySupport::Unsupported);
                    self.metrics.neg_unsupported.fetch_add(1, Ordering::Relaxed);
                    // Reconnect cleanly so a late NEG-MSG cannot pollute the REQ fallback.
                    conn.socket = None;
                    #[cfg(test)]
                    let reconnected = connect_socket(
                        relay,
                        self.config.connect_timeout,
                        self.config.allow_private_for_test,
                    )
                    .await;
                    #[cfg(not(test))]
                    let reconnected = connect_socket(relay, self.config.connect_timeout).await;
                    match reconnected {
                        Ok(socket) => conn.socket = Some(socket),
                        Err(error) => {
                            self.quarantine(relay, error.to_string());
                            return None;
                        }
                    }
                }
                Err(error) => {
                    conn.socket = None;
                    self.quarantine(relay, error.to_string());
                    return None;
                }
            }
        }

        // Plain 1-RTT REQ path (used when known set is empty or relay lacks NIP-77).
        self.metrics.req_used.fetch_add(1, Ordering::Relaxed);
        let sub_id = conn.next_sub_id("outbox-req");
        let req_deadline = Instant::now() + self.config.query_timeout;
        let socket = conn.socket.as_mut().expect("connected outbox socket");
        match query_author_req(
            socket,
            &sub_id,
            author,
            kinds,
            since,
            until,
            limit,
            max_bytes,
            req_deadline,
        )
        .await
        {
            Ok(events) => Some(events),
            Err(error) => {
                conn.socket = None;
                self.quarantine(relay, error.to_string());
                None
            }
        }
    }
}
