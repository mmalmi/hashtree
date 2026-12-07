//! Optional source-relative availability policy. Failed partial sources never
//! contribute events, and a run quarantines failed sources across both workers.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::{
    cap_author_events, fetch_catchup_author, fetch_catchup_author_capped, CatchupError,
    CatchupPolicy, CatchupSource, CatchupSourceMode, Result,
};
use crate::StoredNostrEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatchupSourceStatus {
    Complete,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatchupSourceCoverage {
    pub relay: String,
    pub status: CatchupSourceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug)]
pub struct CatchupAuthorResult {
    pub events: Vec<StoredNostrEvent>,
    pub sources: Vec<CatchupSourceCoverage>,
}

/// No clocks or persistent blacklist: each native invocation retries sources.
/// At most the two already-running author fetches can observe the first error
/// concurrently. Later authors skip that source without another network wait.
#[derive(Clone, Default)]
pub struct CatchupRunSources(Arc<Mutex<BTreeMap<String, String>>>);

impl CatchupRunSources {
    pub fn reason(&self, relay: &str) -> Option<String> {
        self.0
            .lock()
            .expect("catchup source lock poisoned")
            .get(relay)
            .cloned()
    }
    pub fn fail(&self, relay: &str, error: String) {
        self.0
            .lock()
            .expect("catchup source lock poisoned")
            .entry(relay.to_owned())
            .or_insert(error);
    }
}

