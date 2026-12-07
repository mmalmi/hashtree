//! Best-effort, bounded depth-1 hydration for quoted posts, reply parents,
//! repost targets, and missing `kind: 0` profiles of hydrated authors.
//!
//! Design invariants:
//! - Strictly depth 1: targets are extracted only from admitted primary events,
//!   never recursively from hydrated events.
//! - Zero-blob-read existence checks against `by-id`, `replaceable`, and
//!   `parameterized-replaceable` B-tree indexes before touching the network.
//! - SSRF-safe relay hint connections (canonical public `wss://` URL + DNS
//!   resolution verified against `is_public_ip`, connecting to the verified IP).
//! - Every hydrated event passes byte-size, timestamp-skew, requested-target,
//!   `is_durable_public_event`, and Schnorr signature (`VerifiedStoredNostrEvent`)
//!   checks before admission.
//! - Bounded latency, target cap, and negative miss cache ensure relay errors or
//!   deleted IDs never stall or fail commits.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use futures::{future::join_all, SinkExt, StreamExt};
use hashtree_core::{Cid, Store};
use hashtree_nostr::catchup::is_durable_public_event;
use hashtree_nostr::{
    compare_nostr_replaceable_events, is_parameterized_replaceable_kind, is_replaceable_kind,
    stored_event_from_nostr_sdk_event, NostrEventStore, StoredNostrEvent, VerifiedStoredNostrEvent,
    HASHTREE_ROOT_KIND,
};
use lru::LruCache;
use nostr::nips::nip19::Nip19;
use nostr::{Event, FromBech32};
use nostr_pubsub::{is_public_ip, normalize_relay_url};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    client_async_tls_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    MaybeTlsStream, WebSocketStream,
};

use super::live_buffer::unix_now_secs;

type RelaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(in crate::app::nostr_index) const DEFAULT_HYDRATE_TIMEOUT_SECS: u64 = 5;
pub(in crate::app::nostr_index) const DEFAULT_HYDRATE_MAX_TARGETS: usize = 256;
pub(in crate::app::nostr_index) const DEFAULT_HYDRATE_MAX_PROFILES: usize = 64;

const MAX_CONTENT_SCAN_BYTES: usize = 64 * 1024;
const MAX_REFS_PER_EVENT: usize = 32;
const MAX_HINTS_PER_TARGET: usize = 4;
const MAX_D_TAG_BYTES: usize = 512;
const MAX_HYDRATED_EVENT_JSON_BYTES: usize = 128 * 1024;
const MAX_FUTURE_SKEW_SECS: u64 = 60;
const ID_FETCH_CHUNK_SIZE: usize = 128;
const COORD_FILTERS_PER_REQ: usize = 16;
const PROFILE_AUTHORS_CHUNK_SIZE: usize = 64;
const MAX_HINT_RELAYS_PER_PASS: usize = 8;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(100);
const MISS_CACHE_IDS_CAP: usize = 65_536;
const MISS_CACHE_COORDS_CAP: usize = 16_384;
const MISS_CACHE_PROFILES_CAP: usize = 32_768;
const FAILED_HINT_RELAYS_CAP: usize = 1_024;
const MISS_TTL_COMPLETE: Duration = Duration::from_secs(3_600);
const MISS_TTL_TRANSIENT: Duration = Duration::from_secs(60);
const FAILED_HINT_RELAY_COOLDOWN: Duration = Duration::from_secs(600);
const LEGACY_ROOT_KIND: u32 = 30_078;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct AddressCoordinate {
    pub(super) kind: u32,
    pub(super) pubkey: String,
    pub(super) d_tag: String,
}

impl AddressCoordinate {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        let mut parts = raw.splitn(3, ':');
        let kind: u32 = parts.next()?.parse().ok()?;
        let pubkey = normalize_hex64(parts.next()?)?;
        let d_tag = parts.next()?;
        if d_tag.len() > MAX_D_TAG_BYTES {
            return None;
        }
        if !is_parameterized_replaceable_kind(kind) && !is_replaceable_kind(kind) {
            return None;
        }
        if kind == HASHTREE_ROOT_KIND || kind == LEGACY_ROOT_KIND {
            return None;
        }
        Some(Self {
            kind,
            pubkey,
            d_tag: d_tag.to_owned(),
        })
    }

    fn is_parameterized(&self) -> bool {
        is_parameterized_replaceable_kind(self.kind)
    }
}

#[derive(Debug, Default)]
pub(super) struct ExtractedReferences {
    pub(super) event_ids: BTreeMap<String, Vec<String>>,
    pub(super) coordinates: BTreeMap<AddressCoordinate, Vec<String>>,
    pub(super) embedded_events: BTreeMap<String, StoredNostrEvent>,
}

#[derive(Debug, Clone)]
pub(in crate::app::nostr_index) struct HydrateConfig {
    pub(in crate::app::nostr_index) relays: Vec<String>,
    pub(in crate::app::nostr_index) timeout: Duration,
    pub(in crate::app::nostr_index) max_targets: usize,
    pub(in crate::app::nostr_index) max_profiles: usize,
    #[cfg(test)]
    pub(in crate::app::nostr_index) allow_private_hint_relays: bool,
}

