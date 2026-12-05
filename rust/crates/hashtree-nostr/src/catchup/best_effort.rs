//! Optional source-relative availability policy. Failed partial sources never
//! contribute events, and a run quarantines failed sources across both workers.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::{
    fetch_catchup_author, CatchupError, CatchupPolicy, CatchupSource, CatchupSourceMode, Result,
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
            match fetch_catchup_author(source, &single, author, since, until).await {
                Ok(events) => (relay.clone(), Ok(events)),
                Err(error) => (relay.clone(), Err((false, error.to_string()))),
            }
        }
    }))
    .await;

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
                if policy.source_mode == CatchupSourceMode::Strict {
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
    Ok(CatchupAuthorResult {
        events: accepted.into_values().collect(),
        sources,
    })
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
}
