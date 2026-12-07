//! Independent per-relay multi-author batched catch-up prefetching.
//!
//! Each configured relay runs its own independent worker pool over chunks of
//! consecutive authors so fast relays never wait on slow relays. When a
//! batched `REQ` returns fewer than `policy.page_size` events (and completes
//! its cap-agnostic `(lower, oldest - 1)` + `(oldest, oldest)` proof without
//! hitting saturation, timestamp ties, or relay errors), every author in the
//! chunk is proven complete in a few shared round trips. Any saturated, tied,
//! budget-heavy, or rejected chunk falls back seamlessly to exact per-author
//! `fetch_catchup_author` pagination, preserving coverage and quarantine rules.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

use async_trait::async_trait;
use hashtree_nostr::catchup::{
    author_catchup_budget_for_distance, cap_author_events, fetch_catchup_author,
    fetch_catchup_author_capped, is_durable_public_event, CatchupAuthorResult, CatchupError,
    CatchupPolicy, CatchupRunSources, CatchupSourceCoverage, CatchupSourceMode,
    CatchupSourceStatus, Result,
};
use hashtree_nostr::StoredNostrEvent;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::JoinSet;

use super::relay::RelaySource;

const MAX_WORKERS_PER_RELAY: usize = 12;
const MAX_PREFETCH_CHUNKS_AHEAD: usize = 40;
const MAX_BATCH_PAGES: usize = 6;
const MIN_BISECT_CHUNK_AUTHORS: usize = 4;

#[async_trait]
pub(super) trait BatchRelayClient: Send + 'static {
    async fn query_authors_page(
        &mut self,
        relay: &str,
        authors: &[String],
        kinds: &[u16],
        since: u64,
        until: u64,
        limit: usize,
    ) -> Result<Vec<StoredNostrEvent>>;

    async fn fetch_single_author(
        &mut self,
        policy: &CatchupPolicy,
        author: &str,
        since: u64,
        until: u64,
        cap_on_budget: bool,
    ) -> Result<Vec<StoredNostrEvent>>;
}

#[async_trait]
impl BatchRelayClient for RelaySource {
    async fn query_authors_page(
        &mut self,
        relay: &str,
        authors: &[String],
        kinds: &[u16],
        since: u64,
        until: u64,
        limit: usize,
    ) -> Result<Vec<StoredNostrEvent>> {
        RelaySource::query_authors_page(self, relay, authors, kinds, since, until, limit).await
    }

    async fn fetch_single_author(
        &mut self,
        policy: &CatchupPolicy,
        author: &str,
        since: u64,
        until: u64,
        cap_on_budget: bool,
    ) -> Result<Vec<StoredNostrEvent>> {
        if cap_on_budget {
            fetch_catchup_author_capped(
                self,
                policy,
                author,
                since,
                until,
                policy.max_events_per_author,
                policy.max_bytes_per_author,
            )
            .await
        } else {
            fetch_catchup_author(self, policy, author, since, until).await
        }
    }
}

enum RelayAuthorOutcome {
    Complete(Vec<StoredNostrEvent>),
    Failed(String),
    Skipped(String),
    StrictError(String),
}

struct PrefetchState {
    receivers: Mutex<HashMap<usize, oneshot::Receiver<Result<CatchupAuthorResult>>>>,
    chunk_ends: HashMap<usize, ()>,
    relay_permits: Vec<Arc<Semaphore>>,
}

pub(super) struct RelayBatchPrefetcher {
    state: Arc<PrefetchState>,
    tasks: JoinSet<()>,
}

#[derive(Clone)]
pub(super) struct RelayBatchHandle {
    state: Arc<PrefetchState>,
}

impl RelayBatchHandle {
    pub(super) async fn take_author(&self, ordinal: usize) -> Result<CatchupAuthorResult> {
        let rx = self
            .state
            .receivers
            .lock()
            .expect("relay batch receiver map lock poisoned")
            .remove(&ordinal)
            .ok_or_else(|| CatchupError(format!("missing prefetched author slot {ordinal}")))?;
        let result = rx
            .await
            .map_err(|_| CatchupError(format!("relay batch worker dropped author {ordinal}")))?;
        if self.state.chunk_ends.contains_key(&ordinal) {
            for permits in &self.state.relay_permits {
                permits.add_permits(1);
            }
        }
        result
    }
}