impl HydrateConfig {
    pub(in crate::app::nostr_index) fn new(
        relays: Vec<String>,
        timeout_secs: u64,
        max_targets: usize,
    ) -> Self {
        let timeout = Duration::from_secs(if timeout_secs == 0 {
            DEFAULT_HYDRATE_TIMEOUT_SECS
        } else {
            timeout_secs
        });
        let max_targets = if max_targets == 0 {
            DEFAULT_HYDRATE_MAX_TARGETS
        } else {
            max_targets
        };
        Self {
            relays,
            timeout,
            max_targets,
            max_profiles: DEFAULT_HYDRATE_MAX_PROFILES,
            #[cfg(test)]
            allow_private_hint_relays: false,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(in crate::app::nostr_index) struct HydrateReport {
    pub(in crate::app::nostr_index) events: Vec<StoredNostrEvent>,
    pub(in crate::app::nostr_index) embedded_recovered: usize,
    pub(in crate::app::nostr_index) targets_requested: usize,
    pub(in crate::app::nostr_index) targets_fetched: usize,
    pub(in crate::app::nostr_index) profiles_fetched: usize,
    pub(in crate::app::nostr_index) elapsed_ms: u64,
}

pub(in crate::app::nostr_index) struct ReferenceHydrator {
    config: HydrateConfig,
    configured_relays: Vec<String>,
    configured_relay_keys: HashSet<String>,
    sockets: HashMap<String, RelaySocket>,
    missed_ids: LruCache<[u8; 32], Instant>,
    missed_coords: LruCache<AddressCoordinate, Instant>,
    missed_profiles: LruCache<[u8; 32], Instant>,
    failed_hint_relays: LruCache<String, Instant>,
}

impl ReferenceHydrator {
    pub(in crate::app::nostr_index) fn new(config: HydrateConfig) -> Self {
        let mut configured_relays = Vec::new();
        let mut configured_relay_keys = HashSet::new();
        for relay in &config.relays {
            let trimmed = relay.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = relay_dedup_key(trimmed);
            if configured_relay_keys.insert(key) {
                configured_relays.push(trimmed.to_owned());
            }
        }
        Self {
            config,
            configured_relays,
            configured_relay_keys,
            sockets: HashMap::new(),
            missed_ids: LruCache::new(NonZeroUsize::new(MISS_CACHE_IDS_CAP).expect("non-zero")),
            missed_coords: LruCache::new(
                NonZeroUsize::new(MISS_CACHE_COORDS_CAP).expect("non-zero"),
            ),
            missed_profiles: LruCache::new(
                NonZeroUsize::new(MISS_CACHE_PROFILES_CAP).expect("non-zero"),
            ),
            failed_hint_relays: LruCache::new(
                NonZeroUsize::new(FAILED_HINT_RELAYS_CAP).expect("non-zero"),
            ),
        }
    }

    pub(in crate::app::nostr_index) async fn hydrate_for_batch<S: Store>(
        &mut self,
        event_store: &NostrEventStore<S>,
        current_root: Option<&Cid>,
        primary_batch: &[StoredNostrEvent],
    ) -> HydrateReport {
        if primary_batch.is_empty() {
            return HydrateReport::default();
        }
        let started = Instant::now();
        let deadline = started + self.config.timeout;
        let now_secs = unix_now_secs();

        let extracted = extract_referenced_targets(primary_batch, now_secs);
        if extracted.event_ids.is_empty()
            && extracted.coordinates.is_empty()
            && extracted.embedded_events.is_empty()
        {
            return HydrateReport::default();
        }

        let mut report = HydrateReport::default();
        let mut hydrated_by_id: BTreeMap<String, StoredNostrEvent> = BTreeMap::new();

        // 0. Retain verified embedded repost events not already present in the index.
        if !extracted.embedded_events.is_empty() {
            let existing_embedded = match event_store
                .existing_ids(current_root, extracted.embedded_events.keys().cloned())
                .await
            {
                Ok(set) => set,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Reference hydration failed to check existing embedded event IDs"
                    );
                    BTreeSet::new()
                }
            };
            for (id, ev) in extracted.embedded_events {
                if !existing_embedded.contains(&id) {
                    hydrated_by_id.insert(id, ev);
                    report.embedded_recovered += 1;
                }
            }
        }

        // 1. Filter candidate IDs and coordinates against miss cache, cap, and existing index.
        let now_inst = Instant::now();
        let mut candidate_ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (id, hints) in extracted.event_ids {
            if candidate_ids.len() >= self.config.max_targets {
                break;
            }
            if hydrated_by_id.contains_key(&id) {
                continue;
            }
            if let Ok(bytes) = hashtree_core::from_hex(&id) {
                if self
                    .missed_ids
                    .peek(&bytes)
                    .is_some_and(|expiry| *expiry > now_inst)
                {
                    continue;
                }
            }
            candidate_ids.insert(id, hints);
        }

        let remaining_coord_budget = self.config.max_targets.saturating_sub(candidate_ids.len());
        let mut candidate_coords: BTreeMap<AddressCoordinate, Vec<String>> = BTreeMap::new();
        for (coord, hints) in extracted.coordinates {
            if candidate_coords.len() >= remaining_coord_budget {
                break;
            }
            if self
                .missed_coords
                .peek(&coord)
                .is_some_and(|expiry| *expiry > now_inst)
            {
                continue;
            }
            candidate_coords.insert(coord, hints);
        }

        if !candidate_ids.is_empty() {
            match event_store
                .existing_ids(current_root, candidate_ids.keys().cloned())
                .await
            {
                Ok(existing) => {
                    candidate_ids.retain(|id, _| !existing.contains(id));
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Reference hydration failed to check existing by-id links"
                    );
                }
            }
        }

        if !candidate_coords.is_empty() {
            let param_coords: Vec<(String, u32, String)> = candidate_coords
                .keys()
                .filter(|c| c.is_parameterized())
                .map(|c| (c.pubkey.clone(), c.kind, c.d_tag.clone()))
                .collect();
            if !param_coords.is_empty() {
                match event_store
                    .existing_parameterized_replaceable(current_root, param_coords)
                    .await
                {
                    Ok(existing) => {
                        candidate_coords.retain(|coord, _| {
                            !coord.is_parameterized()
                                || !existing.contains(&(
                                    coord.pubkey.clone(),
                                    coord.kind,
                                    coord.d_tag.clone(),
                                ))
                        });
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "Reference hydration failed to check existing parameterized replaceable links"
                        );
                    }
                }
            }

            let rep_slots: Vec<(String, u32)> = candidate_coords
                .keys()
                .filter(|c| !c.is_parameterized())
                .map(|c| (c.pubkey.clone(), c.kind))
                .collect();
            if !rep_slots.is_empty() {
                match event_store
                    .existing_replaceable(current_root, rep_slots)
                    .await
                {
                    Ok(existing) => {
                        candidate_coords.retain(|coord, _| {
                            coord.is_parameterized()
                                || !existing.contains(&(coord.pubkey.clone(), coord.kind))
                        });
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "Reference hydration failed to check existing replaceable links"
                        );
                    }
                }
            }
        }

        report.targets_requested = candidate_ids.len() + candidate_coords.len();

        // 2. Fetch missing targets from configured relays first, then SSRF-safe hint relays.
        let mut found_coords: BTreeMap<AddressCoordinate, StoredNostrEvent> = BTreeMap::new();
        let mut any_relay_completed_eose = false;

        if (!candidate_ids.is_empty() || !candidate_coords.is_empty()) && Instant::now() < deadline
        {
            let wanted_ids: HashSet<String> = candidate_ids.keys().cloned().collect();
            let wanted_coords: HashSet<AddressCoordinate> =
                candidate_coords.keys().cloned().collect();

            if !self.configured_relays.is_empty() {
                let phase1_deadline = deadline.min(
                    Instant::now() + self.config.timeout.mul_f32(0.6).max(Duration::from_secs(1)),
                );
                let (fetched_events, eose_ok) = self
                    .query_configured_relays(&wanted_ids, &wanted_coords, phase1_deadline, now_secs)
                    .await;
                any_relay_completed_eose |= eose_ok;
                for ev in fetched_events {
                    record_fetched_target(
                        ev,
                        &wanted_ids,
                        &wanted_coords,
                        &mut hydrated_by_id,
                        &mut found_coords,
                    );
                }
            }

            let missing_ids: HashSet<String> = candidate_ids
                .keys()
                .filter(|id| !hydrated_by_id.contains_key(*id))
                .cloned()
                .collect();
            let missing_coords: HashSet<AddressCoordinate> = candidate_coords
                .keys()
                .filter(|coord| !found_coords.contains_key(*coord))
                .cloned()
                .collect();

            if (!missing_ids.is_empty() || !missing_coords.is_empty()) && Instant::now() < deadline
            {
                let (hint_events, hint_eose) = self
                    .query_hint_relays(
                        &candidate_ids,
                        &candidate_coords,
                        &missing_ids,
                        &missing_coords,
                        deadline,
                        now_secs,
                    )
                    .await;
                any_relay_completed_eose |= hint_eose;
                for ev in hint_events {
                    record_fetched_target(
                        ev,
                        &missing_ids,
                        &missing_coords,
                        &mut hydrated_by_id,
                        &mut found_coords,
                    );
                }
            }

            for ev in found_coords.values() {
                hydrated_by_id
                    .entry(ev.id.clone())
                    .or_insert_with(|| ev.clone());
            }

            // Record misses in negative cache.
            let miss_ttl = if any_relay_completed_eose {
                MISS_TTL_COMPLETE
            } else {
                MISS_TTL_TRANSIENT
            };
            let expiry = Instant::now() + miss_ttl;
            for id in candidate_ids.keys() {
                if !hydrated_by_id.contains_key(id) {
                    if let Ok(bytes) = hashtree_core::from_hex(id) {
                        self.missed_ids.put(bytes, expiry);
                    }
                }
            }
            for coord in candidate_coords.keys() {
                if !found_coords.contains_key(coord) {
                    self.missed_coords.put(coord.clone(), expiry);
                }
            }
        }

        report.targets_fetched = hydrated_by_id
            .len()
            .saturating_sub(report.embedded_recovered);

        // 3. Fetch missing `kind: 0` profiles for newly hydrated target authors.
        if !hydrated_by_id.is_empty()
            && self.config.max_profiles > 0
            && !self.configured_relays.is_empty()
            && Instant::now() < deadline
        {
            let primary_profile_authors: HashSet<&str> = primary_batch
                .iter()
                .filter(|ev| ev.kind == 0)
                .map(|ev| ev.pubkey.as_str())
                .collect();
            let hydrated_profile_authors: HashSet<&str> = hydrated_by_id
                .values()
                .filter(|ev| ev.kind == 0)
                .map(|ev| ev.pubkey.as_str())
                .collect();

            let now_inst = Instant::now();
            let mut candidate_authors = BTreeSet::new();
            for ev in hydrated_by_id.values() {
                if candidate_authors.len() >= self.config.max_profiles {
                    break;
                }
                if ev.kind == 0
                    || primary_profile_authors.contains(ev.pubkey.as_str())
                    || hydrated_profile_authors.contains(ev.pubkey.as_str())
                {
                    continue;
                }
                if let Ok(bytes) = hashtree_core::from_hex(&ev.pubkey) {
                    if self
                        .missed_profiles
                        .peek(&bytes)
                        .is_some_and(|expiry| *expiry > now_inst)
                    {
                        continue;
                    }
                }
                candidate_authors.insert(ev.pubkey.clone());
            }

            if !candidate_authors.is_empty() {
                match event_store
                    .existing_replaceable(
                        current_root,
                        candidate_authors.iter().map(|pk| (pk.clone(), 0u32)),
                    )
                    .await
                {
                    Ok(existing) => {
                        candidate_authors.retain(|pk| !existing.contains(&(pk.clone(), 0u32)));
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "Reference hydration failed to check existing kind-0 profiles"
                        );
                    }
                }
            }

            if !candidate_authors.is_empty() && Instant::now() < deadline {
                let (profiles, profile_eose) = self
                    .query_profiles_from_configured_relays(&candidate_authors, deadline, now_secs)
                    .await;
                let miss_ttl = if profile_eose {
                    MISS_TTL_COMPLETE
                } else {
                    MISS_TTL_TRANSIENT
                };
                let expiry = Instant::now() + miss_ttl;
                for author in &candidate_authors {
                    if let Some(profile) = profiles.get(author) {
                        if hydrated_by_id
                            .insert(profile.id.clone(), profile.clone())
                            .is_none()
                        {
                            report.profiles_fetched += 1;
                        }
                    } else if let Ok(bytes) = hashtree_core::from_hex(author) {
                        self.missed_profiles.put(bytes, expiry);
                    }
                }
            }
        }

        let primary_ids: HashSet<&str> = primary_batch.iter().map(|ev| ev.id.as_str()).collect();
        report.events = hydrated_by_id
            .into_values()
            .filter(|ev| !primary_ids.contains(ev.id.as_str()))
            .collect();
        report.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        report
    }

    async fn query_configured_relays(
        &mut self,
        wanted_ids: &HashSet<String>,
        wanted_coords: &HashSet<AddressCoordinate>,
        deadline: Instant,
        now_secs: u64,
    ) -> (Vec<StoredNostrEvent>, bool) {
        let mut sockets = std::mem::take(&mut self.sockets);
        let relays = self.configured_relays.clone();
        let id_list: Vec<String> = wanted_ids.iter().cloned().collect();
        let coord_list: Vec<AddressCoordinate> = wanted_coords.iter().cloned().collect();

        let futs = relays.into_iter().map(|relay| {
            let existing_socket = sockets.remove(&relay);
            let id_list = id_list.clone();
            let coord_list = coord_list.clone();
            async move {
                let (events, eose_ok, returned_socket) = fetch_targets_from_relay(
                    &relay,
                    existing_socket,
                    false,
                    &id_list,
                    &coord_list,
                    wanted_ids,
                    wanted_coords,
                    deadline,
                    now_secs,
                )
                .await;
                (relay, events, eose_ok, returned_socket)
            }
        });

        let results = join_all(futs).await;
        let mut all_events = Vec::new();
        let mut any_eose = false;
        for (relay, events, eose_ok, returned_socket) in results {
            any_eose |= eose_ok;
            all_events.extend(events);
            if let Some(sock) = returned_socket {
                self.sockets.insert(relay, sock);
            }
        }
        (all_events, any_eose)
    }

    async fn query_hint_relays(
        &mut self,
        candidate_ids: &BTreeMap<String, Vec<String>>,
        candidate_coords: &BTreeMap<AddressCoordinate, Vec<String>>,
        missing_ids: &HashSet<String>,
        missing_coords: &HashSet<AddressCoordinate>,
        deadline: Instant,
        now_secs: u64,
    ) -> (Vec<StoredNostrEvent>, bool) {
        #[cfg(test)]
        let enforce_public = !self.config.allow_private_hint_relays;
        #[cfg(not(test))]
        let enforce_public = true;

        let now_inst = Instant::now();
        let mut by_hint: HashMap<String, (Vec<String>, Vec<AddressCoordinate>)> = HashMap::new();

        for id in missing_ids {
            if let Some(hints) = candidate_ids.get(id) {
                for raw_hint in hints {
                    let Some(hint) = validate_hint_relay_url(raw_hint, enforce_public) else {
                        continue;
                    };
                    let key = relay_dedup_key(&hint);
                    if self.configured_relay_keys.contains(&key) {
                        continue;
                    }
                    if self
                        .failed_hint_relays
                        .peek(&key)
                        .is_some_and(|expiry| *expiry > now_inst)
                    {
                        continue;
                    }
                    let entry = by_hint.entry(hint).or_default();
                    if !entry.0.contains(id) {
                        entry.0.push(id.clone());
                    }
                }
            }
        }

        for coord in missing_coords {
            if let Some(hints) = candidate_coords.get(coord) {
                for raw_hint in hints {
                    let Some(hint) = validate_hint_relay_url(raw_hint, enforce_public) else {
                        continue;
                    };
                    let key = relay_dedup_key(&hint);
                    if self.configured_relay_keys.contains(&key) {
                        continue;
                    }
                    if self
                        .failed_hint_relays
                        .peek(&key)
                        .is_some_and(|expiry| *expiry > now_inst)
                    {
                        continue;
                    }
                    let entry = by_hint.entry(hint).or_default();
                    if !entry.1.contains(coord) {
                        entry.1.push(coord.clone());
                    }
                }
            }
        }

        if by_hint.is_empty() {
            return (Vec::new(), false);
        }

        let mut ranked: Vec<(String, Vec<String>, Vec<AddressCoordinate>)> = by_hint
            .into_iter()
            .map(|(url, (ids, coords))| (url, ids, coords))
            .collect();
        ranked.sort_by(|a, b| {
            (b.1.len() + b.2.len())
                .cmp(&(a.1.len() + a.2.len()))
                .then_with(|| a.0.cmp(&b.0))
        });
        ranked.truncate(MAX_HINT_RELAYS_PER_PASS);

        let futs = ranked.into_iter().map(|(relay, ids, coords)| async move {
            let wanted_id_set: HashSet<String> = ids.iter().cloned().collect();
            let wanted_coord_set: HashSet<AddressCoordinate> = coords.iter().cloned().collect();
            let (events, eose_ok, sock) = fetch_targets_from_relay(
                &relay,
                None,
                enforce_public,
                &ids,
                &coords,
                &wanted_id_set,
                &wanted_coord_set,
                deadline,
                now_secs,
            )
            .await;
            if let Some(mut s) = sock {
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, s.close(None)).await;
            }
            (relay, events, eose_ok)
        });

        let results = join_all(futs).await;
        let mut all_events = Vec::new();
        let mut any_eose = false;
        let cooldown_until = Instant::now() + FAILED_HINT_RELAY_COOLDOWN;
        for (relay, events, eose_ok) in results {
            if eose_ok {
                any_eose = true;
            } else {
                self.failed_hint_relays
                    .put(relay_dedup_key(&relay), cooldown_until);
            }
            all_events.extend(events);
        }
        (all_events, any_eose)
    }

    async fn query_profiles_from_configured_relays(
        &mut self,
        authors: &BTreeSet<String>,
        deadline: Instant,
        now_secs: u64,
    ) -> (BTreeMap<String, StoredNostrEvent>, bool) {
        let mut sockets = std::mem::take(&mut self.sockets);
        let relays = self.configured_relays.clone();
        let author_list: Vec<String> = authors.iter().cloned().collect();

        let futs = relays.into_iter().map(|relay| {
            let existing_socket = sockets.remove(&relay);
            let author_list = author_list.clone();
            async move {
                let (events, eose_ok, returned_socket) = fetch_profiles_from_relay(
                    &relay,
                    existing_socket,
                    &author_list,
                    authors,
                    deadline,
                    now_secs,
                )
                .await;
                (relay, events, eose_ok, returned_socket)
            }
        });

        let results = join_all(futs).await;
        let mut latest_by_author: BTreeMap<String, StoredNostrEvent> = BTreeMap::new();
        let mut any_eose = false;
        for (relay, events, eose_ok, returned_socket) in results {
            any_eose |= eose_ok;
            for ev in events {
                match latest_by_author.get(&ev.pubkey) {
                    Some(prev)
                        if compare_nostr_replaceable_events(&ev, prev)
                            != std::cmp::Ordering::Greater => {}
                    _ => {
                        latest_by_author.insert(ev.pubkey.clone(), ev);
                    }
                }
            }
            if let Some(sock) = returned_socket {
                self.sockets.insert(relay, sock);
            }
        }
        (latest_by_author, any_eose)
    }

    pub(in crate::app::nostr_index) async fn shutdown(mut self) {
        let sockets = std::mem::take(&mut self.sockets);
        for (_, mut sock) in sockets {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, sock.close(None)).await;
        }
    }
}

