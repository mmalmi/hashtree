//! `nostr-pubsub` adapter for hashtree-backed Nostr event indexes.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use hashtree_core::{Cid, Hash, Store};
use hashtree_nostr::search::query_routed_catalog_with_filter;
use hashtree_nostr::{
    retain_unique_latest_events, stored_event_from_nostr_sdk_event, NostrEventStore,
    StoredNostrEvent, VerifiedStoredNostrEvent,
};
use nostr_pubsub::{
    EventBus, EventRetentionPolicy, EventSource, PublishReport, PubsubError, QueryEvent,
    QueryOptions, QueryReport, Result, SourceRoute, VerifiedEvent, CAP_HASHTREE_FETCH,
};
use tokio::sync::Mutex;

#[cfg(test)]
mod cancellation_tests;
#[cfg(test)]
mod checkpoint_tests;

/// Commits the index pointer after its blocks have been written. Implementations
/// must preserve the previous pointer on failure. Called on a blocking worker,
/// with cache reads and writes serialized until the commit completes.
pub trait EventIndexCheckpoint: Send + Sync {
    /// Recover any uncommitted blocks before starting the next bounded write.
    fn prepare(&self, _root: Option<&Cid>) -> Result<()> {
        Ok(())
    }
    fn commit(&self, root: Option<&Cid>) -> Result<()>;
}

#[derive(Clone)]
pub struct HashtreeNostrIndexEventBus<S> {
    store: Arc<S>,
    root: Option<Cid>,
    search_catalog_root: Option<Hash>,
    source: EventSource,
    priority: i32,
}

impl<S> HashtreeNostrIndexEventBus<S> {
    pub fn new(store: Arc<S>, root: Option<Cid>, source: EventSource) -> Self {
        Self {
            store,
            root,
            search_catalog_root: None,
            source,
            priority: 0,
        }
    }

    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_root(mut self, root: Option<Cid>) -> Self {
        self.root = root;
        self
    }

    /// Attach a content-addressed routed BM25 search catalog so standard NIP-50
    /// `Filter::search` queries are answered directly from the search index.
    pub fn with_search_catalog(mut self, search_catalog_root: Option<Hash>) -> Self {
        self.search_catalog_root = search_catalog_root;
        self
    }

    pub fn root(&self) -> Option<&Cid> {
        self.root.as_ref()
    }

    pub fn search_catalog_root(&self) -> Option<&Hash> {
        self.search_catalog_root.as_ref()
    }

    pub fn source(&self) -> &EventSource {
        &self.source
    }

    pub fn source_route(&self, dataset_id: impl Into<String>) -> Result<SourceRoute> {
        SourceRoute::from_source(self.source.clone())
            .with_priority(self.priority)
            .with_capability(CAP_HASHTREE_FETCH)
            .with_dataset(dataset_id)
    }
}

#[async_trait]
impl<S> EventBus for HashtreeNostrIndexEventBus<S>
where
    S: Store + 'static,
{
    async fn publish(&self, _event: VerifiedEvent, _source: EventSource) -> Result<PublishReport> {
        Err(PubsubError::Validation(
            "hashtree nostr index event bus is read-only".to_string(),
        ))
    }

    async fn query(
        &self,
        filters: Vec<nostr_pubsub::Filter>,
        options: QueryOptions,
    ) -> Result<QueryReport> {
        query_index(
            Arc::clone(&self.store),
            self.root.clone(),
            self.search_catalog_root,
            self.source.clone(),
            self.priority,
            filters,
            options,
        )
        .await
    }
}

#[derive(Clone)]
pub struct HashtreeNostrBoundedEventCache<S> {
    store: Arc<S>,
    root: Arc<Mutex<Option<Cid>>>,
    source: EventSource,
    priority: i32,
    retention: EventRetentionPolicy,
    checkpoint: Option<Arc<dyn EventIndexCheckpoint>>,
}

impl<S> HashtreeNostrBoundedEventCache<S> {
    pub fn new(
        store: Arc<S>,
        root: Option<Cid>,
        source: EventSource,
        retention: EventRetentionPolicy,
    ) -> Self {
        Self {
            store,
            root: Arc::new(Mutex::new(root)),
            source,
            priority: 0,
            retention,
            checkpoint: None,
        }
    }

    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_checkpoint(mut self, checkpoint: Arc<dyn EventIndexCheckpoint>) -> Self {
        self.checkpoint = Some(checkpoint);
        self
    }

