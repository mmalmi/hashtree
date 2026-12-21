#![doc = include_str!("../README.md")]

use crate::{ResolverEntry, ResolverError, RootResolver};
use async_trait::async_trait;
use hashtree_core::{from_hex, to_hex, Cid};
use nostr_sdk::prelude::nip44;
use nostr_sdk::prelude::*;
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, RwLock};
use tokio::task::JoinSet;

mod blossom_servers;
pub mod nip5a;
mod open;

pub use blossom_servers::{
    blossom_server_list_event_builder, blossom_server_list_filter,
    merge_blossom_server_list_for_publish, merge_read_blossom_servers, merge_write_blossom_servers,
    parse_author_blossom_server_list_event, sanitize_author_blossom_server_url,
    select_latest_author_blossom_servers, PublishedBlossomServerList, BLOSSOM_SERVER_LIST_KIND,
    MAX_AUTHOR_BLOSSOM_SERVERS,
};
pub use nip5a::{
    is_valid_nip5a_named_id, nip5a_manifest_to_cid, nip5a_site_filter, parse_nip5a_manifest,
    Nip5aManifest, NSITE_NAMED_KIND, NSITE_ROOT_KIND, NSITE_SNAPSHOT_KIND,
};

use hashtree_core::{decrypt, mask_object_key, LinkKeyBytes, LinkSecretError, ObjectKey};

pub const HASHTREE_KIND: u16 = 30064;
pub const HASHTREE_LEGACY_KIND: u16 = 30078;
const HASHTREE_LABEL: &str = "hashtree";
const DEFAULT_SUCCESSFUL_RELAY_QUORUM: usize = 2;
const DEFAULT_SOFT_RESOLVE_TIMEOUT: Duration = Duration::from_secs(3);

/// Configuration for NostrRootResolver
#[derive(Clone)]
pub struct NostrResolverConfig {
    /// Nostr relays to connect to
    pub relays: Vec<String>,
    /// Timeout for one-shot resolve operations
    pub resolve_timeout: Duration,
    /// Secret key for publishing (optional)
    pub secret_key: Option<Keys>,
}

impl Default for NostrResolverConfig {
    fn default() -> Self {
        Self {
            relays: vec![
                "wss://relay.damus.io".into(),
                "wss://relay.primal.net".into(),
                "wss://relay.snort.social".into(),
            ],
            resolve_timeout: Duration::from_millis(500),
            secret_key: None,
        }
    }
}

/// Tag names for hashtree events
const TAG_HASH: &str = "hash";
const TAG_KEY: &str = "key";
const TAG_ENCRYPTED_KEY: &str = "encryptedKey";
const TAG_SELF_ENCRYPTED_KEY: &str = "selfEncryptedKey";
const TAG_ENCRYPTED_KEY_LEGACY: &str = "encrypted_key";
const TAG_KEY_ID: &str = "keyId";

fn has_label(event: &Event, label: &str) -> bool {
    event.tags.iter().any(|tag| {
        let tag_vec = tag.as_slice();
        tag_vec.len() >= 2 && tag_vec[0].as_str() == "l" && tag_vec[1].as_str() == label
    })
}

fn has_any_label(event: &Event) -> bool {
    event.tags.iter().any(|tag| {
        let tag_vec = tag.as_slice();
        !tag_vec.is_empty() && tag_vec[0].as_str() == "l"
    })
}

fn is_hashtree_event(event: &Event) -> bool {
    has_label(event, HASHTREE_LABEL) || !has_any_label(event)
}

fn hashtree_kinds() -> Vec<Kind> {
    vec![
        Kind::Custom(HASHTREE_KIND),
        Kind::Custom(HASHTREE_LEGACY_KIND),
    ]
}

fn is_hashtree_kind(kind: Kind) -> bool {
    kind == Kind::Custom(HASHTREE_KIND) || kind == Kind::Custom(HASHTREE_LEGACY_KIND)
}

fn event_identifier(event: &Event) -> Option<String> {
    event.tags.iter().find_map(|tag| {
        if let Some(TagStandard::Identifier(id)) = tag.as_standardized() {
            Some(id.clone())
        } else {
            None
        }
    })
}

#[cfg(test)]
fn pick_latest_event<'a, I>(events: I) -> Option<&'a Event>
where
    I: IntoIterator<Item = &'a Event>,
{
    // NIP-01 ordering: newest created_at, then lowest event id.
    events.into_iter().max_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| right.id.cmp(&left.id))
    })
}

fn next_replaceable_created_at(now: Timestamp, latest_existing: Option<Timestamp>) -> Timestamp {
    match latest_existing {
        Some(latest) if latest >= now => Timestamp::from_secs(latest.as_secs().saturating_add(1)),
        _ => now,
    }
}

fn is_newer_event(
    event: &Event,
    current_created_at: Timestamp,
    current_event_id: Option<EventId>,
) -> bool {
    if event.created_at > current_created_at {
        return true;
    }
    if event.created_at < current_created_at {
        return false;
    }
    match current_event_id {
        Some(current_id) => event.id < current_id,
        None => true,
    }
}

fn publish_succeeded(success_count: usize) -> bool {
    success_count > 0
}

/// A Nostr event whose id and Schnorr signature have been checked locally.
#[derive(Debug, Clone)]
pub struct VerifiedEvent(Event);

impl VerifiedEvent {
    pub fn as_event(&self) -> &Event {
        &self.0
    }

    pub fn into_event(self) -> Event {
        self.0
    }

    fn id(&self) -> EventId {
        self.0.id
    }

    fn created_at(&self) -> Timestamp {
        self.0.created_at
    }
}

impl TryFrom<Event> for VerifiedEvent {
    type Error = String;

    fn try_from(event: Event) -> Result<Self, Self::Error> {
        event
            .verify()
            .map_err(|err| format!("Nostr event verification failed: {err}"))?;
        Ok(Self(event))
    }
}

impl AsRef<Event> for VerifiedEvent {
    fn as_ref(&self) -> &Event {
        self.as_event()
    }
}

#[cfg(test)]
fn verify_events<I>(events: I) -> Vec<VerifiedEvent>
where
    I: IntoIterator<Item = Event>,
{
    events
        .into_iter()
        .filter_map(|event| VerifiedEvent::try_from(event).ok())
        .collect()
}

fn pick_latest_verified_event<'a, I>(events: I) -> Option<&'a VerifiedEvent>
where
    I: IntoIterator<Item = &'a VerifiedEvent>,
{
    // NIP-01 ordering: newest created_at, then lowest event id.
    events.into_iter().max_by(|left, right| {
        left.created_at()
            .cmp(&right.created_at())
            .then_with(|| right.id().cmp(&left.id()))
    })
}

fn is_matching_raw_tree_event(event: &Event, tree_name: &str) -> bool {
    is_hashtree_kind(event.kind)
        && event_identifier(event).as_deref() == Some(tree_name)
        && is_hashtree_event(event)
}

fn is_matching_raw_tree_event_for(
    event: &Event,
    expected_pubkey: PublicKey,
    tree_name: &str,
) -> bool {
    event.pubkey == expected_pubkey && is_matching_raw_tree_event(event, tree_name)
}

fn is_matching_tree_event(event: &VerifiedEvent, tree_name: &str) -> bool {
    is_matching_raw_tree_event(event.as_event(), tree_name)
}

fn is_matching_tree_event_for(
    event: &VerifiedEvent,
    expected_pubkey: PublicKey,
    tree_name: &str,
) -> bool {
    event.as_event().pubkey == expected_pubkey && is_matching_tree_event(event, tree_name)
}

async fn await_publish_result<F, T, E>(future: F) -> Result<T, ResolverError>
where
    F: Future<Output = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: ToString + Send + 'static,
{
    let handle = tokio::spawn(future);
    match handle.await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(ResolverError::Network(error.to_string())),
        Err(error) if error.is_panic() => {
            Err(ResolverError::Other("Nostr publish task panicked".into()))
        }
        Err(error) => Err(ResolverError::Other(format!(
            "Nostr publish task failed: {}",
            error
        ))),
    }
}

fn upsert_latest_by_d_tag<'a>(
    entries_by_d_tag: &mut HashMap<String, &'a VerifiedEvent>,
    event: &'a VerifiedEvent,
) {
    let Some(d_tag) = event_identifier(event.as_event()) else {
        return;
    };

    let should_replace = match entries_by_d_tag.get(&d_tag) {
        Some(existing) => {
            is_newer_event(event.as_event(), existing.created_at(), Some(existing.id()))
        }
        None => true,
    };

    if should_replace {
        entries_by_d_tag.insert(d_tag, event);
    }
}

fn parse_legacy_content(content: &str) -> Option<(String, Option<String>)> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(hash) = value.get("hash").and_then(|v| v.as_str()) {
            let key = value
                .get("key")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            return Some((hash.to_string(), key));
        }
    }

    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some((trimmed.to_string(), None));
    }

    None
}

/// Subscription state
struct Subscription {
    tx: mpsc::Sender<Option<Cid>>,
    current_cid: Option<Cid>,
    latest_created_at: Timestamp,
    latest_event_id: Option<EventId>,
}