/// Extract depth-1 referenced targets (quoted posts, reply parents, repost targets,
/// and embedded repost JSON events) from admitted primary events.
pub(super) fn extract_referenced_targets(
    events: &[StoredNostrEvent],
    now_secs: u64,
) -> ExtractedReferences {
    let mut out = ExtractedReferences::default();
    let batch_ids: HashSet<&str> = events.iter().map(|ev| ev.id.as_str()).collect();
    let batch_coords: HashSet<AddressCoordinate> =
        events.iter().filter_map(event_coordinate).collect();

    for event in events {
        if is_non_reference_kind(event.kind) {
            continue;
        }
        let mut refs_added = 0usize;

        // 1. Explicit quote `q` tags (NIP-18): event ID or addressable coordinate.
        for tag in &event.tags {
            if refs_added >= MAX_REFS_PER_EVENT {
                break;
            }
            if tag.first().map(String::as_str) != Some("q") {
                continue;
            }
            let Some(val) = tag.get(1) else {
                continue;
            };
            let hint = tag.get(2).and_then(|s| parse_raw_relay_hint(s));
            if let Some(id) = normalize_hex64(val) {
                if id != event.id && !batch_ids.contains(id.as_str()) {
                    add_id_target(&mut out.event_ids, id, hint);
                    refs_added += 1;
                }
            } else if let Some(coord) = AddressCoordinate::parse(val) {
                if !batch_coords.contains(&coord) {
                    add_coord_target(&mut out.coordinates, coord, hint);
                    refs_added += 1;
                }
            }
        }

        // 2. Inline NIP-19 / NIP-21 `note1`, `nevent1`, `naddr1` references in content.
        if refs_added < MAX_REFS_PER_EVENT && !event.content.is_empty() {
            extract_content_nip19_refs(event, &batch_ids, &batch_coords, &mut out, &mut refs_added);
        }

        // 3. Repost targets (`e` / `a` tags + embedded repost JSON) for kinds 6 and 16.
        if matches!(event.kind, 6 | 16) && refs_added < MAX_REFS_PER_EVENT {
            let mut repost_e_ids: Vec<(String, Option<String>)> = Vec::new();
            for tag in &event.tags {
                let name = tag.first().map(String::as_str);
                let Some(val) = tag.get(1) else {
                    continue;
                };
                let hint = tag.get(2).and_then(|s| parse_raw_relay_hint(s));
                if name == Some("e") && repost_e_ids.len() < 4 {
                    if let Some(id) = normalize_hex64(val) {
                        if id != event.id {
                            repost_e_ids.push((id, hint));
                        }
                    }
                } else if name == Some("a") && refs_added < MAX_REFS_PER_EVENT {
                    if let Some(coord) = AddressCoordinate::parse(val) {
                        if !batch_coords.contains(&coord) {
                            add_coord_target(&mut out.coordinates, coord, hint);
                            refs_added += 1;
                        }
                    }
                }
            }

            let mut recovered_id: Option<String> = None;
            let trimmed = event.content.trim();
            if trimmed.starts_with('{') && trimmed.len() <= MAX_HYDRATED_EVENT_JSON_BYTES {
                if let Ok(parsed) = serde_json::from_str::<Event>(trimmed) {
                    let stored = stored_event_from_nostr_sdk_event(&parsed);
                    let matches_tag = repost_e_ids.is_empty()
                        || repost_e_ids.iter().any(|(id, _)| id == &stored.id);
                    if stored.id != event.id
                        && matches_tag
                        && !batch_ids.contains(stored.id.as_str())
                        && admit_hydrated_event(&stored, now_secs)
                    {
                        recovered_id = Some(stored.id.clone());
                        out.embedded_events.insert(stored.id.clone(), stored);
                    }
                }
            }

            for (id, hint) in repost_e_ids {
                if refs_added >= MAX_REFS_PER_EVENT {
                    break;
                }
                if recovered_id.as_deref() == Some(id.as_str()) || batch_ids.contains(id.as_str()) {
                    continue;
                }
                add_id_target(&mut out.event_ids, id, hint);
                refs_added += 1;
            }
        }

        // 4. Reply parents (`e`/`E` and `a`/`A` tags) for kinds 1 and 1111.
        if matches!(event.kind, 1 | 1111) && refs_added < MAX_REFS_PER_EVENT {
            extract_reply_targets(event, &batch_ids, &batch_coords, &mut out, &mut refs_added);
        }
    }

    // Prune any event ID already satisfied by a verified embedded repost event.
    for embedded_id in out.embedded_events.keys() {
        out.event_ids.remove(embedded_id);
    }
    for embedded in out.embedded_events.values() {
        if let Some(coord) = event_coordinate(embedded) {
            out.coordinates.remove(&coord);
        }
    }

    out
}

