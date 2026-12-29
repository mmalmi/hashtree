//! Standalone root observations through the same event buses as the daemon.
use super::*;
use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use hashtree_client::{BlobStore, ClientConfig};
use hashtree_core::{
    collect_hashes, nhash_decode, nhash_encode_full, sha256, Hash, HashTree, HashTreeConfig,
    NHashData, TreeVisibility,
};
use hashtree_fs::FsBlobStore;
use hashtree_nostr::parse_verified_hashtree_root_event;
use hashtree_nostr_pubsub::{
    EventIndexCheckpoint, HashtreeNostrBoundedEventCache, HashtreeNostrIndexEventBus,
};
use nostr_pubsub::*;
use nostr_pubsub_relay::RelayEventBus;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const MAX_ROOT_EVENTS: usize = 256;
const ROOT_CACHE_DIR: &str = "git-root-events";
const MAX_ROOT_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const RELAY_INDEX_LIMIT: usize = 8;
const INDEX_READ_CONCURRENCY: usize = 8;

#[derive(Default)]
struct Observation {
    events: Vec<Event>,
    incomplete: bool,
    /// At least one relay finished sending stored events for every filter.
    /// Subscribing also succeeds for relays that cannot be reached.
    answered: bool,
}

struct VerifiedSources;
#[async_trait]
impl PubsubPolicy for VerifiedSources {
    async fn check_event(&self, _: EventPolicyContext<'_>) -> nostr_pubsub::Result<PolicyDecision> {
        Ok(PolicyDecision::allow_with_priority(0))
    }
    async fn check_source(
        &self,
        context: SourcePolicyContext<'_>,
    ) -> nostr_pubsub::Result<PolicyDecision> {
        Ok(PolicyDecision::allow_with_priority(
            context.candidate.priority,
        ))
    }
}

// An unavailable index must not hold up independent index or relay results.
struct BoundedReader {
    bus: Arc<dyn EventBus>,
    read_slots: Arc<tokio::sync::Semaphore>,
    window: Duration,
}

#[async_trait]
impl EventBus for BoundedReader {
    async fn publish(
        &self,
        event: VerifiedEvent,
        source: EventSource,
    ) -> nostr_pubsub::Result<PublishReport> {
        tokio::time::timeout(self.window, self.bus.publish(event, source))
            .await
            .map_err(|_| PubsubError::Storage("repository event cache write timed out".into()))?
    }

    async fn query(
        &self,
        filters: Vec<Filter>,
        options: QueryOptions,
    ) -> nostr_pubsub::Result<QueryReport> {
        tokio::time::timeout(self.window, async {
            let _permit = self
                .read_slots
                .acquire()
                .await
                .map_err(|error| PubsubError::Storage(error.to_string()))?;
            self.bus.query(filters, options).await
        })
        .await
        .map_err(|_| PubsubError::Storage("repository event index read timed out".into()))?
    }
}

struct HeadCheckpoint(PathBuf);
impl EventIndexCheckpoint for HeadCheckpoint {
    fn commit(&self, root: Option<&Cid>) -> nostr_pubsub::Result<()> {
        let Some(root) = root else {
            return Ok(());
        };
        let encoded = nhash_encode_full(&NHashData {
            hash: root.hash,
            decrypt_key: root.key,
        })
        .map_err(|e| PubsubError::Storage(e.to_string()))?;
        let temporary = self.0.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&temporary, encoded)
            .and_then(|_| std::fs::rename(&temporary, &self.0))
            .map_err(|e| PubsubError::Storage(e.to_string()))
    }
}