/// NostrRootResolver - Maps npub/treename keys to merkle root hashes
pub struct NostrRootResolver {
    client: Client,
    config: NostrResolverConfig,
    ingested_events: Arc<RwLock<HashMap<String, VerifiedEvent>>>,
    subscriptions: Arc<RwLock<HashMap<String, Subscription>>>,
}

impl NostrRootResolver {
    /// Create a new NostrRootResolver
    pub async fn new(config: NostrResolverConfig) -> Result<Self, ResolverError> {
        let keys = config.secret_key.clone().unwrap_or_else(Keys::generate);
        let client = Client::builder()
            .signer(keys)
            .opts(ClientOptions::new().verify_subscriptions(true))
            .build();

        // Add relays
        for relay in &config.relays {
            client
                .add_relay(relay)
                .await
                .map_err(|e| ResolverError::Network(e.to_string()))?;
        }

        // Connect
        client.connect().await;

        Ok(Self {
            client,
            config,
            ingested_events: Arc::new(RwLock::new(HashMap::new())),
            subscriptions: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Parse a key into pubkey and tree name
    /// Tree names may contain slashes (e.g., "videos/Music")
    fn parse_key(key: &str) -> Result<(PublicKey, String), ResolverError> {
        // Use splitn(2) to split only on first '/' - tree names can contain '/'
        let parts: Vec<&str> = key.splitn(2, '/').collect();
        if parts.len() != 2 || parts[1].is_empty() {
            return Err(ResolverError::InvalidKey(format!(
                "Key must be in format 'npub.../treename', got: {}",
                key
            )));
        }

        let npub_str = parts[0];
        let tree_name = parts[1].to_string();

        let pubkey = PublicKey::from_bech32(npub_str)
            .map_err(|_| ResolverError::InvalidKey(format!("Invalid npub: {}", npub_str)))?;

        Ok((pubkey, tree_name))
    }

    /// Get current user's public key (if we have a secret key)
    pub fn pubkey(&self) -> Option<PublicKey> {
        self.config.secret_key.as_ref().map(|k| k.public_key())
    }

    fn build_tree_filter(pubkey: PublicKey, tree_name: &str) -> Filter {
        Filter::new()
            .kinds(hashtree_kinds())
            .author(pubkey)
            .custom_tag(
                SingleLetterTag::lowercase(Alphabet::D),
                tree_name.to_string(),
            )
    }

    /// Build the exact Nostr filter for a resolver key without opening a relay
    /// connection. Pubsub transports can use this to subscribe on behalf of
    /// the resolver.
    pub fn filter_for_key(key: &str) -> Result<Filter, ResolverError> {
        let (pubkey, tree_name) = Self::parse_key(key)?;
        Ok(Self::build_tree_filter(pubkey, &tree_name))
    }

    /// Build an unsigned public-root announcement for any event transport.
    /// The caller signs with the owner of the resolver key.
    pub fn root_event_builder(
        tree_name: &str,
        cid: &Cid,
        latest_created_at: Option<Timestamp>,
    ) -> EventBuilder {
        let mut tags = vec![
            Tag::identifier(tree_name),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec![HASHTREE_LABEL],
            ),
            Tag::custom(TagKind::Custom(TAG_HASH.into()), vec![to_hex(&cid.hash)]),
        ];
        if let Some(key) = cid.key {
            tags.push(Tag::custom(
                TagKind::Custom(TAG_KEY.into()),
                vec![hex::encode(key)],
            ));
        }
        EventBuilder::new(Kind::Custom(HASHTREE_KIND), "")
            .tags(tags)
            .custom_created_at(next_replaceable_created_at(
                Timestamp::now(),
                latest_created_at,
            ))
    }

    /// Validate that a signed event is a usable root for exactly this key.
    ///
    /// Pubsub consumers can use this before caching an event obtained from an
    /// untrusted transport. Private roots require resolver keys and therefore
    /// are not considered usable by this transport-neutral check.
    pub fn event_matches_key(key: &str, event: &Event) -> Result<bool, ResolverError> {
        Ok(Self::root_from_event(key, event)?.is_some())
    }

    /// Authenticate and decode a public root without creating a relay client.
    pub fn root_from_event(key: &str, event: &Event) -> Result<Option<Cid>, ResolverError> {
        let (pubkey, tree_name) = Self::parse_key(key)?;
        let event = VerifiedEvent::try_from(event.clone()).map_err(ResolverError::Other)?;
        if event.as_event().pubkey != pubkey || !is_matching_tree_event(&event, &tree_name) {
            return Ok(None);
        }
        Ok(Self::cid_from_event_with_keys(event.as_event(), None))
    }

    /// Ingest a signed root event obtained from any transport. Returns true
    /// only when it advances the replaceable root for its author and tree.
    pub async fn ingest_event(&self, event: Event) -> Result<bool, ResolverError> {
        let event = VerifiedEvent::try_from(event).map_err(ResolverError::Other)?;
        let tree_name = event_identifier(event.as_event())
            .ok_or_else(|| ResolverError::Other("Nostr root event has no d-tag".to_string()))?;
        if !is_matching_tree_event(&event, &tree_name) {
            return Err(ResolverError::Other(
                "event is not a supported hashtree root event".to_string(),
            ));
        }
        let npub = event
            .as_event()
            .pubkey
            .to_bech32()
            .map_err(|error| ResolverError::Other(error.to_string()))?;
        let key = format!("{npub}/{tree_name}");
        let cid = self.cid_from_event(event.as_event()).ok_or_else(|| {
            ResolverError::Other("Nostr root event has no usable CID".to_string())
        })?;

        {
            let mut events = self.ingested_events.write().await;
            if events.get(&key).is_some_and(|current| {
                !is_newer_event(event.as_event(), current.created_at(), Some(current.id()))
            }) {
                return Ok(false);
            }
            events.insert(key.clone(), event.clone());
        }

        let notify = {
            let mut subscriptions = self.subscriptions.write().await;
            if let Some(subscription) = subscriptions.get_mut(&key) {
                if is_newer_event(
                    event.as_event(),
                    subscription.latest_created_at,
                    subscription.latest_event_id,
                ) {
                    subscription.latest_created_at = event.created_at();
                    subscription.latest_event_id = Some(event.id());
                    if subscription.current_cid.as_ref() != Some(&cid) {
                        subscription.current_cid = Some(cid.clone());
                        Some((subscription.tx.clone(), Some(cid)))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((tx, cid)) = notify {
            let _ = tx.send(cid).await;
        }
        Ok(true)
    }

    async fn ingested_event(&self, key: &str) -> Option<VerifiedEvent> {
        self.ingested_events.read().await.get(key).cloned()
    }

    async fn verified_events_for_key(
        &self,
        key: &str,
        pubkey: PublicKey,
        tree_name: &str,
    ) -> Result<Vec<VerifiedEvent>, ResolverError> {
        let ingested = self.ingested_event(key).await;
        let mut events = match self
            .fetch_verified_events_from_relays(Self::build_tree_filter(pubkey, tree_name))
            .await
        {
            Ok(events) => events,
            Err(_) if ingested.is_some() => Vec::new(),
            Err(error) => return Err(error),
        };
        if let Some(event) = ingested {
            if !events.iter().any(|candidate| candidate.id() == event.id()) {
                events.push(event);
            }
        }
        Ok(events)
    }

    /// Extract Cid from event tags
    fn cid_from_event(&self, event: &Event) -> Option<Cid> {
        Self::cid_from_event_with_keys(event, self.config.secret_key.as_ref())
    }

    async fn fetch_verified_events_from_relays(
        &self,
        filter: Filter,
    ) -> Result<Vec<VerifiedEvent>, ResolverError> {
        if self.config.relays.is_empty() {
            return Ok(Vec::new());
        }

        let relay_count = self.config.relays.len();
        let successful_relay_quorum = relay_count.clamp(1, DEFAULT_SUCCESSFUL_RELAY_QUORUM);
        let soft_timeout = self
            .config
            .resolve_timeout
            .min(DEFAULT_SOFT_RESOLVE_TIMEOUT);
        let mut join_set = JoinSet::new();
        for relay in self.config.relays.iter().cloned() {
            let client = self.client.clone();
            let filter = filter.clone();
            let timeout = self.config.resolve_timeout;
            join_set.spawn(async move {
                let result = client
                    .fetch_events_from(vec![relay.clone()], filter, timeout)
                    .await
                    .map(|events| events.to_vec());
                (relay, result)
            });
        }

        let mut events_by_id: HashMap<EventId, VerifiedEvent> = HashMap::new();
        let mut seen_invalid: std::collections::HashSet<EventId> = std::collections::HashSet::new();
        let mut successful_relays = 0usize;
        let mut errors = Vec::new();
        let mut soft_timeout_elapsed = false;
        let soft_timeout_sleep = tokio::time::sleep(soft_timeout);
        tokio::pin!(soft_timeout_sleep);

        while !join_set.is_empty() {
            tokio::select! {
                joined = join_set.join_next() => {
                    let Some(joined) = joined else {
                        break;
                    };
                    match joined {
                        Ok((relay, Ok(events))) => {
                            successful_relays += 1;
                            // Deduplicate by event.id before running Schnorr verification so
                            // duplicate copies across relays are verified only once.
                            for event in events {
                                let id = event.id;
                                if events_by_id.contains_key(&id) || seen_invalid.contains(&id) {
                                    continue;
                                }
                                match VerifiedEvent::try_from(event) {
                                    Ok(verified) => {
                                        events_by_id.insert(id, verified);
                                    }
                                    Err(_) => {
                                        seen_invalid.insert(id);
                                    }
                                }
                            }
                            let _ = relay;
                        }
                        Ok((relay, Err(err))) => {
                            errors.push(format!("{relay}: {err}"));
                        }
                        Err(err) => {
                            errors.push(format!("join error: {err}"));
                        }
                    }

                    if successful_relays >= successful_relay_quorum && !events_by_id.is_empty() {
                        return Ok(events_by_id.into_values().collect());
                    }
                    if soft_timeout_elapsed && successful_relays > 0 {
                        return Ok(events_by_id.into_values().collect());
                    }
                }
                _ = &mut soft_timeout_sleep, if !soft_timeout_elapsed => {
                    soft_timeout_elapsed = true;
                    if successful_relays > 0 {
                        return Ok(events_by_id.into_values().collect());
                    }
                }
            }
        }

        if successful_relays == 0 {
            let detail = if errors.is_empty() {
                "no relays succeeded".to_string()
            } else {
                errors.join("; ")
            };
            return Err(ResolverError::Network(format!(
                "Failed to get events from configured relays: {detail}"
            )));
        }

        Ok(events_by_id.into_values().collect())
    }

    async fn latest_existing_created_at(
        &self,
        pubkey: PublicKey,
        tree_name: &str,
    ) -> Result<Option<Timestamp>, ResolverError> {
        let events = self
            .fetch_verified_events_from_relays(Self::build_tree_filter(pubkey, tree_name))
            .await?;
        Ok(pick_latest_verified_event(
            events
                .iter()
                .filter(|event| is_matching_tree_event_for(event, pubkey, tree_name)),
        )
        .map(|event| event.created_at()))
    }

    fn cid_from_event_with_keys(event: &Event, keys: Option<&Keys>) -> Option<Cid> {
        let mut hash_hex: Option<String> = None;
        let mut key_hex: Option<String> = None;
        let mut self_encrypted_key: Option<String> = None;

        for tag in event.tags.iter() {
            let tag_vec = tag.as_slice();
            if tag_vec.len() >= 2 {
                match tag_vec[0].as_str() {
                    "hash" => hash_hex = Some(tag_vec[1].clone()),
                    "key" => key_hex = Some(tag_vec[1].clone()),
                    TAG_SELF_ENCRYPTED_KEY => self_encrypted_key = Some(tag_vec[1].clone()),
                    _ => {}
                }
            }
        }

        if hash_hex.is_none() {
            if let Some((legacy_hash, legacy_key)) = parse_legacy_content(&event.content) {
                hash_hex = Some(legacy_hash);
                if key_hex.is_none() {
                    key_hex = legacy_key;
                }
            }
        }

        // hash is required
        let hash = from_hex(&hash_hex?).ok()?;

        // key is optional
        let key_hex = match (key_hex, self_encrypted_key, keys) {
            (Some(key), _, _) => Some(key),
            (None, Some(ciphertext), Some(keys)) => {
                Some(nip44::decrypt(keys.secret_key(), &keys.public_key(), &ciphertext).ok()?)
            }
            _ => None,
        };
        let key = key_hex
            .map(|value| ObjectKey::from_hex(&value))
            .transpose()
            .ok()?;

        Some(Cid { hash, key })
    }

    /// Extract Cid from event with encrypted key decryption. `Ok(None)` means
    /// the event has no usable root; a secret that does not fit is an error.
    fn cid_from_event_shared(
        event: &Event,
        share_secret: &[u8],
    ) -> Result<Option<Cid>, ResolverError> {
        let mut hash_hex: Option<String> = None;
        let mut key_hex: Option<String> = None;
        let mut encrypted_key_hex: Option<String> = None;
        let mut encrypted_key_legacy_hex: Option<String> = None;
        let mut key_id: Option<String> = None;

        for tag in event.tags.iter() {
            let tag_vec = tag.as_slice();
            if tag_vec.len() >= 2 {
                match tag_vec[0].as_str() {
                    "hash" => hash_hex = Some(tag_vec[1].clone()),
                    "key" => key_hex = Some(tag_vec[1].clone()),
                    TAG_ENCRYPTED_KEY => encrypted_key_hex = Some(tag_vec[1].clone()),
                    TAG_ENCRYPTED_KEY_LEGACY => encrypted_key_legacy_hex = Some(tag_vec[1].clone()),
                    TAG_KEY_ID => key_id = Some(tag_vec[1].clone()),
                    _ => {}
                }
            }
        }

        if hash_hex.is_none() {
            if let Some((legacy_hash, _legacy_key)) = parse_legacy_content(&event.content) {
                hash_hex = Some(legacy_hash);
            }
        }

        let Some(hash) = hash_hex.and_then(|hex| from_hex(&hex).ok()) else {
            return Ok(None);
        };
        let mismatch = || ResolverError::InvalidKey(LinkSecretError::Mismatch.to_string());

        let key = if let Some(hex) = key_hex {
            let Ok(key) = ObjectKey::from_hex(&hex) else {
                return Ok(None);
            };
            Some(key)
        } else if let Some(hex) = encrypted_key_hex {
            let secret = LinkKeyBytes::from_bytes(share_secret).map_err(|_| mismatch())?;
            let masked = hex::decode(hex).map_err(|_| mismatch())?;
            let key = secret
                .unmask(&masked, key_id.as_deref())
                .map_err(|_| mismatch())?;
            Some(key)
        } else if let Some(hex) = encrypted_key_legacy_hex {
            let key = hex::decode(hex)
                .ok()
                .zip(share_secret.try_into().ok())
                .and_then(|(masked, secret)| decrypt(&masked, secret).ok())
                .and_then(|bytes| ObjectKey::from_bytes(&bytes).ok())
                .ok_or_else(mismatch)?;
            Some(key)
        } else {
            None
        };

        Ok(Some(Cid { hash, key }))
    }

    /// Resolve a key, waiting indefinitely until found.
    ///
    /// Unlike `resolve()` which returns `None` after timeout, this method
    /// subscribes and waits until a Cid is found. Caller should apply their
    /// own timeout if needed (e.g., via `tokio::time::timeout`).
    ///
    /// This matches the behavior of hashtree-ts NostrRootResolver.
    pub async fn resolve_wait(&self, key: &str) -> Result<Cid, ResolverError> {
        // First try a quick resolve
        if let Some(cid) = self.resolve(key).await? {
            return Ok(cid);
        }

        // Not found, subscribe and wait
        let mut rx = self.subscribe(key).await?;

        // Wait for first non-None value
        while let Some(maybe_cid) = rx.recv().await {
            if let Some(cid) = maybe_cid {
                return Ok(cid);
            }
        }

        Err(ResolverError::Stopped)
    }

    /// Publish a private root (selfEncryptedKey tag, NIP-44 to self)
    pub async fn publish_private(&self, key: &str, cid: &Cid) -> Result<bool, ResolverError> {
        let (pubkey, tree_name) = Self::parse_key(key)?;

        let keys = self
            .config
            .secret_key
            .as_ref()
            .ok_or(ResolverError::NotAuthorized)?;
        if pubkey != keys.public_key() {
            return Err(ResolverError::NotAuthorized);
        }

        let key_bytes = cid
            .key
            .ok_or_else(|| ResolverError::Other("Missing CHK key for private publish".into()))?;
        let key_hex = hex::encode(key_bytes);

        let encrypted = nip44::encrypt(
            keys.secret_key(),
            &keys.public_key(),
            key_hex,
            nip44::Version::V2,
        )
        .map_err(|e| ResolverError::Other(format!("NIP-44 encryption failed: {}", e)))?;

        let tags = vec![
            Tag::identifier(tree_name.clone()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec![HASHTREE_LABEL],
            ),
            Tag::custom(TagKind::Custom(TAG_HASH.into()), vec![to_hex(&cid.hash)]),
            Tag::custom(
                TagKind::Custom(TAG_SELF_ENCRYPTED_KEY.into()),
                vec![encrypted],
            ),
        ];

        let created_at = next_replaceable_created_at(
            Timestamp::now(),
            self.latest_existing_created_at(pubkey, &tree_name)
                .await
                .ok()
                .flatten(),
        );
        let event = self
            .client
            .sign_event_builder(
                EventBuilder::new(Kind::Custom(HASHTREE_KIND), "")
                    .tags(tags)
                    .custom_created_at(created_at),
            )
            .await
            .map_err(|e| ResolverError::Network(e.to_string()))?;

        let client = self.client.clone();
        let event_for_send = event.clone();
        let output =
            await_publish_result(async move { client.send_event(&event_for_send).await }).await?;

        let notify_tx = {
            let mut subs = self.subscriptions.write().await;
            if let Some(sub) = subs.get_mut(key) {
                sub.current_cid = Some(cid.clone());
                sub.latest_created_at = event.created_at;
                sub.latest_event_id = Some(event.id);
                Some(sub.tx.clone())
            } else {
                None
            }
        };
        if let Some(tx) = notify_tx {
            let _ = tx.send(Some(cid.clone())).await;
        }

        Ok(publish_succeeded(output.success.len()))
    }
}

#[async_trait]
impl RootResolver for NostrRootResolver {
    async fn resolve(&self, key: &str) -> Result<Option<Cid>, ResolverError> {
        let (pubkey, tree_name) = Self::parse_key(key)?;
        let events = self
            .verified_events_for_key(key, pubkey, &tree_name)
            .await?;

        let latest_event = pick_latest_verified_event(
            events
                .iter()
                .filter(|event| is_matching_tree_event_for(event, pubkey, &tree_name)),
        );

        // Extract Cid from event tags
        match latest_event {
            Some(event) => Ok(self.cid_from_event(event.as_event())),
            None => Ok(None),
        }
    }

    async fn resolve_shared(
        &self,
        key: &str,
        share_secret: &[u8],
    ) -> Result<Option<Cid>, ResolverError> {
        let (pubkey, tree_name) = Self::parse_key(key)?;
        let events = self
            .verified_events_for_key(key, pubkey, &tree_name)
            .await?;

        let latest_event = pick_latest_verified_event(
            events
                .iter()
                .filter(|event| is_matching_tree_event_for(event, pubkey, &tree_name)),
        );

        match latest_event {
            Some(event) => Self::cid_from_event_shared(event.as_event(), share_secret),
            None => Ok(None),
        }
    }

    async fn subscribe(&self, key: &str) -> Result<mpsc::Receiver<Option<Cid>>, ResolverError> {
        let (pubkey, tree_name) = Self::parse_key(key)?;

        let (tx, rx) = mpsc::channel(16);
        let ingested = self.ingested_event(key).await;
        let current_cid = ingested
            .as_ref()
            .and_then(|event| self.cid_from_event(event.as_event()));
        let latest_created_at = ingested
            .as_ref()
            .map_or(Timestamp::from(0), VerifiedEvent::created_at);
        let latest_event_id = ingested.as_ref().map(VerifiedEvent::id);
        let _ = tx.send(current_cid.clone()).await;

        // Create filter
        let filter = Self::build_tree_filter(pubkey, &tree_name);

        // Store subscription state
        {
            let mut subs = self.subscriptions.write().await;
            subs.insert(
                key.to_string(),
                Subscription {
                    tx: tx.clone(),
                    current_cid,
                    latest_created_at,
                    latest_event_id,
                },
            );
        }

        // Subscribe to events
        let subscriptions = self.subscriptions.clone();
        let key_clone = key.to_string();
        let tree_name_clone = tree_name.clone();
        let secret_key = self.config.secret_key.clone();

        // Spawn subscription handler
        let client = self.client.clone();
        let task_tx = tx.clone();
        tokio::spawn(async move {
            let Ok(output) = client.subscribe(filter, None).await else {
                return;
            };
            let sub_id = output.val;

            // Handle incoming events via notifications
            let mut notifications = client.notifications();

            loop {
                tokio::select! {
                    biased;
                    _ = task_tx.closed() => {
                        let mut subs = subscriptions.write().await;
                        if subs.get(&key_clone).is_some_and(|s| s.tx.same_channel(&task_tx)) {
                            subs.remove(&key_clone);
                        }
                        break;
                    }
                    recv = notifications.recv() => {
                        let Ok(notification) = recv else {
                            break;
                        };
                        let RelayPoolNotification::Event {
                            subscription_id,
                            event,
                            ..
                        } = notification
                        else {
                            continue;
                        };
                        if subscription_id != sub_id {
                            continue;
                        }
                        // Cheap metadata filter before Schnorr signature verification.
                        if !is_matching_raw_tree_event_for(&event, pubkey, &tree_name_clone) {
                            continue;
                        }
                        // Skip stale events before Schnorr verify / NIP-44 decrypt.
                        let still_candidate = {
                            let subs = subscriptions.read().await;
                            match subs.get(&key_clone) {
                                Some(sub) if sub.tx.same_channel(&task_tx) => is_newer_event(
                                    &event,
                                    sub.latest_created_at,
                                    sub.latest_event_id,
                                ),
                                _ => {
                                    drop(subs);
                                    break;
                                }
                            }
                        };
                        if !still_candidate {
                            continue;
                        }

                        let Ok(event) = VerifiedEvent::try_from(*event) else {
                            continue;
                        };
                        // Extract/decrypt CID outside the subscriptions write lock.
                        let new_cid = NostrRootResolver::cid_from_event_with_keys(
                            event.as_event(),
                            secret_key.as_ref(),
                        );

                        let to_send = {
                            let mut subs = subscriptions.write().await;
                            let Some(sub) = subs.get_mut(&key_clone) else {
                                break;
                            };
                            if !sub.tx.same_channel(&task_tx) {
                                break;
                            }
                            if is_newer_event(
                                event.as_event(),
                                sub.latest_created_at,
                                sub.latest_event_id,
                            ) {
                                sub.latest_created_at = event.created_at();
                                sub.latest_event_id = Some(event.id());
                                if new_cid != sub.current_cid {
                                    sub.current_cid = new_cid.clone();
                                    Some((sub.tx.clone(), new_cid))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        };

                        if let Some((send_tx, cid_to_send)) = to_send {
                            if send_tx.send(cid_to_send).await.is_err() {
                                let mut subs = subscriptions.write().await;
                                if subs.get(&key_clone).is_some_and(|s| s.tx.same_channel(&task_tx)) {
                                    subs.remove(&key_clone);
                                }
                                break;
                            }
                        }
                    }
                }
            }

            client.unsubscribe(&sub_id).await;
        });

        Ok(rx)
    }

    async fn publish(&self, key: &str, cid: &Cid) -> Result<bool, ResolverError> {
        let (pubkey, tree_name) = Self::parse_key(key)?;

        // Check we own this key
        let my_pubkey = self.pubkey().ok_or(ResolverError::NotAuthorized)?;
        if pubkey != my_pubkey {
            return Err(ResolverError::NotAuthorized);
        }

        let latest_created_at = self
            .latest_existing_created_at(pubkey, &tree_name)
            .await
            .ok()
            .flatten();
        let event = self
            .client
            .sign_event_builder(Self::root_event_builder(&tree_name, cid, latest_created_at))
            .await
            .map_err(|e| ResolverError::Network(e.to_string()))?;

        let client = self.client.clone();
        let event_for_send = event.clone();
        let output =
            await_publish_result(async move { client.send_event(&event_for_send).await }).await?;

        let notify_tx = {
            let mut subs = self.subscriptions.write().await;
            if let Some(sub) = subs.get_mut(key) {
                sub.current_cid = Some(cid.clone());
                sub.latest_created_at = event.created_at;
                sub.latest_event_id = Some(event.id);
                Some(sub.tx.clone())
            } else {
                None
            }
        };
        if let Some(tx) = notify_tx {
            let _ = tx.send(Some(cid.clone())).await;
        }

        Ok(publish_succeeded(output.success.len()))
    }

    async fn publish_shared(
        &self,
        key: &str,
        cid: &Cid,
        share_secret: &[u8],
    ) -> Result<bool, ResolverError> {
        let (pubkey, tree_name) = Self::parse_key(key)?;

        let my_pubkey = self.pubkey().ok_or(ResolverError::NotAuthorized)?;
        if pubkey != my_pubkey {
            return Err(ResolverError::NotAuthorized);
        }

        let mut tags = vec![
            Tag::identifier(tree_name.clone()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec![HASHTREE_LABEL],
            ),
            Tag::custom(TagKind::Custom(TAG_HASH.into()), vec![to_hex(&cid.hash)]),
        ];

        // Mask the key with share_secret (XOR)
        if let Some(key) = cid.key {
            let masked = mask_object_key(&key, share_secret)
                .map_err(|e| ResolverError::InvalidKey(e.to_string()))?;
            let secret = LinkKeyBytes::from_bytes(share_secret)
                .map_err(|e| ResolverError::InvalidKey(e.to_string()))?;
            tags.push(Tag::custom(
                TagKind::Custom(TAG_ENCRYPTED_KEY.into()),
                vec![hex::encode(masked)],
            ));
            tags.push(Tag::custom(
                TagKind::Custom(TAG_KEY_ID.into()),
                vec![secret.key_id()],
            ));
        }

        let created_at = next_replaceable_created_at(
            Timestamp::now(),
            self.latest_existing_created_at(pubkey, &tree_name)
                .await
                .ok()
                .flatten(),
        );
        let event = self
            .client
            .sign_event_builder(
                EventBuilder::new(Kind::Custom(HASHTREE_KIND), "")
                    .tags(tags)
                    .custom_created_at(created_at),
            )
            .await
            .map_err(|e| ResolverError::Network(e.to_string()))?;

        let client = self.client.clone();
        let event_for_send = event.clone();
        let output =
            await_publish_result(async move { client.send_event(&event_for_send).await }).await?;

        let notify_tx = {
            let mut subs = self.subscriptions.write().await;
            if let Some(sub) = subs.get_mut(key) {
                sub.current_cid = Some(cid.clone());
                sub.latest_created_at = event.created_at;
                sub.latest_event_id = Some(event.id);
                Some(sub.tx.clone())
            } else {
                None
            }
        };
        if let Some(tx) = notify_tx {
            let _ = tx.send(Some(cid.clone())).await;
        }

        Ok(publish_succeeded(output.success.len()))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ResolverEntry>, ResolverError> {
        let parts: Vec<&str> = prefix.split('/').collect();
        if parts.is_empty() {
            return Ok(vec![]);
        }

        let npub_str = parts[0];
        let pubkey = PublicKey::from_bech32(npub_str)
            .map_err(|_| ResolverError::InvalidKey(format!("Invalid npub: {}", npub_str)))?;

        // Filter for all hashtree events from this author
        let filter = Filter::new()
            .kinds(hashtree_kinds())
            .author(pubkey)
            .custom_tag(SingleLetterTag::lowercase(Alphabet::L), HASHTREE_LABEL);

        let events = self.fetch_verified_events_from_relays(filter).await?;

        // Deduplicate by d-tag, keeping latest event
        let mut entries_by_d_tag: HashMap<String, &VerifiedEvent> = HashMap::new();

        for event in events.iter() {
            let raw = event.as_event();
            if raw.pubkey != pubkey || !is_hashtree_kind(raw.kind) || !is_hashtree_event(raw) {
                continue;
            }
            upsert_latest_by_d_tag(&mut entries_by_d_tag, event);
        }

        // Convert to entries
        let mut result = Vec::new();
        for (d_tag, event) in entries_by_d_tag {
            if let Some(cid) = self.cid_from_event(event.as_event()) {
                result.push(ResolverEntry {
                    key: format!("{}/{}", npub_str, d_tag),
                    cid,
                });
            }
        }

        Ok(result)
    }

    async fn stop(&self) -> Result<(), ResolverError> {
        let _ = self.client.disconnect().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use std::collections::HashMap;
    use std::net::TcpListener;
    use std::sync::Mutex;
    use tokio::net::TcpStream;
    use tokio::sync::broadcast;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    mod link_visible;

    struct TestRelay {
        port: u16,
        events: Arc<Mutex<Vec<Value>>>,
        shutdown: broadcast::Sender<()>,
    }

    impl TestRelay {
        fn with_events(events: Vec<Event>) -> Self {
            Self::with_events_and_delay(events, Duration::ZERO)
        }

        fn with_events_and_delay(events: Vec<Event>, response_delay: Duration) -> Self {
            Self::with_event_values_and_delay(
                events
                    .into_iter()
                    .map(|event| serde_json::to_value(event).expect("event to value"))
                    .collect(),
                response_delay,
            )
        }

        fn with_event_values_and_delay(events: Vec<Value>, response_delay: Duration) -> Self {
            let stored_events = Arc::new(Mutex::new(events));
            let (shutdown, _) = broadcast::channel(1);

            let std_listener = TcpListener::bind("127.0.0.1:0").expect("bind relay listener");
            let port = std_listener.local_addr().expect("relay local addr").port();
            std_listener
                .set_nonblocking(true)
                .expect("set relay listener nonblocking");

            let relay_events = Arc::clone(&stored_events);
            let shutdown_tx = shutdown.clone();

            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("build relay runtime");

                runtime.block_on(async move {
                    let listener =
                        tokio::net::TcpListener::from_std(std_listener).expect("tokio listener");
                    let mut shutdown_rx = shutdown_tx.subscribe();

                    loop {
                        tokio::select! {
                            _ = shutdown_rx.recv() => break,
                            accepted = listener.accept() => {
                                if let Ok((stream, _)) = accepted {
                                    let relay_events = Arc::clone(&relay_events);
                                    tokio::spawn(async move {
                                        handle_test_relay_connection(
                                            stream,
                                            relay_events,
                                            response_delay,
                                        )
                                        .await;
                                    });
                                }
                            }
                        }
                    }
                });
            });

            std::thread::sleep(Duration::from_millis(100));

            Self {
                port,
                events: stored_events,
                shutdown,
            }
        }

        fn url(&self) -> String {
            format!("ws://127.0.0.1:{}", self.port)
        }

        fn latest_tree_created_at(&self, tree_name: &str) -> Option<u64> {
            self.events
                .lock()
                .expect("relay events")
                .iter()
                .filter(|event| {
                    event.get("kind").and_then(Value::as_u64) == Some(HASHTREE_KIND as u64)
                        && event_tag_matches(event, "d", &[tree_name.to_string()])
                })
                .max_by_key(|event| {
                    (
                        event
                            .get("created_at")
                            .and_then(Value::as_u64)
                            .unwrap_or_default(),
                        event
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    )
                })
                .and_then(|event| event.get("created_at").and_then(Value::as_u64))
        }
    }

    impl Drop for TestRelay {
        fn drop(&mut self) {
            let _ = self.shutdown.send(());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn event_tag_matches(event: &Value, name: &str, accepted: &[String]) -> bool {
        let Some(tags) = event.get("tags").and_then(Value::as_array) else {
            return false;
        };

        tags.iter().any(|tag| {
            let Some(arr) = tag.as_array() else {
                return false;
            };
            if arr.len() < 2 {
                return false;
            }
            let Some(tag_name) = arr.first().and_then(Value::as_str) else {
                return false;
            };
            if tag_name != name {
                return false;
            }
            let Some(tag_value) = arr.get(1).and_then(Value::as_str) else {
                return false;
            };
            accepted.iter().any(|value| value == tag_value)
        })
    }

    fn event_matches_filter(event: &Value, filter: &Value) -> bool {
        let Some(filter_obj) = filter.as_object() else {
            return true;
        };

        if let Some(kinds) = filter_obj.get("kinds").and_then(Value::as_array) {
            let event_kind = event
                .get("kind")
                .and_then(Value::as_i64)
                .unwrap_or_default();
            if !kinds
                .iter()
                .any(|kind| kind.as_i64().is_some_and(|value| value == event_kind))
            {
                return false;
            }
        }

        if let Some(authors) = filter_obj.get("authors").and_then(Value::as_array) {
            let event_author = event
                .get("pubkey")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !authors
                .iter()
                .filter_map(Value::as_str)
                .any(|author| author == event_author)
            {
                return false;
            }
        }

        if let Some(d_values) = filter_obj.get("#d").and_then(Value::as_array) {
            let accepted: Vec<String> = d_values
                .iter()
                .filter_map(|value| value.as_str().map(ToOwned::to_owned))
                .collect();
            if !accepted.is_empty() && !event_tag_matches(event, "d", &accepted) {
                return false;
            }
        }

        if let Some(l_values) = filter_obj.get("#l").and_then(Value::as_array) {
            let accepted: Vec<String> = l_values
                .iter()
                .filter_map(|value| value.as_str().map(ToOwned::to_owned))
                .collect();
            if !accepted.is_empty() && !event_tag_matches(event, "l", &accepted) {
                return false;
            }
        }

        true
    }

    #[tokio::test]
    async fn publish_task_panic_is_reported_as_error() {
        let error = await_publish_result(async move {
            panic!("boom");
            #[allow(unreachable_code)]
            Ok::<(), &'static str>(())
        })
        .await
        .expect_err("panic should be converted to resolver error");

        match error {
            ResolverError::Other(message) => {
                assert!(message.contains("panicked"));
            }
            other => panic!("expected ResolverError::Other, got {other:?}"),
        }
    }

    async fn handle_test_relay_connection(
        stream: TcpStream,
        events: Arc<Mutex<Vec<Value>>>,
        response_delay: Duration,
    ) {
        let ws_stream = match accept_async(stream).await {
            Ok(ws) => ws,
            Err(_) => return,
        };
        let (mut write, mut read) = ws_stream.split();

        while let Some(message) = read.next().await {
            let text = match message {
                Ok(Message::Text(text)) => text,
                Ok(Message::Ping(data)) => {
                    let _ = write.send(Message::Pong(data)).await;
                    continue;
                }
                Ok(Message::Close(_)) => break,
                _ => continue,
            };

            let parsed: Vec<Value> = match serde_json::from_str(&text) {
                Ok(value) => value,
                Err(_) => continue,
            };

            let Some(message_type) = parsed.first().and_then(Value::as_str) else {
                continue;
            };

            match message_type {
                "REQ" => {
                    let Some(sub_id) = parsed.get(1).and_then(Value::as_str) else {
                        continue;
                    };
                    let filters: Vec<Value> = parsed.iter().skip(2).cloned().collect();
                    let snapshot = events.lock().expect("relay events lock").clone();

                    if !response_delay.is_zero() {
                        tokio::time::sleep(response_delay).await;
                    }

                    for event in snapshot {
                        let matched = if filters.is_empty() {
                            true
                        } else {
                            filters
                                .iter()
                                .any(|filter| event_matches_filter(&event, filter))
                        };
                        if matched {
                            let message = serde_json::json!(["EVENT", sub_id, event]);
                            let _ = write.send(Message::Text(message.to_string())).await;
                        }
                    }

                    let eose = serde_json::json!(["EOSE", sub_id]);
                    let _ = write.send(Message::Text(eose.to_string())).await;
                }
                "EVENT" => {
                    let Some(event) = parsed.get(1).cloned() else {
                        continue;
                    };
                    let Some(id) = event
                        .get("id")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                    else {
                        continue;
                    };
                    events.lock().expect("relay events lock").push(event);
                    let ok = serde_json::json!(["OK", id, true, ""]);
                    let _ = write.send(Message::Text(ok.to_string())).await;
                }
                "CLOSE" => {}
                _ => {}
            }
        }
    }

    fn build_hashtree_event(
        keys: &Keys,
        tree_name: &str,
        created_at: u64,
        hash: &str,
        content: &str,
    ) -> Event {
        let tags = vec![
            Tag::identifier(tree_name.to_string()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec![HASHTREE_LABEL.to_string()],
            ),
            Tag::custom(TagKind::Custom(TAG_HASH.into()), vec![hash.to_string()]),
        ];
        EventBuilder::new(Kind::Custom(HASHTREE_KIND), content)
            .tags(tags)
            .custom_created_at(Timestamp::from_secs(created_at))
            .sign_with_keys(keys)
            .unwrap()
    }

    fn tamper_event_hash(event: &Event, hash: &str) -> Event {
        let mut value = serde_json::to_value(event).expect("event to value");
        let tags = value
            .get_mut("tags")
            .and_then(Value::as_array_mut)
            .expect("event tags");
        for tag in tags {
            let Some(tag) = tag.as_array_mut() else {
                continue;
            };
            if tag.first().and_then(Value::as_str) == Some(TAG_HASH) {
                tag[1] = Value::String(hash.to_string());
                break;
            }
        }
        serde_json::from_value(value).expect("tampered event from value")
    }

    #[test]
    fn test_parse_key_valid() {
        // Generate a valid npub for testing
        let keys = Keys::generate();
        let npub = keys.public_key().to_bech32().unwrap();
        let key = format!("{}/mytree", npub);

        let result = NostrRootResolver::parse_key(&key);
        assert!(result.is_ok());
        let (pubkey, tree_name) = result.unwrap();
        assert_eq!(pubkey, keys.public_key());
        assert_eq!(tree_name, "mytree");
    }

    #[test]
    fn test_parse_key_invalid_format() {
        let key = "notvalid";
        let result = NostrRootResolver::parse_key(key);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_key_invalid_npub() {
        let key = "notannpub/mytree";
        let result = NostrRootResolver::parse_key(key);
        assert!(result.is_err());
    }

    #[test]
    fn test_resolve_tie_breaks_with_event_id() {
        let keys = Keys::generate();
        let created_at = 1_700_000_000;

        let event_a = build_hashtree_event(
            &keys,
            "tree",
            created_at,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "a",
        );
        let event_b = build_hashtree_event(
            &keys,
            "tree",
            created_at,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "b",
        );

        let picked = pick_latest_event([&event_a, &event_b]).unwrap();
        let expected = if event_a.id < event_b.id {
            event_a.id
        } else {
            event_b.id
        };
        assert_eq!(picked.id, expected);
    }

    #[test]
    fn test_resolve_shared_tie_breaks_with_event_id() {
        let keys = Keys::generate();
        let created_at = 1_700_000_000;

        let event_old = build_hashtree_event(
            &keys,
            "tree",
            created_at,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "older",
        );
        let event_new = build_hashtree_event(
            &keys,
            "tree",
            created_at,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "newer",
        );

        let mut events = vec![&event_old, &event_new];
        events.sort_by_key(|e| e.id);
        let picked = pick_latest_event(events).unwrap();
        assert_eq!(picked.id, std::cmp::min(event_old.id, event_new.id));
    }

    #[test]
    fn test_subscribe_tie_breaks_with_event_id() {
        let keys = Keys::generate();
        let created_at = Timestamp::from_secs(1_700_000_000);

        let current = build_hashtree_event(
            &keys,
            "tree",
            created_at.as_secs(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "current",
        );
        let candidate = build_hashtree_event(
            &keys,
            "tree",
            created_at.as_secs(),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "candidate",
        );

        let should = is_newer_event(&candidate, current.created_at, Some(current.id));
        assert_eq!(should, candidate.id < current.id);
    }

    #[test]
    fn test_list_dedupe_tie_breaks_with_event_id() {
        let keys = Keys::generate();
        let created_at = 1_700_000_000;

        let first = build_hashtree_event(
            &keys,
            "videos",
            created_at,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "first",
        );
        let second = build_hashtree_event(
            &keys,
            "videos",
            created_at,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "second",
        );

        let first = VerifiedEvent::try_from(first).expect("first event is valid");
        let second = VerifiedEvent::try_from(second).expect("second event is valid");
        let mut by_tag: HashMap<String, &VerifiedEvent> = HashMap::new();
        upsert_latest_by_d_tag(&mut by_tag, &first);
        upsert_latest_by_d_tag(&mut by_tag, &second);

        let selected = by_tag.get("videos").unwrap();
        let expected = if first.id() < second.id() {
            first.id()
        } else {
            second.id()
        };
        assert_eq!(selected.id(), expected);
    }

    #[test]
    fn test_verified_event_rejects_tampered_signature() {
        let keys = Keys::generate();
        let event = build_hashtree_event(
            &keys,
            "videos",
            1_700_000_000,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "",
        );
        let tampered = tamper_event_hash(
            &event,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );

        assert!(VerifiedEvent::try_from(event).is_ok());
        assert!(VerifiedEvent::try_from(tampered).is_err());
    }

    #[tokio::test]
    async fn ingested_root_event_resolves_and_updates_subscription_without_relays() {
        let keys = Keys::generate();
        let npub = keys.public_key().to_bech32().expect("npub");
        let resolver = NostrRootResolver::new(NostrResolverConfig {
            relays: Vec::new(),
            resolve_timeout: Duration::from_millis(50),
            secret_key: None,
        })
        .await
        .expect("relayless resolver");
        let key = format!("{npub}/releases/app");
        let mut subscription = resolver.subscribe(&key).await.expect("subscription");

        assert_eq!(subscription.recv().await, Some(None));
        let event = build_hashtree_event(
            &keys,
            "releases/app",
            1_700_000_000,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "",
        );
        assert!(resolver.ingest_event(event).await.expect("ingest event"));

        let expected = Cid {
            hash: [0xaa; 32],
            key: None,
        };
        assert_eq!(
            resolver.resolve(&key).await.expect("resolve"),
            Some(expected.clone())
        );
        assert_eq!(subscription.recv().await, Some(Some(expected)));
    }

    #[tokio::test]
    async fn ingested_root_event_rejects_tampering_and_keeps_newest_replaceable() {
        let keys = Keys::generate();
        let npub = keys.public_key().to_bech32().expect("npub");
        let resolver = NostrRootResolver::new(NostrResolverConfig {
            relays: Vec::new(),
            resolve_timeout: Duration::from_millis(50),
            secret_key: None,
        })
        .await
        .expect("relayless resolver");
        let older = build_hashtree_event(
            &keys,
            "releases/app",
            1_700_000_000,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "",
        );
        let newer = build_hashtree_event(
            &keys,
            "releases/app",
            1_700_000_001,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "",
        );
        let tampered = tamper_event_hash(
            &newer,
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        );

        assert!(resolver.ingest_event(newer).await.expect("newer"));
        assert!(!resolver.ingest_event(older).await.expect("older"));
        assert!(resolver.ingest_event(tampered).await.is_err());
        assert_eq!(
            resolver
                .resolve(&format!("{npub}/releases/app"))
                .await
                .expect("resolve")
                .expect("root")
                .hash,
            [0xbb; 32]
        );
    }

    #[test]
    fn test_root_selection_ignores_invalid_newer_event() {
        let keys = Keys::generate();
        let valid_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let signed_newer = build_hashtree_event(
            &keys,
            "videos",
            1_700_000_010,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "",
        );
        let invalid_newer = tamper_event_hash(
            &signed_newer,
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        );
        let valid_older = build_hashtree_event(&keys, "videos", 1_700_000_000, valid_hash, "");

        let verified = verify_events(vec![invalid_newer, valid_older.clone()]);
        let selected = pick_latest_verified_event(
            verified
                .iter()
                .filter(|event| is_matching_tree_event_for(event, keys.public_key(), "videos")),
        )
        .expect("valid older event should remain selectable");

        let other_keys = Keys::generate();
        let spoofed_newer = build_hashtree_event(
            &other_keys,
            "videos",
            1_700_000_020,
            "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            "",
        );
        let mixed = verify_events(vec![spoofed_newer, valid_older.clone()]);
        let filtered = pick_latest_verified_event(
            mixed
                .iter()
                .filter(|event| is_matching_tree_event_for(event, keys.public_key(), "videos")),
        )
        .expect("legitimate author event should win over spoofed other author");
        assert_eq!(filtered.id(), valid_older.id);

        assert_eq!(selected.id(), valid_older.id);
        assert_eq!(
            NostrRootResolver::cid_from_event_with_keys(selected.as_event(), None),
            Some(Cid {
                hash: from_hex(valid_hash).unwrap(),
                key: None,
            })
        );
    }

    #[test]
    fn test_publish_bumps_replaceable_timestamp_past_existing_event() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        runtime.block_on(async {
            let keys = Keys::generate();
            let npub = keys.public_key().to_bech32().expect("npub");
            let key = format!("{npub}/tree");
            let stale_created_at = Timestamp::now().as_secs().saturating_add(30);
            let stale = build_hashtree_event(
                &keys,
                "tree",
                stale_created_at,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "stale",
            );
            let relay = TestRelay::with_events(vec![stale]);
            let resolver = NostrRootResolver::new(NostrResolverConfig {
                relays: vec![relay.url()],
                resolve_timeout: Duration::from_secs(2),
                secret_key: Some(keys.clone()),
            })
            .await
            .expect("resolver");

            let cid = Cid {
                hash: [0x22; 32],
                key: None,
            };
            let published = resolver.publish(&key, &cid).await.expect("publish");
            assert!(published);

            let resolved = resolver
                .resolve(&key)
                .await
                .expect("resolve")
                .expect("published cid");
            assert_eq!(resolved, cid);
            assert!(
                relay
                    .latest_tree_created_at("tree")
                    .is_some_and(|created_at| created_at > stale_created_at),
                "publish should advance created_at beyond the existing replaceable event"
            );
            resolver.stop().await.expect("stop resolver");
        });
    }

    #[test]
    fn test_resolve_succeeds_when_some_relays_fail() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        runtime.block_on(async {
            let keys = Keys::generate();
            let tree_name = "video";
            let hash = "c94a1b5bde1d7a32b96df53086a27f4385a631e1e39a5aac97589d20c49c5022";
            let event = build_hashtree_event(&keys, tree_name, 1_774_517_172, hash, "");
            let good_relay = TestRelay::with_events(vec![event]);
            let bad_relay = "ws://127.0.0.1:9".to_string();

            let resolver = NostrRootResolver::new(NostrResolverConfig {
                relays: vec![bad_relay, good_relay.url()],
                resolve_timeout: Duration::from_millis(400),
                secret_key: None,
            })
            .await
            .expect("create resolver");

            let key = format!("{}/{}", keys.public_key().to_bech32().unwrap(), tree_name);
            let resolved = resolver
                .resolve(&key)
                .await
                .expect("resolve via healthy relay");

            assert_eq!(
                resolved,
                Some(Cid {
                    hash: from_hex(hash).unwrap(),
                    key: None,
                })
            );
        });
    }

    #[test]
    fn test_resolve_returns_after_quick_quorum() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        runtime.block_on(async {
            let keys = Keys::generate();
            let tree_name = "video";
            let hash = "c94a1b5bde1d7a32b96df53086a27f4385a631e1e39a5aac97589d20c49c5022";
            let event = build_hashtree_event(&keys, tree_name, 1_774_517_172, hash, "");
            let quick_hit = TestRelay::with_events(vec![event]);
            let quick_empty = TestRelay::with_events(Vec::new());
            let slow_empty =
                TestRelay::with_events_and_delay(Vec::new(), Duration::from_millis(1200));

            let resolver = NostrRootResolver::new(NostrResolverConfig {
                relays: vec![quick_hit.url(), quick_empty.url(), slow_empty.url()],
                resolve_timeout: Duration::from_millis(1500),
                secret_key: None,
            })
            .await
            .expect("create resolver");

            let key = format!("{}/{}", keys.public_key().to_bech32().unwrap(), tree_name);
            let started = std::time::Instant::now();
            let resolved = resolver
                .resolve(&key)
                .await
                .expect("resolve from quick quorum");

            assert_eq!(
                resolved,
                Some(Cid {
                    hash: from_hex(hash).unwrap(),
                    key: None,
                })
            );
            assert!(
                started.elapsed() < Duration::from_millis(800),
                "resolve waited too long: {:?}",
                started.elapsed()
            );
        });
    }

    #[test]
    fn test_resolve_uses_soft_deadline_for_partial_results() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime");

        runtime.block_on(async {
            let keys = Keys::generate();
            let tree_name = "video";
            let hash = "c94a1b5bde1d7a32b96df53086a27f4385a631e1e39a5aac97589d20c49c5022";
            let event = build_hashtree_event(&keys, tree_name, 1_774_517_172, hash, "");
            let quick_hit = TestRelay::with_events(vec![event]);
            let slow_empty_a = TestRelay::with_events_and_delay(Vec::new(), Duration::from_secs(5));
            let slow_empty_b = TestRelay::with_events_and_delay(Vec::new(), Duration::from_secs(5));

            let resolver = NostrRootResolver::new(NostrResolverConfig {
                relays: vec![quick_hit.url(), slow_empty_a.url(), slow_empty_b.url()],
                resolve_timeout: Duration::from_secs(6),
                secret_key: None,
            })
            .await
            .expect("create resolver");

            let key = format!("{}/{}", keys.public_key().to_bech32().unwrap(), tree_name);
            let started = std::time::Instant::now();
            let resolved = resolver
                .resolve(&key)
                .await
                .expect("resolve from partial results");

            assert_eq!(
                resolved,
                Some(Cid {
                    hash: from_hex(hash).unwrap(),
                    key: None,
                })
            );
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "resolve missed the soft deadline: {:?}",
                started.elapsed()
            );
        });
    }

    #[test]
    fn test_open_resolve_reobserves_root_and_removes_each_subscription() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let keys = Keys::generate();
            let hash = "c94a1b5bde1d7a32b96df53086a27f4385a631e1e39a5aac97589d20c49c5022";
            let relay = TestRelay::with_events(vec![build_hashtree_event(
                &keys,
                "tap.git",
                1_774_517_172,
                hash,
                "",
            )]);
            let resolver = NostrRootResolver::new(NostrResolverConfig {
                relays: vec![relay.url()],
                ..Default::default()
            })
            .await
            .unwrap();
            let key = format!("{}/tap.git", keys.public_key().to_bech32().unwrap());
            // The second lookup must observe the relay response even though the
            // SDK has already seen this exact event on the first subscription.
            for _ in 0..2 {
                assert_eq!(
                    resolver
                        .resolve_open(&key, Duration::from_secs(1))
                        .await
                        .unwrap(),
                    Cid {
                        hash: from_hex(hash).unwrap(),
                        key: None
                    }
                );
                assert!(resolver.client.subscriptions().await.is_empty());
            }
            resolver.stop().await.unwrap();
        });
    }

    #[tokio::test]
    async fn test_ready_resolve_reobserves_and_removes_its_subscription() {
        let keys = Keys::generate();
        let root = Cid::public([6; 32]);
        let relay = TestRelay::with_events(vec![NostrRootResolver::root_event_builder(
            "ready", &root, None,
        )
        .sign_with_keys(&keys)
        .unwrap()]);
        let resolver = NostrRootResolver::new(NostrResolverConfig {
            relays: vec![relay.url()],
            ..Default::default()
        })
        .await
        .unwrap();
        let key = format!("{}/ready", keys.public_key().to_bech32().unwrap());
        for _ in 0..2 {
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                resolver.resolve_ready(&key, Duration::from_secs(10)),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(result, root);
            assert!(resolver.client.subscriptions().await.is_empty());
        }
        let missing = format!("{}/missing", keys.public_key().to_bech32().unwrap());
        assert!(resolver
            .resolve_ready(&missing, Duration::from_millis(100))
            .await
            .is_err());
        assert!(resolver.client.subscriptions().await.is_empty());
        resolver.stop().await.unwrap();
    }

    #[test]
    fn publish_succeeded_requires_at_least_one_successful_relay() {
        assert!(!publish_succeeded(0));
        assert!(publish_succeeded(1));
        assert!(publish_succeeded(2));
    }

    #[tokio::test]
    async fn dropped_subscription_unsubscribes_and_slow_subscriber_does_not_hold_lock() {
        let keys = Keys::generate();
        let relay = TestRelay::with_events(vec![]);
        let resolver = NostrRootResolver::new(NostrResolverConfig {
            relays: vec![relay.url()],
            resolve_timeout: Duration::from_secs(2),
            ..Default::default()
        })
        .await
        .unwrap();
        let npub = keys.public_key().to_bech32().unwrap();
        let key_a = format!("{npub}/slow-a");
        let key_b = format!("{npub}/fast-b");

        let rx_a = resolver.subscribe(&key_a).await.unwrap();
        let mut rx_b = resolver.subscribe(&key_b).await.unwrap();
        let _ = rx_b.recv().await; // initial None

        // Drop rx_a and wait briefly for background task to unsubscribe cleanly.
        drop(rx_a);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while resolver.subscriptions.read().await.contains_key(&key_a)
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!resolver.subscriptions.read().await.contains_key(&key_a));

        // Fill key_b's channel (capacity 16) via ingest_event and verify another
        // task can still acquire subscriptions.read() while a 17th send awaits.
        let mut t = 1_700_000_000u64;
        for i in 0..16u8 {
            t += 1;
            let event =
                NostrRootResolver::root_event_builder("fast-b", &Cid::public([i + 1; 32]), None)
                    .custom_created_at(Timestamp::from(t))
                    .sign_with_keys(&keys)
                    .unwrap();
            resolver.ingest_event(event).await.unwrap();
        }
        // 17th event will block on bounded channel send, but MUST NOT hold subscriptions lock.
        t += 1;
        let event17 = NostrRootResolver::root_event_builder("fast-b", &Cid::public([99; 32]), None)
            .custom_created_at(Timestamp::from(t))
            .sign_with_keys(&keys)
            .unwrap();
        let resolver = Arc::new(resolver);
        let r_clone = Arc::clone(&resolver);
        let ingest_task = tokio::spawn(async move { r_clone.ingest_event(event17).await.unwrap() });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let acquired =
            tokio::time::timeout(Duration::from_millis(200), resolver.subscriptions.read()).await;
        assert!(
            acquired.is_ok(),
            "subscriptions lock must not be held while awaiting slow subscriber send"
        );
        drop(acquired);
        // Drain rx_b so ingest_task completes cleanly.
        for _ in 0..17 {
            let _ = rx_b.recv().await;
        }
        ingest_task.await.unwrap();
        drop(rx_b);
        resolver.stop().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "benchmark for NostrRootResolver multi-relay duplicate event list()"]
    async fn bench_resolver_multi_relay_list() {
        let keys = Keys::generate();
        let events: Vec<Event> = (0..100usize)
            .map(|i| {
                let mut hash = [0u8; 32];
                hash[..8].copy_from_slice(&(i as u64).to_le_bytes());
                NostrRootResolver::root_event_builder(
                    &format!("tree-{i:03}"),
                    &Cid::public(hash),
                    None,
                )
                .sign_with_keys(&keys)
                .unwrap()
            })
            .collect();
        // 4 relays each returning the same 100 signed events
        let relays: Vec<TestRelay> = (0..4)
            .map(|_| TestRelay::with_events(events.clone()))
            .collect();
        let resolver = NostrRootResolver::new(NostrResolverConfig {
            relays: relays.iter().map(TestRelay::url).collect(),
            resolve_timeout: Duration::from_secs(5),
            ..Default::default()
        })
        .await
        .unwrap();
        let npub = keys.public_key().to_bech32().unwrap();
        let t0 = std::time::Instant::now();
        for _ in 0..5 {
            let listed = resolver.list(&npub).await.unwrap();
            assert_eq!(listed.len(), 100);
        }
        let list_5x_ms = t0.elapsed().as_secs_f64() * 1000.0;
        resolver.stop().await.unwrap();
        println!("BENCH_RESOLVER list_4relays_100events_5x_ms={list_5x_ms:.2}");
    }

    #[tokio::test]
    async fn resolve_author_blossom_servers_selects_latest_verified_and_sanitizes() {
        let author = Keys::generate();
        let other = Keys::generate();

        let older = EventBuilder::new(Kind::Custom(BLOSSOM_SERVER_LIST_KIND), "")
            .tags([Tag::custom(
                TagKind::Custom("server".into()),
                ["https://old.example.com/"],
            )])
            .custom_created_at(Timestamp::from(100))
            .sign_with_keys(&author)
            .unwrap();
        let newer = EventBuilder::new(Kind::Custom(BLOSSOM_SERVER_LIST_KIND), "")
            .tags([
                Tag::custom(
                    TagKind::Custom("server".into()),
                    ["https://img.sprovoost.nl/"],
                ),
                Tag::custom(TagKind::Custom("server".into()), ["http://127.0.0.1:8080/"]),
                Tag::custom(TagKind::Custom("server".into()), ["https://192.168.1.2/"]),
            ])
            .custom_created_at(Timestamp::from(200))
            .sign_with_keys(&author)
            .unwrap();
        let spoofed = EventBuilder::new(Kind::Custom(BLOSSOM_SERVER_LIST_KIND), "")
            .tags([Tag::custom(
                TagKind::Custom("server".into()),
                ["https://evil.example.com/"],
            )])
            .custom_created_at(Timestamp::from(300))
            .sign_with_keys(&other)
            .unwrap();

        let relay = TestRelay::with_events(vec![older, spoofed, newer]);
        let resolver = NostrRootResolver::new(NostrResolverConfig {
            relays: vec![relay.url()],
            resolve_timeout: Duration::from_secs(2),
            ..Default::default()
        })
        .await
        .unwrap();

        let npub = author.public_key().to_bech32().unwrap();
        let prod = resolver
            .resolve_author_blossom_servers(&format!("{npub}/bitcoin"), Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(prod, vec!["https://img.sprovoost.nl"]);

        let with_loopback = resolver
            .resolve_author_blossom_servers_with_options(&npub, Duration::from_secs(2), true)
            .await
            .unwrap();
        assert_eq!(
            with_loopback,
            vec!["https://img.sprovoost.nl", "http://127.0.0.1:8080"]
        );

        resolver.stop().await.unwrap();
    }

    #[tokio::test]
    async fn publish_blossom_servers_merges_existing_supports_replace_and_rejects_empty() {
        let author = Keys::generate();
        let future_created_at = Timestamp::from(Timestamp::now().as_secs() + 120);
        let existing_servers = [
            "https://s1.example.com/",
            "https://s2.example.com/",
            "https://s3.example.com/",
            "https://s4.example.com/",
            "https://s5.example.com/",
            "https://s6.example.com/",
            "https://s7.example.com/",
            "http://127.0.0.1:8080/",
        ];
        let existing_event = EventBuilder::new(Kind::Custom(BLOSSOM_SERVER_LIST_KIND), "")
            .tags(
                existing_servers
                    .iter()
                    .map(|url| Tag::custom(TagKind::Custom("server".into()), [*url])),
            )
            .custom_created_at(future_created_at)
            .sign_with_keys(&author)
            .unwrap();

        let relay = TestRelay::with_events(vec![existing_event]);
        let resolver = NostrRootResolver::new(NostrResolverConfig {
            relays: vec![relay.url()],
            resolve_timeout: Duration::from_secs(2),
            secret_key: Some(author.clone()),
            ..Default::default()
        })
        .await
        .unwrap();

        // Merge-safe publish preserves all 7 existing public HTTPS servers (> read cap of 6),
        // drops loopback/private URLs, appends new sanitized server, and advances created_at.
        let published = resolver
            .publish_blossom_servers(
                &[
                    "https://img.sprovoost.nl/".to_string(),
                    "https://s2.example.com".to_string(),
                    "https://192.168.1.10".to_string(),
                ],
                false,
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert!(published.published);
        assert_eq!(published.merged_existing_count, 7);
        assert_eq!(
            published.servers,
            vec![
                "https://s1.example.com",
                "https://s2.example.com",
                "https://s3.example.com",
                "https://s4.example.com",
                "https://s5.example.com",
                "https://s6.example.com",
                "https://s7.example.com",
                "https://img.sprovoost.nl",
            ]
        );

        let latest_stored_created_at = relay
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                e.get("kind").and_then(Value::as_u64) == Some(BLOSSOM_SERVER_LIST_KIND as u64)
            })
            .filter_map(|e| e.get("created_at").and_then(Value::as_u64))
            .max()
            .unwrap();
        assert_eq!(latest_stored_created_at, future_created_at.as_secs() + 1);

        // Replace mode overwrites the list intentionally.
        let replaced = resolver
            .publish_blossom_servers(
                &["https://img.sprovoost.nl/".to_string()],
                true,
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert!(replaced.published);
        assert_eq!(replaced.merged_existing_count, 0);
        assert_eq!(replaced.servers, vec!["https://img.sprovoost.nl"]);

        // Empty publish without replace must fail rather than wipe an empty list.
        let empty_relay = TestRelay::with_events(vec![]);
        let empty_resolver = NostrRootResolver::new(NostrResolverConfig {
            relays: vec![empty_relay.url()],
            resolve_timeout: Duration::from_millis(200),
            secret_key: Some(author.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
        let err = empty_resolver
            .publish_blossom_servers(
                &["http://127.0.0.1:8080".to_string()],
                false,
                Duration::from_millis(200),
            )
            .await
            .expect_err("non-replace publish with no valid servers should fail");
        assert!(matches!(err, ResolverError::InvalidKey(_)));

        empty_resolver.stop().await.unwrap();
        resolver.stop().await.unwrap();
    }
}