fn is_non_reference_kind(kind: u32) -> bool {
    matches!(
        kind,
        0 | 3 | 5 | 7 | 9_734 | 9_735 | HASHTREE_ROOT_KIND | LEGACY_ROOT_KIND
    ) || (10_000..30_000).contains(&kind)
}

fn extract_content_nip19_refs(
    event: &StoredNostrEvent,
    batch_ids: &HashSet<&str>,
    batch_coords: &HashSet<AddressCoordinate>,
    out: &mut ExtractedReferences,
    refs_added: &mut usize,
) {
    let scan = truncate_utf8(&event.content, MAX_CONTENT_SCAN_BYTES);
    let bytes = scan.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() && *refs_added < MAX_REFS_PER_EVENT {
        let matched_prefix = match_bech32_prefix(&bytes[idx..]);
        let Some(prefix_len) = matched_prefix else {
            idx += 1;
            continue;
        };

        // Ensure valid boundary: start of string, non-alphanumeric, or immediately after "nostr:".
        let valid_boundary = if idx == 0 {
            true
        } else {
            let prev = bytes[idx - 1];
            !prev.is_ascii_alphanumeric()
        };
        if !valid_boundary {
            idx += prefix_len;
            continue;
        }

        let mut end = idx + prefix_len;
        while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
            end += 1;
        }
        let token = &scan[idx..end];
        idx = end;

        if token.len() < 32 || token.len() > 2_048 {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        let Ok(nip19) = Nip19::from_bech32(&lower) else {
            continue;
        };
        match nip19 {
            Nip19::EventId(event_id) => {
                let id = event_id.to_hex();
                if id != event.id && !batch_ids.contains(id.as_str()) {
                    add_id_target(&mut out.event_ids, id, None);
                    *refs_added += 1;
                }
            }
            Nip19::Event(nevent) => {
                let id = nevent.event_id.to_hex();
                if id != event.id && !batch_ids.contains(id.as_str()) {
                    let hints: Vec<String> = nevent
                        .relays
                        .iter()
                        .filter_map(|r| parse_raw_relay_hint(r.as_str()))
                        .collect();
                    add_id_target_hints(&mut out.event_ids, id, hints);
                    *refs_added += 1;
                }
            }
            Nip19::Coordinate(ncoord) => {
                let kind = u32::from(ncoord.coordinate.kind.as_u16());
                let pubkey = ncoord.coordinate.public_key.to_hex();
                let d_tag = ncoord.coordinate.identifier;
                if d_tag.len() <= MAX_D_TAG_BYTES
                    && (is_parameterized_replaceable_kind(kind) || is_replaceable_kind(kind))
                    && kind != HASHTREE_ROOT_KIND
                    && kind != LEGACY_ROOT_KIND
                {
                    let coord = AddressCoordinate {
                        kind,
                        pubkey,
                        d_tag,
                    };
                    if !batch_coords.contains(&coord) {
                        let hints: Vec<String> = ncoord
                            .relays
                            .iter()
                            .filter_map(|r| parse_raw_relay_hint(r.as_str()))
                            .collect();
                        add_coord_target_hints(&mut out.coordinates, coord, hints);
                        *refs_added += 1;
                    }
                }
            }
            _ => {}
        }
    }
}

fn match_bech32_prefix(b: &[u8]) -> Option<usize> {
    if b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"nevent1") {
        Some(7)
    } else if b.len() >= 6 && b[..6].eq_ignore_ascii_case(b"naddr1") {
        Some(6)
    } else if b.len() >= 5 && b[..5].eq_ignore_ascii_case(b"note1") {
        Some(5)
    } else {
        None
    }
}

fn extract_reply_targets(
    event: &StoredNostrEvent,
    batch_ids: &HashSet<&str>,
    batch_coords: &HashSet<AddressCoordinate>,
    out: &mut ExtractedReferences,
    refs_added: &mut usize,
) {
    let is_nip22 = event.kind == 1111;
    let mut marked_e: Vec<(String, Option<String>)> = Vec::new();
    let mut positional_e: Vec<(String, Option<String>)> = Vec::new();
    let mut saw_any_marker = false;

    for tag in &event.tags {
        let Some(name) = tag.first().map(String::as_str) else {
            continue;
        };
        let Some(val) = tag.get(1) else {
            continue;
        };
        let hint = tag.get(2).and_then(|s| parse_raw_relay_hint(s));
        let marker = tag.get(3).map(String::as_str);

        if name == "e" || (is_nip22 && name == "E") {
            let Some(id) = normalize_hex64(val) else {
                continue;
            };
            if id == event.id {
                continue;
            }
            if is_nip22 {
                marked_e.push((id, hint));
            } else if let Some(m) = marker.filter(|m| !m.is_empty()) {
                saw_any_marker = true;
                if matches!(m, "root" | "reply") {
                    marked_e.push((id, hint));
                }
            } else {
                positional_e.push((id, hint));
            }
        } else if name == "a" || (is_nip22 && name == "A") {
            let include = is_nip22 || matches!(marker, Some("root" | "reply"));
            if include && *refs_added < MAX_REFS_PER_EVENT {
                if let Some(coord) = AddressCoordinate::parse(val) {
                    if !batch_coords.contains(&coord) {
                        add_coord_target(&mut out.coordinates, coord, hint);
                        *refs_added += 1;
                    }
                }
            }
        }
    }

    let selected_e: Vec<(String, Option<String>)> = if is_nip22 || saw_any_marker {
        marked_e.into_iter().take(4).collect()
    } else if positional_e.len() <= 2 {
        positional_e
    } else {
        // Legacy positional NIP-10: first is root, last is direct parent.
        let first = positional_e[0].clone();
        let last = positional_e[positional_e.len() - 1].clone();
        vec![first, last]
    };

    for (id, hint) in selected_e {
        if *refs_added >= MAX_REFS_PER_EVENT {
            break;
        }
        if !batch_ids.contains(id.as_str()) {
            add_id_target(&mut out.event_ids, id, hint);
            *refs_added += 1;
        }
    }
}

