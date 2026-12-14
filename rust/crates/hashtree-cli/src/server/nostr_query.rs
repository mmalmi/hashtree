use super::auth::AppState;
use super::pooled_store::PooledReadStore;
use hashtree_core::{Cid, TreeVisibility};
use hashtree_nostr::parse_verified_hashtree_root_event;
use hashtree_nostr_pubsub::HashtreeNostrIndexEventBus;
use nostr::{Alphabet, Event, EventId, Filter as NostrFilter, Kind, SingleLetterTag, Timestamp};
use nostr_pubsub::{EventBus, EventSource, EventSourceKind, QueryOptions};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

const KIND_HASHTREE_ROOT: u16 = 30064;
const KIND_LEGACY_HASHTREE_ROOT: u16 = 30078;
const NOSTR_EVENT_INDEX_TREE_NAME: &str = "nostr-event-index";
const MAX_PEER_INDEX_PARTITIONS: usize = 4;
const PEER_INDEX_QUERY_TIMEOUT: Duration = Duration::from_secs(4);

pub(super) struct LocalRequestNostrQuery {
    pub(super) local_events: Vec<Event>,
    pub(super) upstream_events: Vec<Event>,
    upstream_sources: std::collections::HashMap<EventId, EventSourceKind>,
}

impl LocalRequestNostrQuery {
    pub(super) fn merged_events(&self, limit: usize) -> Vec<Event> {
        let mut seen = HashSet::<EventId>::new();
        let mut merged = Vec::new();

        for event in self.local_events.iter().chain(self.upstream_events.iter()) {
            if seen.insert(event.id) {
                merged.push(event.clone());
            }
        }

        merged.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        merged.truncate(limit);
        merged
    }

    pub(super) fn upstream_source(&self, event_id: &EventId) -> Option<EventSourceKind> {
        self.upstream_sources.get(event_id).copied()
    }
}

fn normalized_limit(filter: &NostrFilter, limit: usize) -> usize {
    match filter.limit {
        Some(filter_limit) => filter_limit.min(limit),
        None => limit,
    }
}

fn is_locally_answerable_id_query(filter: &NostrFilter) -> bool {
    filter.ids.as_ref().is_some_and(|ids| !ids.is_empty())
        && filter.authors.is_none()
        && filter.kinds.is_none()
        && filter.search.is_none()
        && filter.since.is_none()
        && filter.until.is_none()
        && filter.generic_tags.is_empty()
}

fn is_event_index_tree_name(tree_name: &str) -> bool {
    tree_name == NOSTR_EVENT_INDEX_TREE_NAME
        || tree_name.starts_with(&format!("{NOSTR_EVENT_INDEX_TREE_NAME}/"))
}

fn is_event_index_root_filter(filter: &NostrFilter) -> bool {
    let d_tag = SingleLetterTag::lowercase(Alphabet::D);
    filter.generic_tags.get(&d_tag).is_some_and(|values| {
        values
            .iter()
            .any(|value| is_event_index_tree_name(value.as_str()))
    })
}

fn event_index_root_filter() -> NostrFilter {
    NostrFilter::new()
        .kinds([
            Kind::Custom(KIND_HASHTREE_ROOT),
            Kind::Custom(KIND_LEGACY_HASHTREE_ROOT),
        ])
        .identifier(NOSTR_EVENT_INDEX_TREE_NAME)
        .limit(MAX_PEER_INDEX_PARTITIONS)
}

fn extract_verified_event_index_roots<'a>(
    events: impl IntoIterator<Item = &'a Event>,
) -> Vec<(String, Cid)> {
    let mut latest = BTreeMap::<String, (Timestamp, EventId, Cid)>::new();
    for event in events {
        let Ok(Some(parsed)) = parse_verified_hashtree_root_event(event) else {
            continue;
        };
        if !is_event_index_tree_name(&parsed.tree_name)
            || parsed.visibility != TreeVisibility::Public
            || parsed.encrypted_key.is_some()
            || parsed.self_encrypted_key.is_some()
        {
            continue;
        }
        let partition_id = format!("{}/{}", event.pubkey, parsed.tree_name);
        if latest.get(&partition_id).is_none_or(|(ts, id, _)| {
            event.created_at > *ts || (event.created_at == *ts && event.id < *id)
        }) {
            latest.insert(
                partition_id,
                (event.created_at, event.id, parsed.root_cid),
            );
        }
    }
    let mut ordered = latest
        .into_iter()
        .map(|(partition_id, (ts, id, cid))| (ts, id, partition_id, cid))
        .collect::<Vec<_>>();
    ordered.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    ordered
        .into_iter()
        .take(MAX_PEER_INDEX_PARTITIONS)
        .map(|(_, _, partition_id, cid)| (partition_id, cid))
        .collect()
}