    pub async fn root_cid(&self) -> Option<Cid> {
        self.root.lock().await.clone()
    }

    pub fn source(&self) -> &EventSource {
        &self.source
    }

    pub fn retention(&self) -> &EventRetentionPolicy {
        &self.retention
    }

    pub fn source_route(&self, dataset_id: impl Into<String>) -> Result<SourceRoute> {
        SourceRoute::from_source(self.source.clone())
            .with_priority(self.priority)
            .with_capability(CAP_HASHTREE_FETCH)
            .with_dataset(dataset_id)
    }
}

#[async_trait]
impl<S> EventBus for HashtreeNostrBoundedEventCache<S>
where
    S: Store + 'static,
{
    async fn publish(&self, event: VerifiedEvent, _source: EventSource) -> Result<PublishReport> {
        if !self.retention.accepts(&event) {
            return Ok(PublishReport {
                accepted: false,
                priority: 0,
                reason: Some("event outside retention policy".to_string()),
            });
        }

        let stored_event = stored_event_from_nostr_sdk_event(event.as_event());
        let root = Arc::clone(&self.root).lock_owned().await;
        append_bounded_index_event(
            Arc::clone(&self.store),
            root,
            self.retention.clone(),
            stored_event,
            self.checkpoint.clone(),
        )
        .await?;

        Ok(PublishReport {
            accepted: true,
            priority: self.priority,
            reason: None,
        })
    }

    async fn query(
        &self,
        filters: Vec<nostr_pubsub::Filter>,
        options: QueryOptions,
    ) -> Result<QueryReport> {
        // A checkpoint may reclaim superseded blocks after committing. Keep the
        // read snapshot alive until its query has finished.
        let root = Arc::clone(&self.root).lock_owned().await;
        let store = Arc::clone(&self.store);
        let source = self.source.clone();
        let priority = self.priority;
        let checkpoint = self.checkpoint.clone();
        tokio::spawn(async move {
            let result = query_index(
                store,
                root.clone(),
                None,
                source,
                priority,
                filters,
                options,
            )
            .await;
            drop(checkpoint);
            drop(root);
            result
        })
        .await
        .map_err(|error| PubsubError::Storage(format!("join hashtree cache query: {error}")))?
    }
}

async fn append_bounded_index_event<S>(
    store: Arc<S>,
    mut root: tokio::sync::OwnedMutexGuard<Option<Cid>>,
    retention: EventRetentionPolicy,
    event: StoredNostrEvent,
    checkpoint: Option<Arc<dyn EventIndexCheckpoint>>,
) -> Result<()>
where
    S: Store + 'static,
{
    tokio::task::spawn_blocking(move || {
        // The worker owns the lock, so canceling a publisher cannot start a
        // second write while this commit is still completing.
        let previous_root = root.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                PubsubError::Storage(format!("build hashtree cache runtime: {error}"))
            })?;
        // The existing ID index proves this exact signed event is retained.
        // Reconciliation need not scan, rebuild, sync, or reclaim its DAG again.
        let identical = runtime
            .block_on(NostrEventStore::new(store.clone()).query_events(
                previous_root.as_ref(),
                &nostr_pubsub::Filter::new().id(
                    nostr_pubsub::EventId::from_hex(&event.id).map_err(|error| {
                        PubsubError::Storage(format!("decode cached ID: {error}"))
                    })?,
                ),
                1,
            ))
            .map_err(|error| PubsubError::Storage(format!("read cached ID: {error}")))?;
        if !identical.is_empty() {
            drop(checkpoint);
            return Ok(());
        }
        if let Some(checkpoint) = &checkpoint {
            checkpoint.prepare(previous_root.as_ref())?;
        }
        let next_root = runtime
            .block_on(async move {
                let event_store = NostrEventStore::new(store);
                let root = previous_root;
                let mut seen = HashSet::new();
                let mut retained = Vec::new();
                let filters = if retention.filters.is_empty() {
                    vec![nostr_pubsub::Filter::new()]
                } else {
                    retention.filters
                };
                for filter in filters {
                    for stored in event_store
                        .query_events(root.as_ref(), &filter, retention.max_events)
                        .await?
                    {
                        if seen.insert(stored.id.clone()) {
                            retained.push(stored);
                        }
                    }
                }

                if retained.iter().any(|stored| stored.id == event.id) {
                    return Ok(root);
                }
                retained.push(event);
                let mut retained = retain_unique_latest_events(retained);
                retained.sort_by(|left, right| {
                    right
                        .created_at
                        .cmp(&left.created_at)
                        .then_with(|| left.id.cmp(&right.id))
                });
                retained.truncate(retention.max_events);
                event_store.build(None, retained).await
            })
            .map_err(|error| {
                PubsubError::Storage(format!("write hashtree nostr cache: {error}"))
            })?;
        if let Some(checkpoint) = checkpoint {
            checkpoint.commit(next_root.as_ref())?;
        }
        *root = next_root;
        Ok(())
    })
    .await
    .map_err(|error| PubsubError::Storage(format!("join hashtree nostr cache write: {error}")))?
}