async fn read_cache_head(cache_dir: &Path) -> Option<Cid> {
    match tokio::fs::read_to_string(cache_dir.join("head.nhash")).await {
        Ok(value) => match nhash_decode(value.trim()) {
            Ok(decoded) => Some(Cid {
                hash: decoded.hash,
                key: decoded.decrypt_key,
            }),
            Err(error) => {
                warn!(%error, "Ignoring invalid repository event cache head");
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            warn!(%error, "Repository event cache head unavailable");
            None
        }
    }
}

/// Every block the cached head needs. Fails if one is not intact on disk: a
/// query can mistake an absent index block for an absent event.
async fn cached_head_blocks(store: Arc<FsBlobStore>, head: &Cid) -> Result<HashSet<Hash>> {
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let blocks = collect_hashes(&tree, head, 1).await?;
    for hash in &blocks {
        let block = store
            .get_sync(hash)?
            .context("repository event cache is missing a block")?;
        ensure!(
            sha256(&block) == *hash,
            "repository event cache has a corrupt block"
        );
    }
    Ok(blocks)
}

/// Trim the repository event cache under `data_dir` to its size limit, oldest
/// blobs first, and return the bytes freed. Events the current head still uses
/// can be the oldest blobs here, so they are kept.
pub async fn trim_root_event_cache(data_dir: &Path) -> Result<u64> {
    trim_cache(&data_dir.join(ROOT_CACHE_DIR)).await
}

async fn trim_cache(cache_dir: &Path) -> Result<u64> {
    let blobs = cache_dir.join("blobs");
    if !blobs.is_dir() {
        return Ok(0);
    }
    let store = Arc::new(FsBlobStore::with_max_bytes(&blobs, MAX_ROOT_CACHE_BYTES)?);
    if FsBlobStore::stats(&store)?.total_bytes <= MAX_ROOT_CACHE_BYTES {
        return Ok(0);
    }
    let retained = match read_cache_head(cache_dir).await {
        // A damaged head is unusable, so nothing is worth keeping for it.
        Some(head) => cached_head_blocks(store.clone(), &head)
            .await
            .unwrap_or_default(),
        None => HashSet::new(),
    };
    Ok(store.evict_if_needed_retaining(&retained)?)
}

/// A cache namespace owned by the Git reader, independent of daemon databases.
pub(super) struct RootLookup {
    cache_dir: PathBuf,
    transport: ClientConfig,
}

impl RootLookup {
    pub(super) fn new(config: &Config, daemon_url: Option<String>, local_only: bool) -> Self {
        Self {
            cache_dir: PathBuf::from(&config.storage.data_dir).join(ROOT_CACHE_DIR),
            transport: ClientConfig {
                daemon_url,
                local_only,
                relays: Vec::new(),
                read_servers: config.blossom.all_read_servers(),
                discover_author_servers: config.blossom.discover_author_servers,
                resolve_window: Duration::from_secs(3),
                request_timeout: Duration::from_secs(2),
            },
        }
    }

    fn store(&self) -> Result<Arc<BlobStore>> {
        Ok(Arc::new(BlobStore::new(
            &self.cache_dir.join("blobs"),
            self.transport.clone(),
        )?))
    }

    fn event_cache(
        &self,
        store: Arc<BlobStore>,
        head: Option<Cid>,
    ) -> Arc<HashtreeNostrBoundedEventCache<BlobStore>> {
        Arc::new(
            HashtreeNostrBoundedEventCache::new(
                store,
                head,
                EventSource::local_index("git-root-cache"),
                EventRetentionPolicy::new(
                    MAX_ROOT_EVENTS,
                    vec![Filter::new().kinds(hashtree_root_kinds())],
                ),
            )
            .with_checkpoint(Arc::new(HeadCheckpoint(self.cache_dir.join("head.nhash")))),
        )
    }

    async fn check_cached_head(&self) -> Result<()> {
        if let Some(head) = read_cache_head(&self.cache_dir).await {
            let store = Arc::new(FsBlobStore::new(self.cache_dir.join("blobs"))?);
            cached_head_blocks(store, &head).await?;
        }
        Ok(())
    }

    /// Persist a verified root event in the local git-root-events cache so
    /// immediate follow-up pushes or CAS retries see it even before slower
    /// relays or daemons catch up.
    pub(super) async fn remember_event(&self, event: &Event) {
        let store = match self.store() {
            Ok(store) => store,
            Err(error) => {
                warn!(%error, "Could not open repository event cache to remember published root");
                return;
            }
        };
        let head = read_cache_head(&self.cache_dir).await;
        let cache = BoundedReader {
            bus: self.event_cache(store, head),
            window: Duration::from_secs(2),
            read_slots: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let verified = match VerifiedEvent::try_from(event.clone()) {
            Ok(verified) => verified,
            Err(error) => {
                warn!(%error, "Could not verify root event for local repository cache");
                return;
            }
        };
        if let Err(error) = cache
            .publish(verified, EventSource::local_index("git-root-publish"))
            .await
        {
            warn!(%error, "Could not persist published repository root event to local cache");
            return;
        }
        if let Err(error) = trim_cache(&self.cache_dir).await {
            warn!(%error, "Could not trim repository event cache after publish");
        }
    }

    /// Query only the local git-root-events cache without touching relays.
    pub(super) async fn query_local_cache(&self, filter: Filter) -> Option<Vec<Event>> {
        let head = read_cache_head(&self.cache_dir).await?;
        let store = self.store().ok()?;
        let reader = BoundedReader {
            bus: self.event_cache(store, Some(head)),
            window: Duration::from_secs(1),
            read_slots: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let report = reader
            .query(
                vec![filter.clone()],
                QueryOptions {
                    limit: Some(MAX_ROOT_EVENTS),
                },
            )
            .await
            .ok()?;
        let mut events: Vec<Event> = report
            .events
            .into_iter()
            .map(|e| e.event.into_event())
            .filter(|e| filter.match_event(e, Default::default()))
            .collect();
        events.sort_by_key(|e| (e.created_at, e.id));
        Some(events)
    }

    #[cfg(test)]
    pub(super) async fn query(
        &self,
        filter: Filter,
        relays: &[String],
        window: Duration,
    ) -> Result<Vec<Event>> {
        let (events, _) = self
            .query_with_extra_filter(filter, None, relays, window)
            .await?;
        Ok(events)
    }

    pub(super) async fn query_with_extra_filter(
        &self,
        filter: Filter,
        extra_filter: Option<Filter>,
        relays: &[String],
        window: Duration,
    ) -> Result<(Vec<Event>, Vec<Event>)> {
        let mut filters = vec![filter.clone()];
        if let Some(extra) = extra_filter.as_ref() {
            filters.push(extra.clone());
        }
        filters.extend(index_filters(RELAY_INDEX_LIMIT));
        let mut cached_filters = vec![filter.clone()];
        if let Some(extra) = extra_filter.as_ref() {
            cached_filters.push(extra.clone());
        }
        cached_filters.extend(index_filters(MAX_ROOT_EVENTS));
        let read_slots = Arc::new(tokio::sync::Semaphore::new(INDEX_READ_CONCURRENCY));

        // Observe relays and read the cache concurrently. EOSE does not close a live observation;
        // late roots and updates remain eligible through the explicit window.
        let (local, live) = tokio::join!(
            async {
                let store = self.store()?;
                let head = read_cache_head(&self.cache_dir).await;
                let reader = BoundedReader {
                    bus: self.event_cache(store.clone(), head),
                    window,
                    read_slots: read_slots.clone(),
                };
                let result = reader
                    .query(
                        cached_filters,
                        QueryOptions {
                            limit: Some(MAX_ROOT_EVENTS),
                        },
                    )
                    .await;
                // The query may have fetched missing blocks again, so check after it.
                let intact = self.check_cached_head().await;
                Ok::<_, anyhow::Error>((store, reader, result, intact))
            },
            observe_relays(relays, filters.clone(), window),
        );
        let mut failures = Vec::new();
        let live_relays_observed = matches!(
            &live,
            Ok(observation) if observation.answered && !observation.incomplete
        );
        let mut observed = match live {
            Ok(observation) => {
                if observation.incomplete {
                    failures.push("repository root observation budget exceeded".into());
                }
                observation.events
            }
            Err(error) => {
                failures.push(error.to_string());
                Vec::new()
            }
        };
        let local = local.map(|(store, mut cache, cached, intact)| {
            let damaged = intact.is_err();
            let errors = [
                cached.as_ref().err().map(ToString::to_string),
                intact.err().map(|error| format!("{error:#}")),
            ];
            for error in errors.into_iter().flatten() {
                // The cache holds copies of public events. Once relays have
                // answered, failing to read it is only a cache miss.
                if live_relays_observed {
                    warn!(%error, "Repository event cache unreadable; continuing without it");
                } else {
                    failures.push(error);
                }
            }
            if let Ok(report) = cached {
                observed.extend(report.events.into_iter().map(|e| e.event.into_event()));
            }
            if damaged && live_relays_observed {
                if let Err(error) = std::fs::remove_file(self.cache_dir.join("head.nhash")) {
                    warn!(%error, "Could not drop the damaged repository event cache head");
                }
                cache.bus = self.event_cache(store.clone(), None);
            }
            (store, cache)
        });

        // Publishers curate independent indexes. They are not ordered replicas
        // and need not be the author of the requested repository.
        match local {
            Ok((store, cache)) => {
                let mut router = NostrPubsubRouter::new(Arc::new(VerifiedSources));
                let mut queried = HashMap::<_, String>::new();
                let mut author_datasets = HashSet::<String>::new();
                let requested_author = |publisher: &PublicKey| {
                    filter
                        .authors
                        .as_ref()
                        .is_some_and(|authors| authors.contains(publisher))
                };
                for (name, (publisher, root)) in index_roots(observed.clone()) {
                    let key = (root.hash, root.key);
                    if let Some(existing_dataset) = queried.get(&key) {
                        if requested_author(&publisher) {
                            author_datasets.insert(existing_dataset.clone());
                        }
                        continue;
                    }
                    let dataset_id = format!("index:{name}");
                    if requested_author(&publisher) {
                        author_datasets.insert(dataset_id.clone());
                    }
                    queried.insert(key, dataset_id.clone());
                    let bus = Arc::new(HashtreeNostrIndexEventBus::new(
                        store.clone(),
                        Some(root),
                        EventSource::local_index(&name),
                    ));
                    router = router.with_query_source(RouterQuerySource::new(
                        bus.source_route(dataset_id)?,
                        Arc::new(BoundedReader {
                            bus,
                            window,
                            read_slots: read_slots.clone(),
                        }),
                    ));
                }
                let report = router
                    .query_with_context(
                        vec![filter.clone()],
                        RoutedQueryOptions {
                            query: QueryOptions {
                                limit: Some(MAX_ROOT_EVENTS),
                            },
                        },
                        None,
                        None,
                    )
                    .await?;
                for attempt in report.attempts {
                    if let RouteAttemptOutcome::Failure { message } = attempt.outcome {
                        if author_datasets.contains(&attempt.dataset_id) || !live_relays_observed {
                            failures.push(message);
                        } else {
                            warn!(
                                error = %message,
                                dataset = %attempt.dataset_id,
                                "Third-party repository event index unavailable; skipping"
                            );
                        }
                    }
                }
                observed.extend(report.events.into_iter().map(|e| e.event.into_event()));
                let unique = observed
                    .iter()
                    .map(|event| (event.id, event))
                    .collect::<BTreeMap<_, _>>();
                for event in unique.into_values() {
                    if let Err(error) = cache
                        .publish(
                            event.clone().try_into()?,
                            EventSource::local_index("git-root-observation"),
                        )
                        .await
                    {
                        warn!(%error, "Could not retain repository events for offline lookup");
                        break;
                    }
                }
                if let Err(error) = trim_cache(&self.cache_dir).await {
                    warn!(%error, "Could not trim repository event cache");
                }
            }
            Err(error) => failures.push(error.to_string()),
        }
        let extra_events = match extra_filter.as_ref() {
            Some(extra) => observed
                .iter()
                .filter(|e| extra.match_event(e, Default::default()))
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        observed.retain(|e| filter.match_event(e, Default::default()));
        for error in &failures {
            warn!(%error, "Repository root source unavailable; observation may be incomplete");
        }
        if observed.is_empty() && !failures.is_empty() {
            return Err(RootObservationIncomplete(failures.join("; ")).into());
        }
        Ok((observed, extra_events))
    }
}

async fn observe_relays(
    relays: &[String],
    filters: Vec<Filter>,
    window: Duration,
) -> Result<Observation> {
    if relays.is_empty() {
        return Ok(Observation::default());
    }
    let bus = RelayEventBus::new(relays.iter().cloned(), window).await?;
    let result = observe(&bus, filters, window).await;
    bus.client().disconnect().await;
    result
}

fn index_filters(limit: usize) -> Vec<Filter> {
    vec![
        Filter::new()
            .kind(Kind::Custom(KIND_HASHTREE_ROOT))
            .identifier("nostr-event-index")
            .limit(limit),
        Filter::new()
            .kind(Kind::Custom(KIND_HASHTREE_ROOT))
            .custom_tag(SingleLetterTag::lowercase(Alphabet::L), "nostr-event-index")
            .limit(limit),
    ]
}

fn index_roots(events: Vec<Event>) -> BTreeMap<String, (PublicKey, Cid)> {
    let mut latest = BTreeMap::<String, (Timestamp, EventId, PublicKey, Cid)>::new();
    for event in events {
        let Ok(Some(parsed)) = parse_verified_hashtree_root_event(&event) else {
            continue;
        };
        if !(parsed.tree_name == "nostr-event-index"
            || parsed.tree_name.starts_with("nostr-event-index/"))
            || parsed.visibility != TreeVisibility::Public
            || parsed.encrypted_key.is_some()
            || parsed.self_encrypted_key.is_some()
        {
            continue;
        }
        let id = format!("{}/{}", event.pubkey, parsed.tree_name);
        if latest.get(&id).is_none_or(|(time, previous, _, _)| {
            event.created_at > *time || (event.created_at == *time && event.id < *previous)
        }) {
            latest.insert(
                id,
                (event.created_at, event.id, event.pubkey, parsed.root_cid),
            );
        }
    }
    latest
        .into_iter()
        .map(|(name, (_, _, publisher, root))| (name, (publisher, root)))
        .collect()
}

async fn observe(
    bus: &RelayEventBus,
    filters: Vec<Filter>,
    window: Duration,
) -> Result<Observation> {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(MAX_ROOT_EVENTS);
    let overflow = Arc::new(AtomicBool::new(false));
    let full = overflow.clone();
    let filter_count = filters.len();
    let mut notifications = bus.client().notifications();
    let mut notified = true;
    let mut finished = HashMap::<RelayUrl, HashSet<SubscriptionId>>::new();
    let subscription = bus
        .subscribe(
            filters,
            Arc::new(move |event| {
                if sender.try_send(event.event.into_event()).is_err() {
                    full.store(true, Ordering::Relaxed);
                }
            }),
        )
        .await?;
    let deadline = tokio::time::sleep(window);
    tokio::pin!(deadline);
    let mut events = BTreeMap::new();
    loop {
        tokio::select! {
            () = &mut deadline => break,
            event = receiver.recv() => match event {
                Some(event) => {
                    if events.len() < MAX_ROOT_EVENTS || events.contains_key(&event.id) {
                        events.insert(event.id, event);
                    } else { overflow.store(true, Ordering::Relaxed); }
                }
                None => {
                    overflow.store(true, Ordering::Relaxed);
                    break;
                },
            },
            notification = notifications.recv(), if notified => match notification {
                Ok(RelayPoolNotification::Message {
                    relay_url,
                    message: RelayMessage::EndOfStoredEvents(subscription),
                }) => {
                    finished
                        .entry(relay_url)
                        .or_default()
                        .insert(subscription.into_owned());
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => notified = false,
                _ => {}
            }
        }
    }
    if let Err(error) = subscription.close().await {
        warn!(%error, "Repository root subscription close failed");
    }
    let incomplete = overflow.load(Ordering::Relaxed);
    if incomplete {
        warn!("Repository root observation budget exceeded; results may be incomplete");
    }
    Ok(Observation {
        events: events.into_values().collect(),
        incomplete,
        answered: finished.values().any(|ids| ids.len() == filter_count),
    })
}