fn add_id_target(map: &mut BTreeMap<String, Vec<String>>, id: String, hint: Option<String>) {
    let hints = map.entry(id).or_default();
    if let Some(h) = hint {
        push_unique_hint(hints, h);
    }
}

fn add_id_target_hints(
    map: &mut BTreeMap<String, Vec<String>>,
    id: String,
    new_hints: Vec<String>,
) {
    let hints = map.entry(id).or_default();
    for h in new_hints {
        push_unique_hint(hints, h);
    }
}

fn add_coord_target(
    map: &mut BTreeMap<AddressCoordinate, Vec<String>>,
    coord: AddressCoordinate,
    hint: Option<String>,
) {
    let hints = map.entry(coord).or_default();
    if let Some(h) = hint {
        push_unique_hint(hints, h);
    }
}

fn add_coord_target_hints(
    map: &mut BTreeMap<AddressCoordinate, Vec<String>>,
    coord: AddressCoordinate,
    new_hints: Vec<String>,
) {
    let hints = map.entry(coord).or_default();
    for h in new_hints {
        push_unique_hint(hints, h);
    }
}

fn push_unique_hint(hints: &mut Vec<String>, hint: String) {
    if hints.len() >= MAX_HINTS_PER_TARGET {
        return;
    }
    let key = relay_dedup_key(&hint);
    if !hints
        .iter()
        .any(|existing| relay_dedup_key(existing) == key)
    {
        hints.push(hint);
    }
}

fn parse_raw_relay_hint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "ws" | "wss")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn validate_hint_relay_url(raw: &str, enforce_public: bool) -> Option<String> {
    if enforce_public {
        normalize_relay_url(raw)
    } else {
        parse_raw_relay_hint(raw)
    }
}

fn relay_dedup_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn normalize_hex64(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn event_d_tag(event: &StoredNostrEvent) -> String {
    event
        .tags
        .iter()
        .find_map(|tag| {
            if tag.first().map(String::as_str) == Some("d") {
                tag.get(1).cloned()
            } else {
                None
            }
        })
        .unwrap_or_default()
}

fn event_coordinate(event: &StoredNostrEvent) -> Option<AddressCoordinate> {
    if is_parameterized_replaceable_kind(event.kind) {
        Some(AddressCoordinate {
            kind: event.kind,
            pubkey: event.pubkey.clone(),
            d_tag: event_d_tag(event),
        })
    } else if is_replaceable_kind(event.kind) {
        Some(AddressCoordinate {
            kind: event.kind,
            pubkey: event.pubkey.clone(),
            d_tag: String::new(),
        })
    } else {
        None
    }
}

fn admit_hydrated_event(event: &StoredNostrEvent, now_secs: u64) -> bool {
    if event.created_at > now_secs.saturating_add(MAX_FUTURE_SKEW_SECS) {
        return false;
    }
    if !is_durable_public_event(event) {
        return false;
    }
    let Ok(verified) = VerifiedStoredNostrEvent::try_from(event.clone()) else {
        return false;
    };
    verified.as_stored() == event
}

fn record_fetched_target(
    ev: StoredNostrEvent,
    wanted_ids: &HashSet<String>,
    wanted_coords: &HashSet<AddressCoordinate>,
    hydrated_by_id: &mut BTreeMap<String, StoredNostrEvent>,
    found_coords: &mut BTreeMap<AddressCoordinate, StoredNostrEvent>,
) {
    if wanted_ids.contains(&ev.id) {
        hydrated_by_id
            .entry(ev.id.clone())
            .or_insert_with(|| ev.clone());
    }
    if let Some(coord) = event_coordinate(&ev) {
        if wanted_coords.contains(&coord) {
            match found_coords.get(&coord) {
                Some(prev)
                    if compare_nostr_replaceable_events(&ev, prev)
                        != std::cmp::Ordering::Greater => {}
                _ => {
                    found_coords.insert(coord, ev);
                }
            }
        }
    }
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(MAX_HYDRATED_EVENT_JSON_BYTES + 4096),
        max_frame_size: Some(MAX_HYDRATED_EVENT_JSON_BYTES + 4096),
        ..Default::default()
    }
}

async fn connect_relay_socket(
    relay_url: &str,
    connect_timeout: Duration,
    enforce_public: bool,
) -> Result<RelaySocket> {
    let target = if enforce_public {
        normalize_relay_url(relay_url)
            .ok_or_else(|| anyhow!("hydrate relay URL rejected as non-public: {relay_url}"))?
    } else {
        relay_url.to_owned()
    };

    let parsed = reqwest::Url::parse(&target).context("parse hydrate relay URL")?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("hydrate relay URL missing host"))?;
    let default_port = if parsed.scheme() == "wss" { 443 } else { 80 };
    let port = parsed.port().unwrap_or(default_port);

    let deadline = tokio::time::Instant::now() + connect_timeout;
    let addrs: Vec<_> = tokio::time::timeout_at(
        deadline,
        tokio::net::lookup_host((host.trim_matches(|c| c == '[' || c == ']'), port)),
    )
    .await
    .map_err(|_| anyhow!("hydrate relay DNS lookup timed out"))?
    .context("hydrate relay DNS lookup failed")?
    .collect();

    ensure!(!addrs.is_empty(), "hydrate relay DNS returned no addresses");
    if enforce_public && addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
        bail!("hydrate relay resolved to non-public IP");
    }

    let mut last_err = None;
    let mut connected_tcp = None;
    for addr in addrs {
        match tokio::time::timeout_at(deadline, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                connected_tcp = Some(stream);
                break;
            }
            Ok(Err(err)) => last_err = Some(anyhow!("TCP connect failed: {err}")),
            Err(_) => bail!("hydrate relay TCP connect timed out"),
        }
    }
    let tcp = connected_tcp
        .ok_or_else(|| last_err.unwrap_or_else(|| anyhow!("hydrate relay connect failed")))?;
    let _ = tcp.set_nodelay(true);

    let (socket, _) = tokio::time::timeout_at(
        deadline,
        client_async_tls_with_config(target.as_str(), tcp, Some(ws_config()), None),
    )
    .await
    .map_err(|_| anyhow!("hydrate relay WebSocket/TLS handshake timed out"))?
    .context("hydrate relay WebSocket/TLS handshake failed")?;

    Ok(socket)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_targets_from_relay(
    relay_url: &str,
    existing_socket: Option<RelaySocket>,
    enforce_public: bool,
    ids: &[String],
    coords: &[AddressCoordinate],
    wanted_ids: &HashSet<String>,
    wanted_coords: &HashSet<AddressCoordinate>,
    deadline: Instant,
    now_secs: u64,
) -> (Vec<StoredNostrEvent>, bool, Option<RelaySocket>) {
    let had_cached_socket = existing_socket.is_some();
    let (events, eose_ok, returned_socket) = fetch_targets_on_socket(
        relay_url,
        existing_socket,
        enforce_public,
        ids,
        coords,
        wanted_ids,
        wanted_coords,
        deadline,
        now_secs,
    )
    .await;
    if had_cached_socket
        && !eose_ok
        && events.is_empty()
        && returned_socket.is_none()
        && Instant::now() < deadline
    {
        // Reconnect once if an idle cached socket was dropped by the relay.
        return fetch_targets_on_socket(
            relay_url,
            None,
            enforce_public,
            ids,
            coords,
            wanted_ids,
            wanted_coords,
            deadline,
            now_secs,
        )
        .await;
    }
    (events, eose_ok, returned_socket)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_targets_on_socket(
    relay_url: &str,
    existing_socket: Option<RelaySocket>,
    enforce_public: bool,
    ids: &[String],
    coords: &[AddressCoordinate],
    wanted_ids: &HashSet<String>,
    wanted_coords: &HashSet<AddressCoordinate>,
    deadline: Instant,
    now_secs: u64,
) -> (Vec<StoredNostrEvent>, bool, Option<RelaySocket>) {
    let mut socket = match existing_socket {
        Some(s) => s,
        None => {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return (Vec::new(), false, None);
            };
            match connect_relay_socket(relay_url, remaining.min(CONNECT_TIMEOUT), enforce_public)
                .await
            {
                Ok(s) => s,
                Err(err) => {
                    tracing::debug!(relay = relay_url, error = %err, "Hydrate relay connect failed");
                    return (Vec::new(), false, None);
                }
            }
        }
    };

    let mut collected = Vec::new();
    let mut all_eose = true;
    let mut socket_healthy = true;
    let mut req_idx = 0usize;

    // Fetch requested event IDs in bounded chunks.
    for chunk in ids.chunks(ID_FETCH_CHUNK_SIZE) {
        if Instant::now() >= deadline {
            all_eose = false;
            break;
        }
        let filters = vec![serde_json::json!({
            "ids": chunk,
            "limit": chunk.len(),
        })];
        let sub_id = format!("htree-hyd-id-{}-{req_idx}", uuid::Uuid::new_v4().simple());
        req_idx += 1;
        match run_hydrate_req(
            &mut socket,
            &sub_id,
            &filters,
            chunk.len().saturating_mul(2),
            deadline,
            |ev| wanted_ids.contains(&ev.id) && admit_hydrated_event(ev, now_secs),
        )
        .await
        {
            Ok(events) => collected.extend(events),
            Err(err) => {
                tracing::debug!(relay = relay_url, error = %err, "Hydrate ID REQ failed");
                all_eose = false;
                socket_healthy = false;
                break;
            }
        }
    }

    // Fetch requested coordinates in bounded multi-filter REQs.
    if socket_healthy {
        for chunk in coords.chunks(COORD_FILTERS_PER_REQ) {
            if Instant::now() >= deadline {
                all_eose = false;
                break;
            }
            let filters: Vec<serde_json::Value> = chunk
                .iter()
                .map(|coord| {
                    if coord.is_parameterized() {
                        serde_json::json!({
                            "kinds": [coord.kind],
                            "authors": [coord.pubkey],
                            "#d": [coord.d_tag],
                            "limit": 1,
                        })
                    } else {
                        serde_json::json!({
                            "kinds": [coord.kind],
                            "authors": [coord.pubkey],
                            "limit": 1,
                        })
                    }
                })
                .collect();
            let sub_id = format!("htree-hyd-co-{}-{req_idx}", uuid::Uuid::new_v4().simple());
            req_idx += 1;
            match run_hydrate_req(
                &mut socket,
                &sub_id,
                &filters,
                chunk.len().saturating_mul(4),
                deadline,
                |ev| {
                    event_coordinate(ev).is_some_and(|c| wanted_coords.contains(&c))
                        && admit_hydrated_event(ev, now_secs)
                },
            )
            .await
            {
                Ok(events) => collected.extend(events),
                Err(err) => {
                    tracing::debug!(relay = relay_url, error = %err, "Hydrate coord REQ failed");
                    all_eose = false;
                    socket_healthy = false;
                    break;
                }
            }
        }
    }

    let returned_socket = if socket_healthy { Some(socket) } else { None };
    (collected, all_eose, returned_socket)
}