async fn query_index<S>(
    store: Arc<S>,
    root: Option<Cid>,
    search_catalog_root: Option<Hash>,
    source: EventSource,
    priority: i32,
    filters: Vec<nostr_pubsub::Filter>,
    options: QueryOptions,
) -> Result<QueryReport>
where
    S: Store + 'static,
{
    let limit = query_limit(&filters, options);
    if limit == 0 {
        return Ok(QueryReport::default());
    }

    let filters = if filters.is_empty() {
        vec![nostr_pubsub::Filter::new()]
    } else {
        filters
    };

    let mut seen = HashSet::new();
    let mut events = Vec::new();
    for filter in filters {
        let remaining = limit.saturating_sub(events.len());
        if remaining == 0 {
            break;
        }
        let stored_events = query_index_filter(
            Arc::clone(&store),
            root.clone(),
            search_catalog_root,
            filter,
            remaining,
        )
        .await?;
        for stored in stored_events {
            if !seen.insert(stored.id.clone()) {
                continue;
            }
            let verified = VerifiedStoredNostrEvent::try_from(stored).map_err(|error| {
                PubsubError::Validation(format!("verify stored nostr event: {error}"))
            })?;
            let event = verified
                .to_nostr_sdk_event()
                .map_err(|error| {
                    PubsubError::Validation(format!("decode stored nostr event: {error}"))
                })?
                .into_event();
            let event = VerifiedEvent::try_from(event)
                .map_err(|error| PubsubError::Validation(format!("verify nostr event: {error}")))?;
            events.push(QueryEvent {
                event,
                source: source.clone(),
                priority,
            });
            if events.len() >= limit {
                break;
            }
        }
    }

    Ok(QueryReport { events })
}

async fn query_index_filter<S>(
    store: Arc<S>,
    root: Option<Cid>,
    search_catalog_root: Option<Hash>,
    filter: nostr_pubsub::Filter,
    limit: usize,
) -> Result<Vec<StoredNostrEvent>>
where
    S: Store + 'static,
{
    let use_search_catalog = search_catalog_root.is_some()
        && filter
            .search
            .as_deref()
            .is_some_and(|query| !query.trim().is_empty());

    // Dropping a JoinHandle does not stop a blocking worker. Keep this sender
    // in the caller future so cancellation also drops the worker's async read.
    let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
    let result = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                PubsubError::Storage(format!("build hashtree query runtime: {error}"))
            })?;
        runtime.block_on(async move {
            tokio::select! {
                result = async {
                    if use_search_catalog {
                        let catalog_root = search_catalog_root.expect("checked is_some");
                        query_routed_catalog_with_filter(store, &catalog_root, &filter, limit)
                            .await
                            .map_err(|error| {
                                PubsubError::Storage(format!(
                                    "query hashtree nostr search catalog: {error}"
                                ))
                            })
                    } else {
                        NostrEventStore::new(store)
                            .query_events(root.as_ref(), &filter, limit)
                            .await
                            .map_err(|error| {
                                PubsubError::Storage(format!(
                                    "query hashtree nostr index: {error}"
                                ))
                            })
                    }
                } => result,
                _ = cancelled => Err(PubsubError::Storage("hashtree index query cancelled".into())),
            }
        })
    })
    .await
    .map_err(|error| PubsubError::Storage(format!("join hashtree nostr index query: {error}")))?;
    drop(cancel);
    result
}