pub async fn fetch_catchup_author_with_coverage(
    source: &mut impl CatchupSource,
    policy: &CatchupPolicy,
    run: &CatchupRunSources,
    author: &str,
    since: u64,
    until: u64,
) -> Result<CatchupAuthorResult> {
    if policy.source_mode == CatchupSourceMode::Strict {
        return Ok(CatchupAuthorResult {
            events: fetch_catchup_author(source, policy, author, since, until).await?,
            sources: policy
                .relays
                .iter()
                .map(|relay| CatchupSourceCoverage {
                    relay: relay.clone(),
                    status: CatchupSourceStatus::Complete,
                    error: None,
                })
                .collect(),
        });
    }
    let mut accepted = BTreeMap::new();
    let mut accepted_bytes = 0usize;
    let mut sources = Vec::with_capacity(policy.relays.len());
    for relay in &policy.relays {
        if let Some(error) = run.reason(relay) {
            sources.push(CatchupSourceCoverage {
                relay: relay.clone(),
                status: CatchupSourceStatus::Skipped,
                error: Some(error),
            });
            continue;
        }
        let mut single = policy.clone();
        single.relays = vec![relay.clone()];
        // A failed source has its own bounded attempt. It cannot spend the
        // healthy sources' page/event budget. Total fetch work remains bounded
        // by configured sources times the per-author policy limits.
        match fetch_catchup_author(source, &single, author, since, until).await {
            Ok(events) => {
                for event in events {
                    if accepted.contains_key(&event.id) {
                        continue;
                    }
                    accepted_bytes = accepted_bytes.saturating_add(
                        serde_json::to_vec(&event)
                            .map_err(|error| CatchupError(error.to_string()))?
                            .len(),
                    );
                    if accepted.len() >= policy.max_events_per_author
                        || accepted_bytes > policy.max_bytes_per_author
                    {
                        return Err(CatchupError(
                            "combined completed sources exceed the author event/byte budget".into(),
                        ));
                    }
                    accepted.insert(event.id.clone(), event);
                }
                sources.push(CatchupSourceCoverage {
                    relay: relay.clone(),
                    status: CatchupSourceStatus::Complete,
                    error: None,
                });
            }
            Err(error) => {
                let error = error.to_string().chars().take(256).collect::<String>();
                run.fail(relay, error.clone());
                sources.push(CatchupSourceCoverage {
                    relay: relay.clone(),
                    status: CatchupSourceStatus::Failed,
                    error: Some(error),
                });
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
    Ok(CatchupAuthorResult {
        events: accepted.into_values().collect(),
        sources,
    })
}

/// Query all relays for one author concurrently using independent per-relay
/// cursors so a slow or stalled relay never blocks faster relays.
pub async fn fetch_catchup_author_with_coverage_parallel<S: CatchupSource>(
    relay_sources: &mut [(String, S)],
    policy: &CatchupPolicy,
    run: &CatchupRunSources,
    author: &str,
    since: u64,
    until: u64,
) -> Result<CatchupAuthorResult> {
    fetch_catchup_author_with_coverage_parallel_inner(
        relay_sources,
        policy,
        run,
        author,
        since,
        until,
        policy.max_events_per_author,
        policy.max_bytes_per_author,
        false,
    )
    .await
}

/// Concurrent per-relay fetch that gracefully caps prolific authors to
/// `(max_events, max_bytes)` instead of failing or quarantining relays.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_catchup_author_with_coverage_capped_parallel<S: CatchupSource>(
    relay_sources: &mut [(String, S)],
    policy: &CatchupPolicy,
    run: &CatchupRunSources,
    author: &str,
    since: u64,
    until: u64,
    max_events: usize,
    max_bytes: usize,
) -> Result<CatchupAuthorResult> {
    fetch_catchup_author_with_coverage_parallel_inner(
        relay_sources,
        policy,
        run,
        author,
        since,
        until,
        max_events.min(policy.max_events_per_author),
        max_bytes.min(policy.max_bytes_per_author),
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn fetch_catchup_author_with_coverage_parallel_inner<S: CatchupSource>(
    relay_sources: &mut [(String, S)],
    policy: &CatchupPolicy,
    run: &CatchupRunSources,
    author: &str,
    since: u64,
    until: u64,
    max_events: usize,
    max_bytes: usize,
    cap_on_budget: bool,
) -> Result<CatchupAuthorResult> {
    if relay_sources.len() != policy.relays.len()
        || relay_sources
            .iter()
            .zip(&policy.relays)
            .any(|((relay, _), expected)| relay != expected)
    {
        return Err(CatchupError(
            "parallel catch-up sources must match policy relay order".into(),
        ));
    }

    let outcomes = futures::future::join_all(relay_sources.iter_mut().map(|(relay, source)| {
        let mut single = policy.clone();
        single.relays = vec![relay.clone()];
        let skipped_reason = if policy.source_mode == CatchupSourceMode::BestEffort {
            run.reason(relay)
        } else {
            None
        };
        async move {
            if let Some(error) = skipped_reason {
                return (relay.clone(), Err((true, error)));
            }
            let res = if cap_on_budget {
                fetch_catchup_author_capped(
                    source,
                    &single,
                    author,
                    since,
                    until,
                    max_events,
                    max_bytes,
                )
                .await
            } else {
                fetch_catchup_author(source, &single, author, since, until).await
            };
            match res {
                Ok(events) => (relay.clone(), Ok(events)),
                Err(error) => (relay.clone(), Err((false, error.to_string()))),
            }
        }
    }))
    .await;

    let best_effort = policy.source_mode == CatchupSourceMode::BestEffort;
    let mut accepted = BTreeMap::new();
    let mut accepted_bytes = 0usize;
    let mut sources = Vec::with_capacity(policy.relays.len());
    for (relay, outcome) in outcomes {
        match outcome {
            Ok(events) => {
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
                        if accepted.len() >= max_events || accepted_bytes > max_bytes {
                            return Err(CatchupError(
                                "combined completed sources exceed the author event/byte budget"
                                    .into(),
                            ));
                        }
                    }
                    accepted.insert(event.id.clone(), event);
                }
                sources.push(CatchupSourceCoverage {
                    relay,
                    status: CatchupSourceStatus::Complete,
                    error: None,
                });
            }
            Err((true, error)) => {
                sources.push(CatchupSourceCoverage {
                    relay,
                    status: CatchupSourceStatus::Skipped,
                    error: Some(error),
                });
            }
            Err((false, raw_error)) => {
                if !best_effort {
                    return Err(CatchupError(raw_error));
                }
                let error = raw_error.chars().take(256).collect::<String>();
                run.fail(&relay, error.clone());
                sources.push(CatchupSourceCoverage {
                    relay,
                    status: CatchupSourceStatus::Failed,
                    error: Some(error),
                });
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
        cap_author_events(collected, max_events, max_bytes)
    } else {
        collected
    };
    Ok(CatchupAuthorResult { events, sources })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catchup::CatchupQuery;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct DelayedMockSource {
        delay: Duration,
        fail: bool,
        events: Vec<StoredNostrEvent>,
        in_flight: Arc<AtomicUsize>,
        peak_in_flight: Arc<AtomicUsize>,
    }

    impl CatchupSource for DelayedMockSource {
        async fn query(
            &mut self,
            _relay: &str,
            _query: &CatchupQuery,
        ) -> Result<Vec<StoredNostrEvent>> {
            let active = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_in_flight.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            if self.fail {
                return Err(CatchupError("relay unavailable".into()));
            }
            Ok(self
                .events
                .iter()
                .filter(|event| {
                    event.created_at >= _query.since && event.created_at <= _query.until
                })
                .cloned()
                .collect())
        }
    }

    fn sample_event(id: &str, pubkey: &str, created_at: u64) -> StoredNostrEvent {
        StoredNostrEvent {
            id: id.to_string(),
            pubkey: pubkey.to_string(),
            created_at,
            kind: 1,
            tags: Vec::new(),
            content: "hi".to_string(),
            sig: "00".repeat(64),
        }
    }

    #[tokio::test]
    async fn parallel_relays_run_concurrently_and_preserve_coverage_order() {
        let author = "a".repeat(64);
        let policy = CatchupPolicy {
            base_root: "nhash1test".to_string(),
            authors_sha256: "b".repeat(64),
            author_count: 1,
            initial_since: 100,
            overlap_secs: 10,
            relays: vec![
                "wss://relay-a.example".to_string(),
                "wss://relay-b.example".to_string(),
                "wss://relay-c.example".to_string(),
            ],
            source_mode: CatchupSourceMode::BestEffort,
            kinds: vec![1],
            page_size: 10,
            max_pages_per_author: 4,
            max_events_per_author: 100,
            max_bytes_per_author: 1024 * 1024,
            fetch_timeout_secs: 10,
            index_commit_batch_size: 16,
        };
        let run = CatchupRunSources::default();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));
        let mut relay_sources = vec![
            (
                "wss://relay-a.example".to_string(),
                DelayedMockSource {
                    delay: Duration::from_millis(60),
                    fail: false,
                    events: vec![sample_event(&"1".repeat(64), &author, 150)],
                    in_flight: Arc::clone(&in_flight),
                    peak_in_flight: Arc::clone(&peak_in_flight),
                },
            ),
            (
                "wss://relay-b.example".to_string(),
                DelayedMockSource {
                    delay: Duration::from_millis(60),
                    fail: true,
                    events: Vec::new(),
                    in_flight: Arc::clone(&in_flight),
                    peak_in_flight: Arc::clone(&peak_in_flight),
                },
            ),
            (
                "wss://relay-c.example".to_string(),
                DelayedMockSource {
                    delay: Duration::from_millis(60),
                    fail: false,
                    events: vec![sample_event(&"2".repeat(64), &author, 160)],
                    in_flight: Arc::clone(&in_flight),
                    peak_in_flight: Arc::clone(&peak_in_flight),
                },
            ),
        ];

        let result = fetch_catchup_author_with_coverage_parallel(
            &mut relay_sources,
            &policy,
            &run,
            &author,
            100,
            200,
        )
        .await
        .expect("parallel best-effort fetch");
        assert_eq!(
            peak_in_flight.load(Ordering::SeqCst),
            3,
            "expected all 3 relays to execute concurrently"
        );
        assert_eq!(result.events.len(), 2);
        assert_eq!(
            result
                .sources
                .iter()
                .map(|s| (s.relay.as_str(), s.status))
                .collect::<Vec<_>>(),
            vec![
                ("wss://relay-a.example", CatchupSourceStatus::Complete),
                ("wss://relay-b.example", CatchupSourceStatus::Failed),
                ("wss://relay-c.example", CatchupSourceStatus::Complete),
            ]
        );
        // Second author skips failed relay-b without touching its source.
        let second = fetch_catchup_author_with_coverage_parallel(
            &mut relay_sources,
            &policy,
            &run,
            &author,
            100,
            200,
        )
        .await
        .expect("second parallel fetch");
        assert_eq!(second.sources[1].status, CatchupSourceStatus::Skipped);
    }

    fn sample_event_kind(id: &str, pubkey: &str, kind: u32, created_at: u64) -> StoredNostrEvent {
        StoredNostrEvent {
            id: id.to_string(),
            pubkey: pubkey.to_string(),
            created_at,
            kind,
            tags: Vec::new(),
            content: String::new(),
            sig: "b".repeat(128),
        }
    }

    #[test]
    fn cap_author_events_preserves_replaceables_and_newest_regular_events() {
        let author = "a".repeat(64);
        let events = vec![
            sample_event_kind(&format!("{:064x}", 1), &author, 0, 10),
            sample_event_kind(&format!("{:064x}", 2), &author, 0, 20), // newer kind 0 wins
            sample_event_kind(&format!("{:064x}", 3), &author, 3, 15),
            sample_event_kind(&format!("{:064x}", 4), &author, 1, 100),
            sample_event_kind(&format!("{:064x}", 5), &author, 1, 200),
            sample_event_kind(&format!("{:064x}", 6), &author, 1, 300),
            sample_event_kind(&format!("{:064x}", 7), &author, 1, 400),
        ];
        let capped = cap_author_events(events, 4, 1024 * 1024);
        let ids: Vec<String> = capped.iter().map(|e| e.id.clone()).collect();
        assert_eq!(capped.len(), 4);
        assert!(ids.contains(&format!("{:064x}", 2)), "latest kind 0 retained");
        assert!(ids.contains(&format!("{:064x}", 3)), "kind 3 retained");
        assert!(ids.contains(&format!("{:064x}", 7)), "newest note retained");
        assert!(
            ids.contains(&format!("{:064x}", 6)),
            "second newest note retained"
        );
        assert!(
            !ids.contains(&format!("{:064x}", 1)),
            "older replaceable coalesced"
        );
        assert!(
            !ids.contains(&format!("{:064x}", 4)),
            "oldest regular trimmed"
        );
    }

    #[test]
    fn distance_budgets_scale_by_hop_and_respect_policy_ceiling() {
        use crate::catchup::author_catchup_budget_for_distance;
        assert_eq!(
            author_catchup_budget_for_distance(Some(0), 65_536, 64 * 1024 * 1024),
            (65_536, 64 * 1024 * 1024)
        );
        assert_eq!(
            author_catchup_budget_for_distance(Some(1), 65_536, 64 * 1024 * 1024),
            (10_000, 16 * 1024 * 1024)
        );
        assert_eq!(
            author_catchup_budget_for_distance(Some(2), 65_536, 64 * 1024 * 1024),
            (4_000, 8 * 1024 * 1024)
        );
        assert_eq!(
            author_catchup_budget_for_distance(Some(3), 65_536, 64 * 1024 * 1024),
            (1_000, 4 * 1024 * 1024)
        );
        assert_eq!(
            author_catchup_budget_for_distance(Some(4), 65_536, 64 * 1024 * 1024),
            (400, 2 * 1024 * 1024)
        );
        assert_eq!(
            author_catchup_budget_for_distance(Some(4), 100, 50_000),
            (100, 50_000)
        );
    }

    struct ProlificMockSource {
        events: Vec<StoredNostrEvent>,
        meta_queries: usize,
    }

    impl CatchupSource for ProlificMockSource {
        async fn query(
            &mut self,
            _relay: &str,
            query: &CatchupQuery,
        ) -> Result<Vec<StoredNostrEvent>> {
            if !query.kinds.is_empty() {
                self.meta_queries += 1;
            }
            let mut matched: Vec<StoredNostrEvent> = self
                .events
                .iter()
                .filter(|e| {
                    e.pubkey == query.author
                        && e.created_at >= query.since
                        && e.created_at <= query.until
                        && (query.kinds.is_empty() || query.kinds.contains(&(e.kind as u16)))
                })
                .cloned()
                .collect();
            matched.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
            matched.truncate(query.limit);
            Ok(matched)
        }
    }

    #[tokio::test]
    async fn best_effort_caps_prolific_author_without_quarantining_relay() {
        let author = "c".repeat(64);
        let mut events = vec![sample_event_kind(&format!("{:064x}", 1), &author, 0, 10)];
        for i in 2..=30u64 {
            events.push(sample_event_kind(
                &format!("{:064x}", i),
                &author,
                1,
                100 + i,
            ));
        }
        let policy = CatchupPolicy {
            base_root: "root".into(),
            authors_sha256: "0".repeat(64),
            author_count: 1,
            initial_since: 1,
            overlap_secs: 0,
            relays: vec!["wss://relay-a.example".to_string()],
            source_mode: CatchupSourceMode::BestEffort,
            kinds: Vec::new(),
            page_size: 10,
            max_pages_per_author: 10,
            max_events_per_author: 5,
            max_bytes_per_author: 1024 * 1024,
            fetch_timeout_secs: 10,
            index_commit_batch_size: 16,
        };
        let run = CatchupRunSources::default();
        let mut relay_sources = vec![(
            "wss://relay-a.example".to_string(),
            ProlificMockSource {
                events,
                meta_queries: 0,
            },
        )];
        let result = fetch_catchup_author_with_coverage_capped_parallel(
            &mut relay_sources,
            &policy,
            &run,
            &author,
            1,
            200,
            5,
            1024 * 1024,
        )
        .await
        .expect("capped prolific author should truncate instead of failing");
        assert_eq!(result.sources[0].status, CatchupSourceStatus::Complete);
        assert!(
            run.reason("wss://relay-a.example").is_none(),
            "relay must not be quarantined when an author exceeds event budget"
        );
        assert_eq!(
            relay_sources[0].1.meta_queries, 1,
            "should fetch missing core metadata"
        );
        assert_eq!(result.events.len(), 5);
        assert!(
            result.events.iter().any(|e| e.kind == 0),
            "old kind-0 profile must be preserved even when capped by newer kind-1 spam"
        );
    }
}