async fn fetch_profiles_from_relay(
    relay_url: &str,
    existing_socket: Option<RelaySocket>,
    authors: &[String],
    wanted_authors: &BTreeSet<String>,
    deadline: Instant,
    now_secs: u64,
) -> (Vec<StoredNostrEvent>, bool, Option<RelaySocket>) {
    let had_cached_socket = existing_socket.is_some();
    let (events, eose_ok, returned_socket) = fetch_profiles_on_socket(
        relay_url,
        existing_socket,
        authors,
        wanted_authors,
        deadline,
        now_secs,
    )
    .await;
    if had_cached_socket
        && !eose_ok
        && events.is_empty()
        && returned_socket.is_none()
        && Instant::now() < deadline
    {
        return fetch_profiles_on_socket(
            relay_url,
            None,
            authors,
            wanted_authors,
            deadline,
            now_secs,
        )
        .await;
    }
    (events, eose_ok, returned_socket)
}

async fn fetch_profiles_on_socket(
    relay_url: &str,
    existing_socket: Option<RelaySocket>,
    authors: &[String],
    wanted_authors: &BTreeSet<String>,
    deadline: Instant,
    now_secs: u64,
) -> (Vec<StoredNostrEvent>, bool, Option<RelaySocket>) {
    let mut socket = match existing_socket {
        Some(s) => s,
        None => {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return (Vec::new(), false, None);
            };
            match connect_relay_socket(relay_url, remaining.min(CONNECT_TIMEOUT), false).await {
                Ok(s) => s,
                Err(_) => return (Vec::new(), false, None),
            }
        }
    };

    let mut collected = Vec::new();
    let mut all_eose = true;
    let mut socket_healthy = true;

    for (idx, chunk) in authors.chunks(PROFILE_AUTHORS_CHUNK_SIZE).enumerate() {
        if Instant::now() >= deadline {
            all_eose = false;
            break;
        }
        let filters = vec![serde_json::json!({
            "authors": chunk,
            "kinds": [0],
            "limit": chunk.len().saturating_mul(2),
        })];
        let sub_id = format!("htree-hyd-p0-{}-{idx}", uuid::Uuid::new_v4().simple());
        match run_hydrate_req(
            &mut socket,
            &sub_id,
            &filters,
            chunk.len().saturating_mul(4),
            deadline,
            |ev| {
                ev.kind == 0
                    && wanted_authors.contains(&ev.pubkey)
                    && admit_hydrated_event(ev, now_secs)
            },
        )
        .await
        {
            Ok(events) => collected.extend(events),
            Err(_) => {
                all_eose = false;
                socket_healthy = false;
                break;
            }
        }
    }

    let returned_socket = if socket_healthy { Some(socket) } else { None };
    (collected, all_eose, returned_socket)
}