impl RelayBatchPrefetcher {
    #[allow(dead_code)]
    pub(super) fn start<C, F>(
        policy: Arc<CatchupPolicy>,
        run_sources: CatchupRunSources,
        authors: Arc<Vec<String>>,
        range: Range<usize>,
        pass_since: u64,
        pass_until: u64,
        batch_size: usize,
        make_client: F,
    ) -> Self
    where
        C: BatchRelayClient,
        F: Fn() -> C + Send + Sync + 'static,
    {
        Self::start_with_author_distances(
            policy,
            run_sources,
            authors,
            None,
            false,
            range,
            pass_since,
            pass_until,
            batch_size,
            make_client,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_with_author_distances<C, F>(
        policy: Arc<CatchupPolicy>,
        run_sources: CatchupRunSources,
        authors: Arc<Vec<String>>,
        author_distances: Option<Arc<Vec<Option<u32>>>>,
        cap_prolific_authors: bool,
        range: Range<usize>,
        pass_since: u64,
        pass_until: u64,
        batch_size: usize,
        make_client: F,
    ) -> Self
    where
        C: BatchRelayClient,
        F: Fn() -> C + Send + Sync + 'static,
    {
        let batch_size = batch_size.max(1);
        let mut chunks = Vec::new();
        let mut chunk_ends = HashMap::new();
        let mut cursor = range.start;
        while cursor < range.end {
            let next = cursor.saturating_add(batch_size).min(range.end);
            chunks.push(cursor..next);
            chunk_ends.insert(next - 1, ());
            cursor = next;
        }
        let chunks = Arc::new(chunks);

        let mut senders = HashMap::with_capacity(range.len());
        let mut receivers = HashMap::with_capacity(range.len());
        for ordinal in range.clone() {
            let (tx, rx) = oneshot::channel();
            senders.insert(ordinal, tx);
            receivers.insert(ordinal, rx);
        }

        let relay_permits: Vec<Arc<Semaphore>> = policy
            .relays
            .iter()
            .map(|_| Arc::new(Semaphore::new(MAX_PREFETCH_CHUNKS_AHEAD)))
            .collect();

        let (msg_tx, mut msg_rx) = mpsc::unbounded_channel::<(usize, usize, RelayAuthorOutcome)>();
        let mut tasks = JoinSet::new();

        // Aggregator: merges per-relay results in policy.relays order as soon
        // as all relays have reported for an author ordinal.
        let agg_policy = policy.clone();
        let agg_authors = authors.clone();
        let agg_distances = author_distances.clone();
        tasks.spawn(async move {
            let num_relays = agg_policy.relays.len();
            let mut slots: HashMap<usize, Vec<Option<RelayAuthorOutcome>>> = HashMap::new();
            while let Some((ordinal, relay_idx, outcome)) = msg_rx.recv().await {
                if !senders.contains_key(&ordinal) {
                    continue;
                }
                let entry = slots
                    .entry(ordinal)
                    .or_insert_with(|| (0..num_relays).map(|_| None).collect());
                entry[relay_idx] = Some(outcome);
                if entry.iter().all(Option::is_some) {
                    let completed = slots.remove(&ordinal).expect("completed author entry");
                    let outcomes: Vec<RelayAuthorOutcome> = completed
                        .into_iter()
                        .map(|item| item.expect("filled relay slot"))
                        .collect();
                    let distance = agg_distances
                        .as_deref()
                        .and_then(|d| d.get(ordinal).copied().flatten());
                    let merged = merge_author_outcomes(
                        &agg_policy,
                        &agg_authors[ordinal],
                        distance,
                        cap_prolific_authors,
                        outcomes,
                    );
                    if let Some(tx) = senders.remove(&ordinal) {
                        let _ = tx.send(merged);
                    }
                }
            }
        });

        let make_client = Arc::new(make_client);
        let workers_per_relay = chunks.len().min(MAX_WORKERS_PER_RELAY).max(1);
        if !chunks.is_empty() {
            for (relay_idx, relay) in policy.relays.iter().enumerate() {
                let next_chunk = Arc::new(AtomicUsize::new(0));
                let permits = relay_permits[relay_idx].clone();
                for _ in 0..workers_per_relay {
                    let relay = relay.clone();
                    let policy = policy.clone();
                    let run_sources = run_sources.clone();
                    let authors = authors.clone();
                    let author_distances = author_distances.clone();
                    let chunks = chunks.clone();
                    let next_chunk = next_chunk.clone();
                    let permits = permits.clone();
                    let msg_tx = msg_tx.clone();
                    let mut client = make_client();
                    tasks.spawn(async move {
                        loop {
                            let chunk_idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                            let Some(chunk) = chunks.get(chunk_idx).cloned() else {
                                break;
                            };
                            let Ok(permit) = permits.acquire().await else {
                                break;
                            };
                            // Permit is intentionally released by take_author()
                            // once the writer consumes the end of this chunk.
                            permit.forget();

                            if policy.source_mode == CatchupSourceMode::BestEffort {
                                if let Some(reason) = run_sources.reason(&relay) {
                                    for ordinal in chunk {
                                        let _ = msg_tx.send((
                                            ordinal,
                                            relay_idx,
                                            RelayAuthorOutcome::Skipped(reason.clone()),
                                        ));
                                    }
                                    continue;
                                }
                            }

                            let chunk_outcomes = fetch_chunk_on_relay(
                                &mut client,
                                &relay,
                                &policy,
                                &run_sources,
                                &authors,
                                author_distances.as_deref().map(Vec::as_slice),
                                cap_prolific_authors,
                                chunk,
                                pass_since,
                                pass_until,
                            )
                            .await;
                            for (ordinal, outcome) in chunk_outcomes {
                                if msg_tx.send((ordinal, relay_idx, outcome)).is_err() {
                                    return;
                                }
                            }
                        }
                    });
                }
            }
        }
        drop(msg_tx);

        Self {
            state: Arc::new(PrefetchState {
                receivers: Mutex::new(receivers),
                chunk_ends,
                relay_permits,
            }),
            tasks,
        }
    }

    pub(super) fn handle(&self) -> RelayBatchHandle {
        RelayBatchHandle {
            state: self.state.clone(),
        }
    }

    pub(super) async fn shutdown(mut self) {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
    }
}

impl Drop for RelayBatchPrefetcher {
    fn drop(&mut self) {
        self.tasks.abort_all();
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_chunk_on_relay<C: BatchRelayClient>(
    client: &mut C,
    relay: &str,
    policy: &CatchupPolicy,
    run_sources: &CatchupRunSources,
    authors: &[String],
    author_distances: Option<&[Option<u32>]>,
    cap_prolific_authors: bool,
    chunk: Range<usize>,
    since: u64,
    until: u64,
) -> Vec<(usize, RelayAuthorOutcome)> {
    // Iterative stack-based bisection: if a multi-author batch saturates because
    // of one prolific author, bisect (`32 -> 16+16 -> 8+8 -> 4+4`) so quiet
    // sub-chunks still finish in 2 shared RTTs and only the tiny sub-chunk with
    // the prolific author falls back to exact single-author pagination.
    let mut results = Vec::with_capacity(chunk.len());
    let mut work = vec![chunk];
    let mut single_policy = policy.clone();
    single_policy.relays = vec![relay.to_owned()];

    while let Some(sub) = work.pop() {
        if policy.source_mode == CatchupSourceMode::BestEffort {
            if let Some(reason) = run_sources.reason(relay) {
                for ordinal in sub {
                    results.push((ordinal, RelayAuthorOutcome::Skipped(reason.clone())));
                }
                continue;
            }
        }
        let sub_authors = &authors[sub.clone()];
        let sub_distances = author_distances.map(|d| &d[sub.clone()]);
        if sub_authors.len() > 1 {
            if let Some(batched) = try_fetch_chunk_batched(
                client,
                relay,
                policy,
                sub_authors,
                sub_distances,
                since,
                until,
            )
            .await
            {
                results.extend(
                    sub.zip(batched)
                        .map(|(ordinal, events)| (ordinal, RelayAuthorOutcome::Complete(events))),
                );
                continue;
            }
            if sub_authors.len() >= MIN_BISECT_CHUNK_AUTHORS {
                let mid = sub.start + sub.len() / 2;
                // Push right half first so left half runs in author order.
                work.push(mid..sub.end);
                work.push(sub.start..mid);
                continue;
            }
        }

        // Fallback to exact per-author pagination (handles saturated small chunks,
        // timestamp ties, budget-heavy authors, multi-author-incompatible relays,
        // and exact BestEffort/Strict failure reporting).
        for ordinal in sub {
            if policy.source_mode == CatchupSourceMode::BestEffort {
                if let Some(reason) = run_sources.reason(relay) {
                    results.push((ordinal, RelayAuthorOutcome::Skipped(reason)));
                    continue;
                }
            }
            let distance = author_distances.and_then(|d| d.get(ordinal).copied().flatten());
            let (cap_events, cap_bytes) = if policy.source_mode == CatchupSourceMode::BestEffort {
                author_catchup_budget_for_distance(
                    distance,
                    policy.max_events_per_author,
                    policy.max_bytes_per_author,
                )
            } else {
                (policy.max_events_per_author, policy.max_bytes_per_author)
            };
            single_policy.max_events_per_author = cap_events;
            single_policy.max_bytes_per_author = cap_bytes;
            match client
                .fetch_single_author(
                    &single_policy,
                    &authors[ordinal],
                    since,
                    until,
                    cap_prolific_authors && policy.source_mode == CatchupSourceMode::BestEffort,
                )
                .await
            {
                Ok(events) => results.push((ordinal, RelayAuthorOutcome::Complete(events))),
                Err(err) => {
                    if policy.source_mode == CatchupSourceMode::Strict {
                        results.push((ordinal, RelayAuthorOutcome::StrictError(err.to_string())));
                    } else {
                        let truncated: String = err.to_string().chars().take(256).collect();
                        run_sources.fail(relay, truncated.clone());
                        results.push((ordinal, RelayAuthorOutcome::Failed(truncated)));
                    }
                }
            }
        }
    }
    results
}

/// Attempt cap-agnostic batched pagination for `chunk_authors` on `relay`.
/// Returns `Some(per_author_events)` ONLY when every sub-interval is proven
/// complete without hitting `policy.page_size`, timestamp ties, budget limits,
/// page limits, or relay errors. Returns `None` to trigger exact per-author
/// fallback.
async fn try_fetch_chunk_batched<C: BatchRelayClient>(
    client: &mut C,
    relay: &str,
    policy: &CatchupPolicy,
    chunk_authors: &[String],
    chunk_distances: Option<&[Option<u32>]>,
    since: u64,
    until: u64,
) -> Option<Vec<Vec<StoredNostrEvent>>> {
    let author_index: HashMap<&str, usize> = chunk_authors
        .iter()
        .enumerate()
        .map(|(idx, author)| (author.as_str(), idx))
        .collect();
    let best_effort = policy.source_mode == CatchupSourceMode::BestEffort;
    let author_budgets: Vec<(usize, usize)> = (0..chunk_authors.len())
        .map(|idx| {
            let distance = chunk_distances.and_then(|d| d.get(idx).copied().flatten());
            if best_effort {
                author_catchup_budget_for_distance(
                    distance,
                    policy.max_events_per_author,
                    policy.max_bytes_per_author,
                )
            } else {
                (policy.max_events_per_author, policy.max_bytes_per_author)
            }
        })
        .collect();
    let mut accepted: Vec<BTreeMap<String, StoredNostrEvent>> =
        vec![BTreeMap::new(); chunk_authors.len()];
    let mut accepted_bytes: Vec<usize> = vec![0; chunk_authors.len()];
    let mut pending = vec![(since, until)];
    let mut pages = 0usize;

    while let Some((lower, upper)) = pending.pop() {
        if pages >= MAX_BATCH_PAGES {
            return None;
        }
        pages += 1;
        let events = client
            .query_authors_page(
                relay,
                chunk_authors,
                &policy.kinds,
                lower,
                upper,
                policy.page_size,
            )
            .await
            .ok()?;

        if events.len() >= policy.page_size {
            return None;
        }
        if lower == upper && events.len() > 1 {
            return None;
        }

        let oldest = events.iter().map(|event| event.created_at).min();
        for event in events {
            let &idx = author_index.get(event.pubkey.as_str())?;
            if event.created_at < lower || event.created_at > upper {
                return None;
            }
            if policy.kinds.is_empty() {
                if !is_durable_public_event(&event) {
                    continue;
                }
            } else if !policy
                .kinds
                .iter()
                .any(|kind| u32::from(*kind) == event.kind)
            {
                return None;
            }
            if !accepted[idx].contains_key(&event.id) {
                let event_len = serde_json::to_vec(&event).ok()?.len();
                accepted_bytes[idx] = accepted_bytes[idx].saturating_add(event_len);
                let (max_events, max_bytes) = author_budgets[idx];
                if accepted[idx].len() >= max_events || accepted_bytes[idx] > max_bytes {
                    return None;
                }
                accepted[idx].insert(event.id.clone(), event);
            }
        }

        if lower != upper {
            if let Some(oldest) = oldest {
                if oldest > lower {
                    pending.push((lower, oldest - 1));
                }
                pending.push((oldest, oldest));
            }
        }
    }

    Some(
        accepted
            .into_iter()
            .map(|events| events.into_values().collect())
            .collect(),
    )
}

fn merge_author_outcomes(
    policy: &CatchupPolicy,
    author: &str,
    distance: Option<u32>,
    cap_prolific_authors: bool,
    outcomes: Vec<RelayAuthorOutcome>,
) -> Result<CatchupAuthorResult> {
    let cap_on_budget =
        cap_prolific_authors && policy.source_mode == CatchupSourceMode::BestEffort;
    let (cap_events, cap_bytes) = if cap_on_budget {
        author_catchup_budget_for_distance(
            distance,
            policy.max_events_per_author,
            policy.max_bytes_per_author,
        )
    } else {
        (policy.max_events_per_author, policy.max_bytes_per_author)
    };
    let mut accepted = BTreeMap::new();
    let mut accepted_bytes = 0usize;
    let mut sources = Vec::with_capacity(policy.relays.len());
    for (relay, outcome) in policy.relays.iter().zip(outcomes) {
        match outcome {
            RelayAuthorOutcome::Complete(events) => {
                for event in events {
                    if accepted.contains_key(&event.id) {
                        continue;
                    }
                    if !cap_on_budget {
                        accepted_bytes = accepted_bytes.saturating_add(
                            serde_json::to_vec(&event)
                                .map_err(|error| CatchupError(error.to_string()))?
                                .len(),
                        );
                        if accepted.len() >= cap_events || accepted_bytes > cap_bytes {
                            return Err(CatchupError(
                                "combined completed sources exceed the author event/byte budget"
                                    .into(),
                            ));
                        }
                    }
                    accepted.insert(event.id.clone(), event);
                }
                sources.push(CatchupSourceCoverage {
                    relay: relay.clone(),
                    status: CatchupSourceStatus::Complete,
                    error: None,
                });
            }
            RelayAuthorOutcome::Failed(error) => {
                sources.push(CatchupSourceCoverage {
                    relay: relay.clone(),
                    status: CatchupSourceStatus::Failed,
                    error: Some(error),
                });
            }
            RelayAuthorOutcome::Skipped(error) => {
                sources.push(CatchupSourceCoverage {
                    relay: relay.clone(),
                    status: CatchupSourceStatus::Skipped,
                    error: Some(error),
                });
            }
            RelayAuthorOutcome::StrictError(error) => {
                return Err(CatchupError(error));
            }
        }
    }

    if !sources
        .iter()
        .any(|source| source.status == CatchupSourceStatus::Complete)
    {
        return Err(CatchupError(format!(
            "author {author}: no source completed; checkpoint unchanged; sources={}",
            serde_json::to_string(&sources).map_err(|error| CatchupError(error.to_string()))?
        )));
    }
    let collected: Vec<StoredNostrEvent> = accepted.into_values().collect();
    let events = if cap_on_budget {
        cap_author_events(collected, cap_events, cap_bytes)
    } else {
        collected
    };
    Ok(CatchupAuthorResult { events, sources })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_nostr::catchup::{CatchupQuery, CatchupSource};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    #[derive(Clone)]
    struct MockRelayState {
        events_by_relay: BTreeMap<String, Vec<StoredNostrEvent>>,
        delay_by_relay: BTreeMap<String, Duration>,
        fail_batch_relays: BTreeMap<String, bool>,
        fail_all_relays: BTreeMap<String, bool>,
        batch_reqs: Arc<AtomicUsize>,
        single_reqs: Arc<AtomicUsize>,
        fast_finished_while_slow_active: Arc<AtomicBool>,
        slow_active: Arc<AtomicBool>,
    }

    struct MockBatchClient {
        state: MockRelayState,
    }

    impl CatchupSource for MockBatchClient {
        async fn query(
            &mut self,
            relay: &str,
            query: &CatchupQuery,
        ) -> Result<Vec<StoredNostrEvent>> {
            self.state.single_reqs.fetch_add(1, Ordering::SeqCst);
            if *self.state.fail_all_relays.get(relay).unwrap_or(&false) {
                return Err(CatchupError("relay offline".into()));
            }
            if let Some(delay) = self.state.delay_by_relay.get(relay) {
                tokio::time::sleep(*delay).await;
            }
            let mut out: Vec<StoredNostrEvent> = self
                .state
                .events_by_relay
                .get(relay)
                .into_iter()
                .flatten()
                .filter(|event| {
                    event.pubkey == query.author
                        && event.created_at >= query.since
                        && event.created_at <= query.until
                        && (query.kinds.is_empty() || query.kinds.contains(&(event.kind as u16)))
                })
                .cloned()
                .collect();
            out.sort_by_key(|event| std::cmp::Reverse(event.created_at));
            out.truncate(query.limit);
            Ok(out)
        }
    }

    #[async_trait]
    impl BatchRelayClient for MockBatchClient {
        async fn query_authors_page(
            &mut self,
            relay: &str,
            authors: &[String],
            kinds: &[u16],
            since: u64,
            until: u64,
            limit: usize,
        ) -> Result<Vec<StoredNostrEvent>> {
            self.state.batch_reqs.fetch_add(1, Ordering::SeqCst);
            if *self.state.fail_all_relays.get(relay).unwrap_or(&false)
                || *self.state.fail_batch_relays.get(relay).unwrap_or(&false)
            {
                return Err(CatchupError("batch rejected".into()));
            }
            let is_slow = self
                .state
                .delay_by_relay
                .get(relay)
                .is_some_and(|delay| *delay >= Duration::from_millis(50));
            if is_slow {
                self.state.slow_active.store(true, Ordering::SeqCst);
            }
            if let Some(delay) = self.state.delay_by_relay.get(relay) {
                tokio::time::sleep(*delay).await;
            }
            if !is_slow && self.state.slow_active.load(Ordering::SeqCst) {
                self.state
                    .fast_finished_while_slow_active
                    .store(true, Ordering::SeqCst);
            }
            let mut out: Vec<StoredNostrEvent> = self
                .state
                .events_by_relay
                .get(relay)
                .into_iter()
                .flatten()
                .filter(|event| {
                    authors.contains(&event.pubkey)
                        && event.created_at >= since
                        && event.created_at <= until
                        && (kinds.is_empty() || kinds.contains(&(event.kind as u16)))
                })
                .cloned()
                .collect();
            out.sort_by_key(|event| std::cmp::Reverse(event.created_at));
            out.truncate(limit);
            Ok(out)
        }

        async fn fetch_single_author(
            &mut self,
            policy: &CatchupPolicy,
            author: &str,
            since: u64,
            until: u64,
            cap_on_budget: bool,
        ) -> Result<Vec<StoredNostrEvent>> {
            if cap_on_budget {
                fetch_catchup_author_capped(
                    self,
                    policy,
                    author,
                    since,
                    until,
                    policy.max_events_per_author,
                    policy.max_bytes_per_author,
                )
                .await
            } else {
                fetch_catchup_author(self, policy, author, since, until).await
            }
        }
    }

    fn make_event(id: usize, pubkey: &str, created_at: u64) -> StoredNostrEvent {
        StoredNostrEvent {
            id: format!("{id:064x}"),
            pubkey: pubkey.to_owned(),
            created_at,
            kind: 1,
            tags: Vec::new(),
            content: format!("note-{id}"),
            sig: "00".repeat(64),
        }
    }

    fn test_policy(relays: Vec<&str>, page_size: usize) -> CatchupPolicy {
        CatchupPolicy {
            base_root: "nhash1test".into(),
            authors_sha256: "a".repeat(64),
            author_count: 16,
            initial_since: 100,
            overlap_secs: 10,
            relays: relays.into_iter().map(str::to_owned).collect(),
            source_mode: CatchupSourceMode::BestEffort,
            kinds: vec![1, 5],
            page_size,
            max_pages_per_author: 16,
            max_events_per_author: 1000,
            max_bytes_per_author: 4 * 1024 * 1024,
            fetch_timeout_secs: 10,
            index_commit_batch_size: 64,
        }
    }

    #[tokio::test]
    async fn batched_per_relay_fetches_independently_and_matches_all_events() {
        let authors: Vec<String> = (1..=16).map(|i| format!("{i:064x}")).collect();
        let mut events_by_relay = BTreeMap::new();
        // Fast relay has empty set (1 batched REQ per chunk!).
        events_by_relay.insert("wss://fast.example".to_owned(), Vec::new());
        // Slow relay has events for 4 of the 16 authors.
        let slow_events = vec![
            make_event(1, &authors[0], 150),
            make_event(2, &authors[5], 140),
            make_event(3, &authors[11], 130),
            make_event(4, &authors[15], 120),
        ];
        events_by_relay.insert("wss://slow.example".to_owned(), slow_events);

        let mut delay_by_relay = BTreeMap::new();
        delay_by_relay.insert("wss://fast.example".to_owned(), Duration::from_millis(5));
        delay_by_relay.insert("wss://slow.example".to_owned(), Duration::from_millis(60));

        let mock = MockRelayState {
            events_by_relay,
            delay_by_relay,
            fail_batch_relays: BTreeMap::new(),
            fail_all_relays: BTreeMap::new(),
            batch_reqs: Arc::new(AtomicUsize::new(0)),
            single_reqs: Arc::new(AtomicUsize::new(0)),
            fast_finished_while_slow_active: Arc::new(AtomicBool::new(false)),
            slow_active: Arc::new(AtomicBool::new(false)),
        };

        let policy = Arc::new(test_policy(
            vec!["wss://fast.example", "wss://slow.example"],
            100,
        ));
        let prefetcher = RelayBatchPrefetcher::start(
            policy,
            CatchupRunSources::default(),
            Arc::new(authors.clone()),
            0..16,
            100,
            200,
            8,
            {
                let mock = mock.clone();
                move || MockBatchClient {
                    state: mock.clone(),
                }
            },
        );
        let handle = prefetcher.handle();
        let mut total_events = 0usize;
        for ordinal in 0..16 {
            let result = handle.take_author(ordinal).await.expect("author result");
            assert_eq!(result.sources.len(), 2);
            assert!(result
                .sources
                .iter()
                .all(|s| s.status == CatchupSourceStatus::Complete));
            total_events += result.events.len();
        }
        prefetcher.shutdown().await;
        assert_eq!(total_events, 4);
        assert_eq!(
            mock.single_reqs.load(Ordering::SeqCst),
            0,
            "unsaturated batches should require zero single-author fallback REQs"
        );
        // Fast relay: 2 chunks * 1 empty REQ = 2. Slow relay: 2 chunks * 3 REQs = 6.
        assert_eq!(mock.batch_reqs.load(Ordering::SeqCst), 8);
    }

    #[tokio::test]
    async fn saturated_rejected_and_offline_relays_fall_back_and_quarantine_cleanly() {
        let authors: Vec<String> = (1..=6).map(|i| format!("{i:064x}")).collect();
        let mut events_by_relay = BTreeMap::new();
        // Relay A saturates page_size=2 on batch -> falls back to exact per-author pagination.
        let relay_a_events = vec![
            make_event(10, &authors[0], 150),
            make_event(11, &authors[1], 140),
            make_event(12, &authors[2], 130),
        ];
        events_by_relay.insert("wss://a.example".to_owned(), relay_a_events);
        // Relay B rejects multi-author batch -> falls back to single-author and succeeds.
        events_by_relay.insert(
            "wss://b.example".to_owned(),
            vec![make_event(20, &authors[3], 160)],
        );
        // Relay C is offline -> falls back, fails once, then gets quarantined as Skipped.
        events_by_relay.insert("wss://c.example".to_owned(), Vec::new());

        let mut fail_batch_relays = BTreeMap::new();
        fail_batch_relays.insert("wss://b.example".to_owned(), true);
        let mut fail_all_relays = BTreeMap::new();
        fail_all_relays.insert("wss://c.example".to_owned(), true);

        let mock = MockRelayState {
            events_by_relay,
            delay_by_relay: BTreeMap::new(),
            fail_batch_relays,
            fail_all_relays,
            batch_reqs: Arc::new(AtomicUsize::new(0)),
            single_reqs: Arc::new(AtomicUsize::new(0)),
            fast_finished_while_slow_active: Arc::new(AtomicBool::new(false)),
            slow_active: Arc::new(AtomicBool::new(false)),
        };

        let policy = Arc::new(test_policy(
            vec!["wss://a.example", "wss://b.example", "wss://c.example"],
            2,
        ));
        let prefetcher = RelayBatchPrefetcher::start(
            policy,
            CatchupRunSources::default(),
            Arc::new(authors.clone()),
            0..6,
            100,
            200,
            3,
            {
                let mock = mock.clone();
                move || MockBatchClient {
                    state: mock.clone(),
                }
            },
        );
        let handle = prefetcher.handle();
        let mut ids = BTreeMap::new();
        let mut saw_failed_c = false;
        let mut saw_skipped_c = false;
        for ordinal in 0..6 {
            let result = handle.take_author(ordinal).await.expect("author result");
            assert_eq!(result.sources[0].status, CatchupSourceStatus::Complete);
            assert_eq!(result.sources[1].status, CatchupSourceStatus::Complete);
            match result.sources[2].status {
                CatchupSourceStatus::Failed => saw_failed_c = true,
                CatchupSourceStatus::Skipped => saw_skipped_c = true,
                CatchupSourceStatus::Complete => panic!("offline relay cannot succeed"),
            }
            for event in result.events {
                ids.insert(event.id.clone(), event);
            }
        }
        prefetcher.shutdown().await;
        assert_eq!(ids.len(), 4, "all 4 events recovered across fallbacks");
        assert!(saw_failed_c);
        assert!(saw_skipped_c);
    }

    #[tokio::test]
    async fn bisection_isolates_single_saturated_author_in_large_chunk() {
        let authors: Vec<String> = (1..=16).map(|i| format!("{i:064x}")).collect();
        let mut events_by_relay = BTreeMap::new();
        // Author 0 has 3 events (saturating page_size = 2); authors 1..15 have 0-1 events.
        events_by_relay.insert(
            "wss://bisect.example".to_owned(),
            vec![
                make_event(1, &authors[0], 110),
                make_event(2, &authors[0], 120),
                make_event(3, &authors[0], 130),
                make_event(4, &authors[11], 150),
            ],
        );
        let mock = MockRelayState {
            events_by_relay,
            delay_by_relay: BTreeMap::new(),
            fail_batch_relays: BTreeMap::new(),
            fail_all_relays: BTreeMap::new(),
            batch_reqs: Arc::new(AtomicUsize::new(0)),
            single_reqs: Arc::new(AtomicUsize::new(0)),
            fast_finished_while_slow_active: Arc::new(AtomicBool::new(false)),
            slow_active: Arc::new(AtomicBool::new(false)),
        };

        let policy = Arc::new(test_policy(vec!["wss://bisect.example"], 2));
        let prefetcher = RelayBatchPrefetcher::start(
            policy,
            CatchupRunSources::default(),
            Arc::new(authors.clone()),
            0..16,
            100,
            200,
            16,
            {
                let mock = mock.clone();
                move || MockBatchClient {
                    state: mock.clone(),
                }
            },
        );
        let handle = prefetcher.handle();
        let mut total_events = 0usize;
        for ordinal in 0..16 {
            let result = handle.take_author(ordinal).await.expect("author result");
            total_events += result.events.len();
        }
        prefetcher.shutdown().await;
        assert_eq!(total_events, 4);
        // Without bisection, all 16 authors fall back (~20 single-author page reqs).
        // With bisection (16 -> 8+8 -> 4+4 -> 2+2), only authors 0..2 fall back (~6 reqs).
        assert!(
            mock.single_reqs.load(Ordering::SeqCst) <= 8,
            "expected bisection to isolate saturated author, got single_reqs={}",
            mock.single_reqs.load(Ordering::SeqCst)
        );
    }
}