fn query_limit(filters: &[nostr_pubsub::Filter], options: QueryOptions) -> usize {
    options
        .limit
        .or_else(|| filters.iter().filter_map(|filter| filter.limit).min())
        .unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hashtree_core::MemoryStore;
    use hashtree_nostr::{stored_event_from_nostr_sdk_event, NostrEventStore};
    use nostr_pubsub::{
        EventBus, EventRetentionPolicy, EventSource, QueryOptions, VerifiedEvent,
        CAP_HASHTREE_FETCH,
    };
    use nostr_sdk::{EventBuilder, Filter, Keys, Kind, Timestamp};

    use super::{HashtreeNostrBoundedEventCache, HashtreeNostrIndexEventBus};

    #[test]
    fn source_routes_identify_hashtree_datasets_and_capability() {
        let source = EventSource::local_index("hashtree-cache");
        let bus = HashtreeNostrBoundedEventCache::new(
            Arc::new(MemoryStore::new()),
            None,
            source.clone(),
            EventRetentionPolicy::new(4, Vec::new()),
        )
        .with_priority(15);

        let route = bus.source_route("account-events").expect("valid route");

        assert_eq!(route.source, source);
        assert_eq!(route.dataset_id, "account-events");
        assert_eq!(route.priority, 15);
        assert_eq!(route.capabilities, vec![CAP_HASHTREE_FETCH]);
        assert!(bus.source_route("").is_err());
    }

    #[tokio::test]
    async fn event_bus_queries_historical_index_with_normal_nostr_filter() {
        let backing = Arc::new(MemoryStore::new());
        let event_store = NostrEventStore::new(Arc::clone(&backing));
        let author = Keys::generate();
        let other = Keys::generate();
        let wanted = EventBuilder::text_note("historical hello")
            .custom_created_at(Timestamp::from(20))
            .sign_with_keys(&author)
            .expect("sign wanted event");
        let ignored = EventBuilder::text_note("wrong author")
            .custom_created_at(Timestamp::from(30))
            .sign_with_keys(&other)
            .expect("sign ignored event");
        let root = event_store
            .build(
                None,
                [wanted.clone(), ignored]
                    .iter()
                    .map(stored_event_from_nostr_sdk_event),
            )
            .await
            .expect("build nostr index")
            .expect("index root");

        let bus = HashtreeNostrIndexEventBus::new(
            Arc::clone(&backing),
            Some(root),
            EventSource::peer("hashtree-index"),
        )
        .with_priority(25);
        let report = bus
            .query(
                vec![Filter::new()
                    .author(author.public_key())
                    .kind(Kind::TextNote)],
                QueryOptions { limit: Some(10) },
            )
            .await
            .expect("query bus");

        assert_eq!(report.events.len(), 1);
        assert_eq!(report.events[0].event.as_event().id, wanted.id);
        assert_eq!(report.events[0].source, EventSource::peer("hashtree-index"));
        assert_eq!(report.events[0].priority, 25);
    }

    #[tokio::test]
    async fn publish_is_explicitly_rejected_for_read_only_index_bus() {
        let bus = HashtreeNostrIndexEventBus::new(
            Arc::new(MemoryStore::new()),
            None,
            EventSource::peer("hashtree-index"),
        );
        let event = EventBuilder::text_note("not written here")
            .sign_with_keys(&Keys::generate())
            .expect("sign event");
        let event = nostr_pubsub::VerifiedEvent::try_from(event).expect("verify event");

        let error = bus
            .publish(event, EventSource::peer("writer"))
            .await
            .expect_err("index bus should be read-only");
        assert!(error.to_string().contains("read-only"));
    }

    #[tokio::test]
    async fn bounded_cache_publishes_matching_events_into_hashtree_index() {
        let backing = Arc::new(MemoryStore::new());
        let author = Keys::generate();
        let event = EventBuilder::text_note("cached hello")
            .custom_created_at(Timestamp::from(20))
            .sign_with_keys(&author)
            .expect("sign event");
        let bus = HashtreeNostrBoundedEventCache::new(
            Arc::clone(&backing),
            None,
            EventSource::local_index("hashtree-cache"),
            EventRetentionPolicy::new(4, vec![Filter::new().kind(Kind::TextNote)]),
        )
        .with_priority(15);

        let report = bus
            .publish(
                VerifiedEvent::try_from(event.clone()).expect("verify event"),
                EventSource::peer("writer"),
            )
            .await
            .expect("publish event");

        assert!(report.accepted);
        assert_eq!(report.priority, 15);
        assert!(bus.root_cid().await.is_some());

        let query = bus
            .query(
                vec![Filter::new()
                    .author(author.public_key())
                    .kind(Kind::TextNote)],
                QueryOptions { limit: Some(10) },
            )
            .await
            .expect("query event");

        assert_eq!(query.events.len(), 1);
        assert_eq!(query.events[0].event.as_event().id, event.id);
        assert_eq!(
            query.events[0].source,
            EventSource::local_index("hashtree-cache")
        );
        assert_eq!(query.events[0].priority, 15);
    }

    #[tokio::test]
    async fn bounded_cache_rejects_events_outside_retention_policy() {
        let bus = HashtreeNostrBoundedEventCache::new(
            Arc::new(MemoryStore::new()),
            None,
            EventSource::local_index("hashtree-cache"),
            EventRetentionPolicy::new(4, vec![Filter::new().kind(Kind::TextNote)]),
        );
        let event = EventBuilder::new(Kind::Metadata, "{}")
            .sign_with_keys(&Keys::generate())
            .expect("sign event");

        let report = bus
            .publish(
                VerifiedEvent::try_from(event).expect("verify event"),
                EventSource::peer("writer"),
            )
            .await
            .expect("publish event");
        let query = bus
            .query(vec![Filter::new()], QueryOptions { limit: Some(10) })
            .await
            .expect("query cache");

        assert!(!report.accepted);
        assert_eq!(
            report.reason.as_deref(),
            Some("event outside retention policy")
        );
        assert!(bus.root_cid().await.is_none());
        assert!(query.events.is_empty());
    }

    #[tokio::test]
    async fn bounded_cache_keeps_newest_events() {
        let bus = HashtreeNostrBoundedEventCache::new(
            Arc::new(MemoryStore::new()),
            None,
            EventSource::local_index("hashtree-cache"),
            EventRetentionPolicy::new(2, vec![Filter::new().kind(Kind::TextNote)]),
        );
        let author = Keys::generate();
        for created_at in [10, 20, 30] {
            let event = EventBuilder::text_note(format!("event-{created_at}"))
                .custom_created_at(Timestamp::from(created_at))
                .sign_with_keys(&author)
                .expect("sign event");
            bus.publish(
                VerifiedEvent::try_from(event).expect("verify event"),
                EventSource::peer("writer"),
            )
            .await
            .expect("publish event");
        }

        let query = bus
            .query(
                vec![Filter::new().kind(Kind::TextNote)],
                QueryOptions { limit: Some(10) },
            )
            .await
            .expect("query cache");
        let contents = query
            .events
            .iter()
            .map(|event| event.event.as_event().content.as_str())
            .collect::<Vec<_>>();

        assert_eq!(contents, vec!["event-30", "event-20"]);
    }

    #[tokio::test]
    async fn bounded_cache_keeps_lowest_id_same_second_replaceable_event() {
        let bus = HashtreeNostrBoundedEventCache::new(
            Arc::new(MemoryStore::new()),
            None,
            EventSource::local_index("hashtree-cache"),
            EventRetentionPolicy::new(1, vec![Filter::new().kind(Kind::Metadata)]),
        );
        let author = Keys::generate();
        let first = EventBuilder::new(Kind::Metadata, r#"{"name":"first"}"#)
            .custom_created_at(Timestamp::from(20))
            .sign_with_keys(&author)
            .expect("sign first event");
        let second = EventBuilder::new(Kind::Metadata, r#"{"name":"second"}"#)
            .custom_created_at(Timestamp::from(20))
            .sign_with_keys(&author)
            .expect("sign second event");
        let (low, high) = if first.id < second.id {
            (first, second)
        } else {
            (second, first)
        };

        for event in [high, low.clone()] {
            bus.publish(
                VerifiedEvent::try_from(event).expect("verify event"),
                EventSource::peer("writer"),
            )
            .await
            .expect("publish event");
        }

        let query = bus
            .query(
                vec![Filter::new().kind(Kind::Metadata)],
                QueryOptions { limit: Some(10) },
            )
            .await
            .expect("query cache");

        assert_eq!(query.events.len(), 1);
        assert_eq!(query.events[0].event.as_event().id, low.id);
    }

    #[tokio::test]
    async fn nip50_search_filter_queries_attached_routed_catalog() {
        use hashtree_core::nhash_encode;
        use hashtree_index::routed::{build_routed_base_run, RoutedBaseRunBuildOptions};
        use hashtree_nostr::search::{
            create_enriched_post_search_document, enriched_search_fields, write_routed_catalog,
            RoutedCatalogRunInput, WriteRoutedCatalogInput,
        };
        use nostr_sdk::Tag;

        let store = Arc::new(MemoryStore::new());
        let alice = Keys::generate();
        let bob = Keys::generate();

        let note1 = EventBuilder::new(
            Kind::TextNote,
            "Bitcoin lightning channels make payments instant #btc",
        )
        .tags([Tag::parse(["t", "btc"]).expect("tag")])
        .custom_created_at(Timestamp::from(1_700_000_100))
        .sign_with_keys(&alice)
        .expect("sign note1");
        let note2 = EventBuilder::new(
            Kind::TextNote,
            "Content addressed hashtree indexing in Rust",
        )
        .custom_created_at(Timestamp::from(1_700_000_200))
        .sign_with_keys(&bob)
        .expect("sign note2");
        let article = EventBuilder::new(
            Kind::Custom(30023),
            "Bitcoin lightning protocol specification deep dive",
        )
        .tags([
            Tag::parse(["d", "ln-spec"]).expect("d tag"),
            Tag::parse(["title", "Lightning Guide"]).expect("title tag"),
        ])
        .custom_created_at(Timestamp::from(1_700_000_300))
        .sign_with_keys(&alice)
        .expect("sign article");

        let stored = vec![
            stored_event_from_nostr_sdk_event(&note1),
            stored_event_from_nostr_sdk_event(&note2),
            stored_event_from_nostr_sdk_event(&article),
        ];
        let docs = stored
            .iter()
            .map(|ev| create_enriched_post_search_document(ev, &["alice".to_string()]))
            .collect();
        let build_opts = RoutedBaseRunBuildOptions {
            max_documents: 100,
            fields: enriched_search_fields(),
            ..Default::default()
        };
        let run = build_routed_base_run(Arc::clone(&store), docs, &build_opts)
            .await
            .expect("build routed run");
        let source_root = nhash_encode(&[0x11u8; 32]).expect("source nhash");
        let catalog = write_routed_catalog(
            Arc::clone(&store),
            WriteRoutedCatalogInput {
                publisher_id: alice.public_key().to_hex(),
                generated_at: 1_700_000_400,
                batch_size: 100,
                source_event_root: source_root,
                runs: vec![RoutedCatalogRunInput {
                    root: run.root,
                    level: 0,
                    oldest_batch: 0,
                    newest_batch_exclusive: 1,
                    kinds: vec![1, 30023],
                    since: 1_700_000_100,
                    until: 1_700_000_300,
                }],
                max_reachable_node_count: None,
            },
        )
        .await
        .expect("write catalog");

        let bus = HashtreeNostrIndexEventBus::new(
            Arc::clone(&store),
            None,
            EventSource::local_index("routed-search"),
        )
        .with_search_catalog(Some(catalog.root));

        // 1. Standard NIP-50 search with kind filter
        let notes = bus
            .query(
                vec![Filter::new()
                    .search("bitcoin lightning")
                    .kind(Kind::TextNote)
                    .limit(10)],
                QueryOptions::default(),
            )
            .await
            .expect("nip50 kind query");
        assert_eq!(notes.events.len(), 1);
        assert_eq!(notes.events[0].event.as_event().id, note1.id);

        // 2. Standard NIP-50 search across all kinds + author + hashtag filter
        let tagged = bus
            .query(
                vec![Filter::new()
                    .search("lightning")
                    .author(alice.public_key())
                    .hashtag("btc")],
                QueryOptions::default(),
            )
            .await
            .expect("nip50 hashtag query");
        assert_eq!(tagged.events.len(), 1);
        assert_eq!(tagged.events[0].event.as_event().id, note1.id);

        // 3. Stemmed NIP-50 query ("indexes" matches "indexing")
        let stemmed = bus
            .query(
                vec![Filter::new().search("hashtree indexes").limit(5)],
                QueryOptions::default(),
            )
            .await
            .expect("nip50 stemmed query");
        assert_eq!(stemmed.events.len(), 1);
        assert_eq!(stemmed.events[0].event.as_event().id, note2.id);
    }
}