async fn run_hydrate_req<F>(
    socket: &mut RelaySocket,
    sub_id: &str,
    filters: &[serde_json::Value],
    max_events: usize,
    deadline: Instant,
    accept: F,
) -> Result<Vec<StoredNostrEvent>>
where
    F: Fn(&StoredNostrEvent) -> bool,
{
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        bail!("hydrate REQ deadline reached");
    };
    let mut req = Vec::with_capacity(2 + filters.len());
    req.push(serde_json::Value::String("REQ".to_owned()));
    req.push(serde_json::Value::String(sub_id.to_owned()));
    req.extend(filters.iter().cloned());
    let req_text = serde_json::Value::Array(req).to_string();

    tokio::time::timeout(remaining, socket.send(Message::Text(req_text.into())))
        .await
        .map_err(|_| anyhow!("hydrate REQ send timed out"))?
        .context("send hydrate REQ")?;

    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    let max_events = max_events.max(1);
    let mut closed_or_eose = false;

    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let next = match tokio::time::timeout(remaining, socket.next()).await {
            Ok(Some(Ok(msg))) => msg,
            Ok(Some(Err(err))) => return Err(err).context("read hydrate relay frame"),
            Ok(None) => bail!("hydrate relay closed connection"),
            Err(_) => break,
        };
        match next {
            Message::Text(text) => {
                if text.len() > MAX_HYDRATED_EVENT_JSON_BYTES + 4096 {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let Some(arr) = val.as_array() else {
                    continue;
                };
                let kind_str = arr.first().and_then(|v| v.as_str());
                let msg_sub = arr.get(1).and_then(|v| v.as_str());
                if msg_sub != Some(sub_id) {
                    continue;
                }
                match kind_str {
                    Some("EVENT") => {
                        let Some(ev_val) = arr.get(2) else {
                            continue;
                        };
                        if let Ok(parsed) = serde_json::from_value::<Event>(ev_val.clone()) {
                            let stored = stored_event_from_nostr_sdk_event(&parsed);
                            if seen_ids.contains(&stored.id) {
                                continue;
                            }
                            if accept(&stored) {
                                seen_ids.insert(stored.id.clone());
                                out.push(stored);
                                if out.len() >= max_events {
                                    break;
                                }
                            }
                        }
                    }
                    Some("EOSE") => {
                        closed_or_eose = true;
                        break;
                    }
                    Some("CLOSED") => {
                        closed_or_eose = true;
                        break;
                    }
                    _ => {}
                }
            }
            Message::Ping(payload) => {
                let _ =
                    tokio::time::timeout(CLOSE_TIMEOUT, socket.send(Message::Pong(payload))).await;
            }
            Message::Close(_) => bail!("hydrate relay sent WebSocket close"),
            _ => {}
        }
    }

    let close_msg = serde_json::json!(["CLOSE", sub_id]).to_string();
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, socket.send(Message::Text(close_msg.into()))).await;

    if !closed_or_eose && out.len() < max_events {
        bail!("hydrate REQ timed out before EOSE");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::MemoryStore;
    use nostr::nips::nip01::Coordinate;
    use nostr::nips::nip19::{Nip19Coordinate, Nip19Event};
    use nostr::{EventBuilder, Keys, Kind, RelayUrl, Tag, Timestamp, ToBech32};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    struct HydrateTestRelay {
        url: String,
        req_count: Arc<AtomicUsize>,
        conn_count: Arc<AtomicUsize>,
        inject_unsolicited: Arc<Mutex<Option<Event>>>,
        shutdown: tokio::sync::broadcast::Sender<()>,
    }

    impl HydrateTestRelay {
        async fn start(initial: Vec<Event>) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind hydrate test relay");
            let port = listener.local_addr().unwrap().port();
            let events = Arc::new(Mutex::new(initial));
            let req_count = Arc::new(AtomicUsize::new(0));
            let conn_count = Arc::new(AtomicUsize::new(0));
            let inject_unsolicited = Arc::new(Mutex::new(None::<Event>));
            let (shutdown, _) = tokio::sync::broadcast::channel::<()>(1);

            let events_t = Arc::clone(&events);
            let req_t = Arc::clone(&req_count);
            let conn_t = Arc::clone(&conn_count);
            let unsolicited_t = Arc::clone(&inject_unsolicited);
            let mut shutdown_rx = shutdown.subscribe();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = shutdown_rx.recv() => break,
                        res = listener.accept() => {
                            let Ok((stream, _)) = res else { break; };
                            conn_t.fetch_add(1, Ordering::SeqCst);
                            let events_c = Arc::clone(&events_t);
                            let req_c = Arc::clone(&req_t);
                            let unsolicited_c = Arc::clone(&unsolicited_t);
                            tokio::spawn(async move {
                                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                                    return;
                                };
                                while let Some(Ok(msg)) = ws.next().await {
                                    let Message::Text(text) = msg else { continue; };
                                    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&text) else {
                                        continue;
                                    };
                                    if arr.first().and_then(|v| v.as_str()) != Some("REQ") {
                                        continue;
                                    }
                                    let Some(sub_id) = arr.get(1).and_then(|v| v.as_str()) else {
                                        continue;
                                    };
                                    req_c.fetch_add(1, Ordering::SeqCst);
                                    let filters = &arr[2..];
                                    let snapshot = events_c.lock().unwrap().clone();
                                    for ev in snapshot {
                                        if filters.iter().any(|f| hydrate_filter_matches(&ev, f)) {
                                            let frame = serde_json::json!(["EVENT", sub_id, &ev]).to_string();
                                            if ws.send(Message::Text(frame.into())).await.is_err() {
                                                return;
                                            }
                                        }
                                    }
                                    let extra = unsolicited_c.lock().unwrap().clone();
                                    if let Some(extra) = extra {
                                        let frame = serde_json::json!(["EVENT", sub_id, &extra]).to_string();
                                        if ws.send(Message::Text(frame.into())).await.is_err() {
                                            return;
                                        }
                                    }
                                    let eose = serde_json::json!(["EOSE", sub_id]).to_string();
                                    if ws.send(Message::Text(eose.into())).await.is_err() {
                                        return;
                                    }
                                }
                            });
                        }
                    }
                }
            });

            Self {
                url: format!("ws://127.0.0.1:{port}"),
                req_count,
                conn_count,
                inject_unsolicited,
                shutdown,
            }
        }
    }

    impl Drop for HydrateTestRelay {
        fn drop(&mut self) {
            let _ = self.shutdown.send(());
        }
    }

    fn hydrate_filter_matches(event: &Event, filter: &serde_json::Value) -> bool {
        if let Some(ids) = filter.get("ids").and_then(|v| v.as_array()) {
            let id_hex = event.id.to_hex();
            if !ids.iter().any(|v| v.as_str() == Some(id_hex.as_str())) {
                return false;
            }
        }
        if let Some(authors) = filter.get("authors").and_then(|v| v.as_array()) {
            let pk_hex = event.pubkey.to_hex();
            if !authors.iter().any(|v| v.as_str() == Some(pk_hex.as_str())) {
                return false;
            }
        }
        if let Some(kinds) = filter.get("kinds").and_then(|v| v.as_array()) {
            let k = u64::from(event.kind.as_u16());
            if !kinds.iter().any(|v| v.as_u64() == Some(k)) {
                return false;
            }
        }
        if let Some(d_vals) = filter.get("#d").and_then(|v| v.as_array()) {
            let matched = event.tags.iter().any(|tag| {
                let s = tag.as_slice();
                s.first().map(String::as_str) == Some("d")
                    && s.get(1).is_some_and(|val| {
                        d_vals
                            .iter()
                            .any(|want| want.as_str() == Some(val.as_str()))
                    })
            });
            if !matched {
                return false;
            }
        }
        true
    }

    fn sign_event(
        keys: &Keys,
        kind: Kind,
        content: &str,
        tags: Vec<Tag>,
        created_at: u64,
    ) -> Event {
        EventBuilder::new(kind, content)
            .tags(tags)
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(keys)
            .expect("sign test event")
    }

    #[test]
    fn extract_handles_q_tags_nip19_utf8_replies_and_embedded_reposts() {
        let now = unix_now_secs();
        let alice = Keys::generate();
        let bob = Keys::generate();

        let target_q = sign_event(&bob, Kind::TextNote, "quoted via q", vec![], now - 100);
        let target_nevent = sign_event(&bob, Kind::TextNote, "quoted via nevent", vec![], now - 90);
        let target_note = sign_event(&bob, Kind::TextNote, "quoted via note", vec![], now - 80);
        let target_article = sign_event(
            &bob,
            Kind::Custom(30_023),
            "article body",
            vec![Tag::identifier("my:slug")],
            now - 70,
        );
        let reply_root = sign_event(&bob, Kind::TextNote, "thread root", vec![], now - 60);
        let reply_parent = sign_event(&bob, Kind::TextNote, "direct parent", vec![], now - 50);
        let reposted = sign_event(&bob, Kind::TextNote, "reposted note", vec![], now - 40);

        let nevent_str = Nip19Event::new(target_nevent.id)
            .relays([RelayUrl::parse("wss://hint-nevent.example").unwrap()])
            .to_bech32()
            .unwrap();
        let note_str = target_note.id.to_bech32().unwrap();
        let naddr_str = Nip19Coordinate::new(
            Coordinate::new(Kind::Custom(30_023), bob.public_key()).identifier("my:slug"),
            [RelayUrl::parse("wss://hint-naddr.example").unwrap()],
        )
        .to_bech32()
        .unwrap();

        let quoting_note = sign_event(
            &alice,
            Kind::TextNote,
            &format!("🔥 check nostr:{nevent_str} and “{note_str}” plus nostr:{naddr_str}!"),
            vec![
                Tag::parse([
                    "q",
                    &target_q.id.to_hex(),
                    "wss://hint-q.example",
                    &bob.public_key().to_hex(),
                ])
                .unwrap(),
                Tag::parse(["e", &reply_root.id.to_hex(), "", "root"]).unwrap(),
                Tag::parse(["e", &reply_parent.id.to_hex(), "", "reply"]).unwrap(),
            ],
            now - 10,
        );
        let repost_with_embedded = sign_event(
            &alice,
            Kind::Repost,
            &serde_json::to_string(&reposted).unwrap(),
            vec![Tag::parse(["e", &reposted.id.to_hex()]).unwrap()],
            now - 5,
        );
        let deletion_ignored = sign_event(
            &alice,
            Kind::EventDeletion,
            "delete",
            vec![Tag::parse(["e", &target_article.id.to_hex()]).unwrap()],
            now - 2,
        );

        let primary = vec![
            stored_event_from_nostr_sdk_event(&quoting_note),
            stored_event_from_nostr_sdk_event(&repost_with_embedded),
            stored_event_from_nostr_sdk_event(&deletion_ignored),
        ];

        let extracted = extract_referenced_targets(&primary, now);
        assert_eq!(
            extracted.event_ids.get(&target_q.id.to_hex()),
            Some(&vec!["wss://hint-q.example".to_owned()])
        );
        assert_eq!(
            extracted.event_ids.get(&target_nevent.id.to_hex()),
            Some(&vec!["wss://hint-nevent.example".to_owned()])
        );
        assert!(extracted.event_ids.contains_key(&target_note.id.to_hex()));
        assert!(extracted.event_ids.contains_key(&reply_root.id.to_hex()));
        assert!(extracted.event_ids.contains_key(&reply_parent.id.to_hex()));
        // Deletion's `e` tag is ignored.
        assert!(!extracted
            .event_ids
            .contains_key(&target_article.id.to_hex()));
        // Embedded repost is recovered locally and pruned from relay fetch set.
        assert!(extracted
            .embedded_events
            .contains_key(&reposted.id.to_hex()));
        assert!(!extracted.event_ids.contains_key(&reposted.id.to_hex()));

        let expected_coord = AddressCoordinate {
            kind: 30_023,
            pubkey: bob.public_key().to_hex(),
            d_tag: "my:slug".to_owned(),
        };
        assert_eq!(
            extracted.coordinates.get(&expected_coord),
            Some(&vec!["wss://hint-naddr.example".to_owned()])
        );
    }

    #[tokio::test]
    async fn hydrator_fetches_depth1_quotes_naddr_and_profiles_with_miss_cache_and_safety() {
        let now = unix_now_secs();
        let in_graph = Keys::generate();
        let outsider_a = Keys::generate();
        let outsider_b = Keys::generate();
        let unsolicited_author = Keys::generate();

        // Depth-2 post (quoted by outsider_a, NOT directly by in_graph): MUST NOT be hydrated!
        let depth2_post = sign_event(
            &outsider_b,
            Kind::TextNote,
            "depth 2 post",
            vec![],
            now - 300,
        );
        // Depth-1 quoted post by outsider_a (which itself quotes depth2_post).
        let depth1_quote = sign_event(
            &outsider_a,
            Kind::TextNote,
            "depth 1 quoted post",
            vec![Tag::parse(["q", &depth2_post.id.to_hex()]).unwrap()],
            now - 200,
        );
        let outsider_a_profile = sign_event(
            &outsider_a,
            Kind::Metadata,
            r#"{"name":"outsider-a"}"#,
            vec![],
            now - 250,
        );
        // Addressable article quoted via naddr.
        let article = sign_event(
            &outsider_a,
            Kind::Custom(30_023),
            "deep article",
            vec![Tag::identifier("essay-1")],
            now - 180,
        );
        // NIP-70 protected event: MUST be rejected even if explicitly quoted.
        let protected = sign_event(
            &outsider_b,
            Kind::TextNote,
            "protected secret",
            vec![Tag::parse(["-"]).unwrap()],
            now - 150,
        );
        let unsolicited = sign_event(
            &unsolicited_author,
            Kind::TextNote,
            "spam injection",
            vec![],
            now - 10,
        );
        let missing_id = "f".repeat(64);

        let relay = HydrateTestRelay::start(vec![
            depth2_post.clone(),
            depth1_quote.clone(),
            outsider_a_profile.clone(),
            article.clone(),
            protected.clone(),
        ])
        .await;
        *relay.inject_unsolicited.lock().unwrap() = Some(unsolicited.clone());

        let naddr = Nip19Coordinate::new(
            Coordinate::new(Kind::Custom(30_023), outsider_a.public_key()).identifier("essay-1"),
            Vec::<RelayUrl>::new(),
        )
        .to_bech32()
        .unwrap();
        let primary_note = sign_event(
            &in_graph,
            Kind::TextNote,
            &format!("quoting nostr:{naddr}"),
            vec![
                Tag::parse(["q", &depth1_quote.id.to_hex()]).unwrap(),
                Tag::parse(["q", &protected.id.to_hex()]).unwrap(),
                Tag::parse(["q", &missing_id]).unwrap(),
            ],
            now - 5,
        );
        let primary_stored = stored_event_from_nostr_sdk_event(&primary_note);

        let store = NostrEventStore::new(Arc::new(MemoryStore::new()));
        let mut hydrator =
            ReferenceHydrator::new(HydrateConfig::new(vec![relay.url.clone()], 5, 256));

        let report1 = hydrator
            .hydrate_for_batch(&store, None, std::slice::from_ref(&primary_stored))
            .await;
        let ids1: HashSet<String> = report1.events.iter().map(|e| e.id.clone()).collect();
        assert!(
            ids1.contains(&depth1_quote.id.to_hex()),
            "missing depth-1 quote"
        );
        assert!(ids1.contains(&article.id.to_hex()), "missing naddr article");
        assert!(
            ids1.contains(&outsider_a_profile.id.to_hex()),
            "missing hydrated author's kind-0 profile"
        );
        assert!(
            !ids1.contains(&depth2_post.id.to_hex()),
            "depth-2 quote must not be chased recursively"
        );
        assert!(
            !ids1.contains(&protected.id.to_hex()),
            "NIP-70 protected event must be rejected"
        );
        assert!(
            !ids1.contains(&unsolicited.id.to_hex()),
            "unsolicited relay injection must be rejected"
        );
        assert_eq!(report1.profiles_fetched, 1);

        // Commit hydrated + primary into NostrEventStore.
        let mut combined = vec![primary_stored.clone()];
        combined.extend(report1.events.clone());
        let root = store.build(None, combined).await.unwrap().expect("root");

        // Second pass on the exact same primary event: all existing targets are skipped
        // via B-tree existence checks and missing/protected IDs are served from miss cache -> ZERO REQs!
        let reqs_before = relay.req_count.load(Ordering::SeqCst);
        let report2 = hydrator
            .hydrate_for_batch(&store, Some(&root), std::slice::from_ref(&primary_stored))
            .await;
        assert!(report2.events.is_empty());
        assert_eq!(report2.targets_requested, 0);
        assert_eq!(relay.req_count.load(Ordering::SeqCst), reqs_before);

        hydrator.shutdown().await;
    }

    #[tokio::test]
    async fn hydrator_blocks_private_hint_relays_by_default_and_uses_hint_when_allowed() {
        let now = unix_now_secs();
        let alice = Keys::generate();
        let bob = Keys::generate();

        let only_on_hint = sign_event(
            &bob,
            Kind::TextNote,
            "only on hint relay",
            vec![],
            now - 100,
        );
        let primary_relay = HydrateTestRelay::start(vec![]).await;
        let hint_relay = HydrateTestRelay::start(vec![only_on_hint.clone()]).await;

        let quoting = sign_event(
            &alice,
            Kind::TextNote,
            "quoting event on hint relay",
            vec![Tag::parse(["q", &only_on_hint.id.to_hex(), &hint_relay.url]).unwrap()],
            now - 5,
        );
        let primary_stored = stored_event_from_nostr_sdk_event(&quoting);
        let store = NostrEventStore::new(Arc::new(MemoryStore::new()));

        // Default (allow_private_hint_relays = false): loopback hint MUST be blocked (SSRF guard).
        let mut strict_hydrator =
            ReferenceHydrator::new(HydrateConfig::new(vec![primary_relay.url.clone()], 5, 256));
        let strict_report = strict_hydrator
            .hydrate_for_batch(&store, None, std::slice::from_ref(&primary_stored))
            .await;
        assert!(strict_report.events.is_empty());
        assert_eq!(hint_relay.conn_count.load(Ordering::SeqCst), 0);
        strict_hydrator.shutdown().await;

        // With allow_private_hint_relays = true (test-only loopback simulation): hint is queried & fetched.
        let mut cfg = HydrateConfig::new(vec![primary_relay.url.clone()], 5, 256);
        cfg.allow_private_hint_relays = true;
        let mut hint_hydrator = ReferenceHydrator::new(cfg);
        let hint_report = hint_hydrator
            .hydrate_for_batch(&store, None, std::slice::from_ref(&primary_stored))
            .await;
        assert_eq!(hint_report.events.len(), 1);
        assert_eq!(hint_report.events[0].id, only_on_hint.id.to_hex());
        assert_eq!(hint_relay.conn_count.load(Ordering::SeqCst), 1);
        hint_hydrator.shutdown().await;
    }

    #[tokio::test]
    async fn hydrator_recovers_valid_embedded_repost_without_network_and_falls_back_on_tampered() {
        let now = unix_now_secs();
        let alice = Keys::generate();
        let bob = Keys::generate();

        let original_good = sign_event(
            &bob,
            Kind::TextNote,
            "clean repost target",
            vec![],
            now - 200,
        );
        let original_bad = sign_event(
            &bob,
            Kind::TextNote,
            "tampered repost target",
            vec![],
            now - 190,
        );
        let relay =
            HydrateTestRelay::start(vec![original_good.clone(), original_bad.clone()]).await;

        let valid_repost = sign_event(
            &alice,
            Kind::Repost,
            &serde_json::to_string(&original_good).unwrap(),
            vec![Tag::parse(["e", &original_good.id.to_hex()]).unwrap()],
            now - 10,
        );
        let mut tampered_json: serde_json::Value = serde_json::to_value(&original_bad).unwrap();
        tampered_json["content"] = serde_json::Value::String("forged content".into());
        let tampered_repost = sign_event(
            &alice,
            Kind::Repost,
            &tampered_json.to_string(),
            vec![Tag::parse(["e", &original_bad.id.to_hex()]).unwrap()],
            now - 5,
        );

        let store = NostrEventStore::new(Arc::new(MemoryStore::new()));
        let mut hydrator =
            ReferenceHydrator::new(HydrateConfig::new(vec![relay.url.clone()], 5, 256));
        hydrator.config.max_profiles = 0;

        // 1. Valid embedded repost is recovered with ZERO relay connections.
        let r1 = hydrator
            .hydrate_for_batch(
                &store,
                None,
                &[stored_event_from_nostr_sdk_event(&valid_repost)],
            )
            .await;
        assert_eq!(r1.embedded_recovered, 1);
        assert_eq!(r1.targets_requested, 0);
        assert_eq!(r1.events.len(), 1);
        assert_eq!(r1.events[0].id, original_good.id.to_hex());
        assert_eq!(relay.conn_count.load(Ordering::SeqCst), 0);

        // 2. Tampered embedded repost JSON is rejected locally and cleanly fetched from relay.
        let r2 = hydrator
            .hydrate_for_batch(
                &store,
                None,
                &[stored_event_from_nostr_sdk_event(&tampered_repost)],
            )
            .await;
        assert_eq!(r2.embedded_recovered, 0);
        assert_eq!(r2.targets_fetched, 1);
        assert_eq!(r2.events.len(), 1);
        assert_eq!(r2.events[0].id, original_bad.id.to_hex());
        assert_eq!(r2.events[0].content, "tampered repost target");
        assert_eq!(relay.req_count.load(Ordering::SeqCst), 1);

        hydrator.shutdown().await;
    }
}