pub(super) async fn query_events_for_local_request(
    state: &AppState,
    filter: &NostrFilter,
    limit: usize,
) -> LocalRequestNostrQuery {
    let limit = normalized_limit(filter, limit);
    if limit == 0 {
        return LocalRequestNostrQuery {
            local_events: Vec::new(),
            upstream_events: Vec::new(),
            upstream_sources: std::collections::HashMap::new(),
        };
    }

    let query_indexes = !is_event_index_root_filter(filter) && filter.search.is_none();
    let index_filter = event_index_root_filter();

    let mut local_events = match state.nostr_relay.as_ref() {
        Some(relay) => relay.query_events(filter, limit).await,
        None => Vec::new(),
    };
    let mut index_root_candidates = Vec::<Event>::new();
    if query_indexes {
        if let Some(relay) = state.nostr_relay.as_ref() {
            index_root_candidates.extend(
                relay
                    .query_events(&index_filter, MAX_PEER_INDEX_PARTITIONS)
                    .await,
            );
        }
    }
    if let Ok(cache) = state.tree_root_cache.lock() {
        for cached in cache.values() {
            let Some(event) = cached.event.as_ref() else {
                continue;
            };
            if filter.match_event(event, Default::default()) {
                local_events.push(event.clone());
            }
            if query_indexes && index_filter.match_event(event, Default::default()) {
                index_root_candidates.push(event.clone());
            }
        }
    }
    if is_locally_answerable_id_query(filter) && !local_events.is_empty() {
        return LocalRequestNostrQuery {
            local_events,
            upstream_events: Vec::new(),
            upstream_sources: std::collections::HashMap::new(),
        };
    }

    let mut upstream_filter = filter.clone();
    upstream_filter.limit = Some(limit);
    let mut query_filters = vec![upstream_filter.clone()];
    let mut query_limit = limit;
    if query_indexes {
        query_filters.push(index_filter.clone());
        query_limit = limit.saturating_add(MAX_PEER_INDEX_PARTITIONS);
    }

    let upstream_query = match state.nostr_provider.as_ref() {
        Some(provider) => match provider
            .query(
                query_filters,
                QueryOptions {
                    limit: Some(query_limit),
                },
            )
            .await
        {
            Ok(report) => report,
            Err(error) => {
                tracing::warn!("configured Nostr event provider query failed: {error}");
                Default::default()
            }
        },
        None => Default::default(),
    };
    let mut upstream_sources = std::collections::HashMap::new();
    let mut upstream_events = Vec::new();
    for query_event in upstream_query.events {
        let source_kind = query_event.source.kind;
        let event = query_event.event.into_event();
        if query_indexes && index_filter.match_event(&event, Default::default()) {
            index_root_candidates.push(event.clone());
        }
        if filter.match_event(&event, Default::default()) {
            upstream_sources.insert(event.id, source_kind);
            upstream_events.push(event);
        }
    }

    // Query any verified signed public `nostr-event-index` roots (over local store + FIPS peers)
    // so historical roots/profiles/events stored only in Hashtree B-tree indexes are resolved too.
    if query_indexes && !index_root_candidates.is_empty() {
        let index_roots = extract_verified_event_index_roots(index_root_candidates.iter());
        if !index_roots.is_empty() {
            let store = Arc::new(PooledReadStore::new(state.clone()));
            let futures = index_roots.into_iter().map(|(partition_id, root_cid)| {
                let store = Arc::clone(&store);
                let index_query_filter = upstream_filter.clone();
                async move {
                    let bus = HashtreeNostrIndexEventBus::new(
                        store,
                        Some(root_cid),
                        EventSource::local_index(format!("nostr-event-index:{partition_id}")),
                    );
                    tokio::time::timeout(
                        PEER_INDEX_QUERY_TIMEOUT,
                        bus.query(
                            vec![index_query_filter],
                            QueryOptions { limit: Some(limit) },
                        ),
                    )
                    .await
                }
            });
            for result in futures::future::join_all(futures).await {
                if let Ok(Ok(report)) = result {
                    for query_event in report.events {
                        let event = query_event.event.into_event();
                        if filter.match_event(&event, Default::default()) {
                            upstream_sources
                                .entry(event.id)
                                .or_insert(EventSourceKind::FipsEndpoint);
                            upstream_events.push(event);
                        }
                    }
                }
            }
        }
    }

    if let Some(relay) = &state.nostr_relay {
        for event in &upstream_events {
            if event.verify().is_ok() {
                let _ = relay.ingest_trusted_event_silent(event.clone()).await;
            }
        }
    }

    LocalRequestNostrQuery {
        local_events,
        upstream_events,
        upstream_sources,
    }
}
