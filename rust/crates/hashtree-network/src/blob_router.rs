//! Adaptive routing across opaque blob sources.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::ops::RangeInclusive;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{stream::FuturesUnordered, FutureExt, StreamExt};
use hashtree_core::{
    BlobReply, BlobRequest, BlobRoute, BlobRouteContext, Hash, Store, StoreError, BLOB_DEFAULT_HTL,
    BLOB_MAX_BYTES, BLOB_MAX_HTL,
};
use tokio::sync::{Mutex, RwLock};
use tokio::time::Instant;

const OUTCOME_DECAY: f64 = 0.88;
const DEFAULT_PRIOR_RTT_MS: f64 = 35.0;
const DEFAULT_PRIOR_MS_PER_MIB: f64 = 80.0;
const UNTRIED_EXPECTED_TIME_MS: f64 = 18.0;
const SIZE_LINEAR_THRESHOLD_MIB: f64 = 0.125;
const LARGE_HEDGE_BEATEN_THRESHOLD_MIB: f64 = 0.25;
const STALENESS_TIME_HALF_LIFE_S: f64 = 12.0;
const STALENESS_SKIP_GRACE: u64 = 4;
const STALENESS_SKIP_HALF_LIFE: f64 = 32.0;
const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;

/// Stable, application-owned identity for one opaque route.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BlobRouteIdentity(String);

impl BlobRouteIdentity {
    pub fn new(identity: impl Into<String>) -> Self {
        Self(identity.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for BlobRouteIdentity {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for BlobRouteIdentity {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// Whether an attempt on a route spends the reader's money.
///
/// The router never hedges on cost: a paid route is attempted only after
/// every free route of the search has finished without data, and paid routes
/// are attempted one at a time.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum BlobRouteCost {
    #[default]
    Free,
    Paid,
}

/// One route registered with the outer router.
#[derive(Clone)]
pub struct BlobRouteEntry {
    pub identity: BlobRouteIdentity,
    pub route: Arc<dyn BlobRoute>,
    pub cost: BlobRouteCost,
}

impl BlobRouteEntry {
    /// A route that costs nothing to ask.
    pub fn new(identity: impl Into<BlobRouteIdentity>, route: Arc<dyn BlobRoute>) -> Self {
        Self {
            identity: identity.into(),
            route,
            cost: BlobRouteCost::Free,
        }
    }

    /// A route that may pay for what it returns.
    pub fn paid(identity: impl Into<BlobRouteIdentity>, route: Arc<dyn BlobRoute>) -> Self {
        Self {
            cost: BlobRouteCost::Paid,
            ..Self::new(identity, route)
        }
    }
}

/// Fixed bounds for one in-memory router.
#[derive(Clone, Copy, Debug)]
pub struct BlobRouterConfig {
    pub request_timeout: Duration,
    pub max_routes: usize,
    pub max_route_attempts: usize,
    pub route_attempt_budget: usize,
    pub max_in_flight: usize,
    pub hedge_delay: Duration,
    pub initial_cooldown: Duration,
    pub max_cooldown: Duration,
    pub exploration_interval: u64,
}

impl Default for BlobRouterConfig {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(10),
            max_routes: 32,
            max_route_attempts: 32,
            route_attempt_budget: 4,
            max_in_flight: 2,
            hedge_delay: Duration::from_millis(75),
            initial_cooldown: Duration::from_millis(250),
            max_cooldown: Duration::from_secs(10),
            exploration_interval: 0,
        }
    }
}

#[derive(Clone, Debug)]
struct RouteOutcomes {
    successes: f64,
    misses: f64,
    failures: f64,
    timeouts: f64,
    observations: u64,
    successful_latency_ms: Option<f64>,
    rtt_var_ms: f64,
    ms_per_mib: Option<f64>,
    miss_latency_ms: Option<f64>,
    consecutive_failures: u32,
    consecutive_hedge_losses: u32,
    cooldown_until: Option<Instant>,
    last_attempt: Option<Instant>,
    last_search: u64,
}

impl Default for RouteOutcomes {
    fn default() -> Self {
        Self {
            successes: 0.0,
            misses: 0.0,
            failures: 0.0,
            timeouts: 0.0,
            observations: 0,
            successful_latency_ms: None,
            rtt_var_ms: 25.0,
            ms_per_mib: None,
            miss_latency_ms: None,
            consecutive_failures: 0,
            consecutive_hedge_losses: 0,
            cooldown_until: None,
            last_attempt: None,
            last_search: 0,
        }
    }
}

impl RouteOutcomes {
    fn decay(&mut self) {
        self.successes *= OUTCOME_DECAY;
        self.misses *= OUTCOME_DECAY;
        self.failures *= OUTCOME_DECAY;
        self.timeouts *= OUTCOME_DECAY;
    }

    fn predict_hit_ms(&self, expected_bytes: Option<usize>) -> f64 {
        let base = self.successful_latency_ms.unwrap_or(DEFAULT_PRIOR_RTT_MS);
        let mb = expected_bytes
            .filter(|&bytes| bytes > 0)
            .map(|bytes| bytes as f64 / BYTES_PER_MIB)
            .unwrap_or(0.0);
        if mb <= SIZE_LINEAR_THRESHOLD_MIB {
            return base;
        }
        base + self.ms_per_mib.unwrap_or(DEFAULT_PRIOR_MS_PER_MIB) * mb
    }

    /// Expected Time-to-Blob (Smith index + size-linear RTT/bandwidth + untried optimism + staleness decay).
    /// Lower values are preferred.
    fn expected_time_ms(
        &self,
        expected_bytes: Option<usize>,
        now: Instant,
        searches: u64,
        tier_route_count: usize,
    ) -> f64 {
        if self.observations == 0 {
            return UNTRIED_EXPECTED_TIME_MS;
        }

        let idle_sec = self
            .last_attempt
            .map(|last| now.saturating_duration_since(last).as_secs_f64())
            .unwrap_or(0.0);
        let skipped = searches.saturating_sub(self.last_search);
        let sd_time = if idle_sec > 1.0 {
            0.5f64.powf(idle_sec / STALENESS_TIME_HALF_LIFE_S)
        } else {
            1.0
        };
        let sd_skip = if skipped > STALENESS_SKIP_GRACE {
            0.5f64.powf((skipped - STALENESS_SKIP_GRACE) as f64 / STALENESS_SKIP_HALF_LIFE)
        } else {
            1.0
        };
        let sd = sd_time.min(sd_skip);

        let h = self.successes * sd;
        let m = self.misses * sd;
        let err = self.failures * sd;
        let to = self.timeouts * sd;
        let n = h + m + err + to;

        let mean_p = (h + 1.1) / (n + 2.0);
        let ucb = ((((searches as f64) + 2.0).ln()) / (n + 2.0)).sqrt() * 0.14;
        let p_hit = (mean_p + ucb).clamp(0.02, 0.99);

        let hit_ms = self.predict_hit_ms(expected_bytes);
        let raw_miss_ms = self.miss_latency_ms.unwrap_or_else(|| hit_ms.min(90.0));
        let eff_miss_ms = if tier_route_count > 1 {
            raw_miss_ms.min((hit_ms * 2.5).max(120.0))
        } else {
            raw_miss_ms
        };
        let hard_err_rate = err / (n + 1.5);
        let timeout_rate = to / (n + 1.5);

        hit_ms + ((1.0 - p_hit) / p_hit) * eff_miss_ms + hard_err_rate * 110.0 + timeout_rate * 25.0
    }

    fn compute_hedge_delay(
        &self,
        configured: Duration,
        expected_bytes: Option<usize>,
    ) -> Duration {
        if configured.is_zero() || self.successful_latency_ms.is_none() {
            return configured;
        }
        let configured_ms = configured.as_secs_f64() * 1_000.0;
        let pred = self.predict_hit_ms(expected_bytes);
        let n = self.successes + self.misses + self.failures + self.timeouts;
        let p_hit = (self.successes + 1.0) / (n + 2.0);
        let tail_guard = pred + 1.6 * self.rtt_var_ms;
        let raw = if p_hit >= 0.80 {
            tail_guard
        } else {
            tail_guard.min((pred * 1.1).max(20.0))
        };
        let mb = expected_bytes
            .filter(|&bytes| bytes > 0)
            .map(|bytes| bytes as f64 / BYTES_PER_MIB)
            .unwrap_or(0.0);
        let min_hedge = configured_ms.min(15.0);
        let max_hedge = if mb > LARGE_HEDGE_BEATEN_THRESHOLD_MIB {
            (pred * 1.35).max(400.0).min(1_500.0)
        } else {
            configured_ms.max(400.0)
        };
        Duration::from_secs_f64(raw.clamp(min_hedge, max_hedge) / 1_000.0)
    }
}

#[derive(Default)]
struct RouterState {
    searches: u64,
    outcomes: HashMap<BlobRouteIdentity, RouteOutcomes>,
}

/// Read-only view of bounded, decaying route outcomes.
#[derive(Clone, Debug)]
pub struct BlobRouteOutcomeSnapshot {
    pub successful_weight: f64,
    pub miss_weight: f64,
    pub failure_weight: f64,
    pub timeout_weight: f64,
    pub successful_latency_ms: Option<f64>,
    pub miss_latency_ms: Option<f64>,
    pub ms_per_mib: Option<f64>,
    pub expected_time_ms: f64,
    pub cooling_down: bool,
}

enum AttemptOutcome {
    Data {
        identity: BlobRouteIdentity,
        data: Vec<u8>,
        elapsed: Duration,
    },
    NoResult {
        identity: BlobRouteIdentity,
        elapsed: Duration,
    },
    Failure {
        identity: BlobRouteIdentity,
        message: String,
        elapsed: Duration,
    },
}

struct PendingAttempt {
    started: Instant,
    hedge_delay: Duration,
}

type AttemptFuture<'a> = Pin<Box<dyn Future<Output = AttemptOutcome> + Send + 'a>>;

#[allow(clippy::too_many_arguments)]
async fn launch_attempt<'a>(
    router: &'a BlobRouter,
    ordered: &[BlobRouteEntry],
    attempted: &mut usize,
    pending: &mut FuturesUnordered<AttemptFuture<'a>>,
    pending_attempts: &mut HashMap<BlobRouteIdentity, PendingAttempt>,
    request: BlobRequest,
    route_context: BlobRouteContext,
    expected_bytes: Option<usize>,
) -> Duration {
    let entry = ordered[*attempted].clone();
    *attempted += 1;
    let hedge_delay = router.compute_hedge_delay(&entry.identity, expected_bytes).await;
    let started = Instant::now();
    pending_attempts.insert(
        entry.identity.clone(),
        PendingAttempt {
            started,
            hedge_delay,
        },
    );
    pending.push(
        async move {
            // A later hedge can win before this attempt produces an outcome.
            router.record_attempt(&entry).await;
            let route_started = Instant::now();
            let result = AssertUnwindSafe(entry.route.route_with_context(request, route_context))
                .catch_unwind()
                .await;
            let elapsed = route_started.elapsed();
            match result {
                Ok(Ok(BlobReply::Data(data))) => AttemptOutcome::Data {
                    identity: entry.identity,
                    data,
                    elapsed,
                },
                Ok(Ok(BlobReply::NoResult)) => AttemptOutcome::NoResult {
                    identity: entry.identity,
                    elapsed,
                },
                Ok(Err(error)) => AttemptOutcome::Failure {
                    identity: entry.identity,
                    message: error.to_string(),
                    elapsed,
                },
                Err(_) => AttemptOutcome::Failure {
                    identity: entry.identity,
                    message: "route panicked".to_string(),
                    elapsed,
                },
            }
        }
        .boxed(),
    );
    hedge_delay
}

/// Whether the next route in order may start now. A free route may hedge up
/// to `max_in_flight`; a paid one waits until nothing else is in flight, and
/// free routes sort first, so by then every free route has finished.
fn may_launch(
    ordered: &[BlobRouteEntry],
    attempted: usize,
    max_attempts: usize,
    in_flight: usize,
    max_in_flight: usize,
) -> bool {
    if attempted >= max_attempts {
        return false;
    }
    match ordered.get(attempted).map(|entry| entry.cost) {
        Some(BlobRouteCost::Free) => in_flight < max_in_flight,
        Some(BlobRouteCost::Paid) => in_flight == 0,
        None => false,
    }
}

/// One adaptive read router. Routes remain opaque and own any peer sets behind
/// them; the router only orders route identities and bounds route attempts.
pub struct BlobRouter {
    routes: RwLock<Vec<BlobRouteEntry>>,
    state: Mutex<RouterState>,
    cache: Option<Arc<dyn Store>>,
    config: BlobRouterConfig,
}

impl BlobRouter {
    pub fn new(
        routes: Vec<BlobRouteEntry>,
        cache: Option<Arc<dyn Store>>,
        config: BlobRouterConfig,
    ) -> Result<Self, StoreError> {
        validate_routes(&routes, config.max_routes)?;
        let outcomes = routes
            .iter()
            .map(|entry| (entry.identity.clone(), RouteOutcomes::default()))
            .collect();
        Ok(Self {
            routes: RwLock::new(routes),
            state: Mutex::new(RouterState {
                searches: 0,
                outcomes,
            }),
            cache,
            config,
        })
    }

    /// Replace the route set. Outcome state survives only when both identity
    /// and the exact route allocation are unchanged; provider replacement is
    /// therefore immediately eligible for recovery.
    pub async fn set_routes(&self, routes: Vec<BlobRouteEntry>) -> Result<(), StoreError> {
        validate_routes(&routes, self.config.max_routes)?;
        let mut current = self.routes.write().await;
        let old_routes: HashMap<_, _> = current
            .iter()
            .map(|entry| (entry.identity.clone(), Arc::clone(&entry.route)))
            .collect();
        let mut state = self.state.lock().await;
        state.outcomes.retain(|identity, _| {
            routes.iter().any(|entry| {
                &entry.identity == identity
                    && old_routes
                        .get(identity)
                        .is_some_and(|old| Arc::ptr_eq(old, &entry.route))
            })
        });
        for entry in &routes {
            state.outcomes.entry(entry.identity.clone()).or_default();
        }
        *current = routes;
        Ok(())
    }

    pub async fn route_count(&self) -> usize {
        self.routes.read().await.len()
    }

    /// The registered routes, for an owner that adds to the set.
    pub async fn routes(&self) -> Vec<BlobRouteEntry> {
        self.routes.read().await.clone()
    }

    pub async fn outcomes(&self) -> HashMap<BlobRouteIdentity, BlobRouteOutcomeSnapshot> {
        self.outcomes_for_size(None).await
    }

    pub async fn outcomes_for_size(
        &self,
        expected_bytes: Option<usize>,
    ) -> HashMap<BlobRouteIdentity, BlobRouteOutcomeSnapshot> {
        let routes = self.routes.read().await;
        let mut tier_counts: HashMap<BlobRouteCost, usize> = HashMap::new();
        let mut tier_by_id: HashMap<BlobRouteIdentity, BlobRouteCost> = HashMap::new();
        for entry in routes.iter() {
            *tier_counts.entry(entry.cost).or_insert(0) += 1;
            tier_by_id.insert(entry.identity.clone(), entry.cost);
        }
        drop(routes);

        let now = Instant::now();
        let state = self.state.lock().await;
        let searches = state.searches;
        let fallback_count = state.outcomes.len().max(1);
        state
            .outcomes
            .iter()
            .map(|(identity, outcome)| {
                let tier_count = tier_by_id
                    .get(identity)
                    .and_then(|cost| tier_counts.get(cost))
                    .copied()
                    .unwrap_or(fallback_count);
                (
                    identity.clone(),
                    BlobRouteOutcomeSnapshot {
                        successful_weight: outcome.successes,
                        miss_weight: outcome.misses,
                        failure_weight: outcome.failures,
                        timeout_weight: outcome.timeouts,
                        successful_latency_ms: outcome.successful_latency_ms,
                        miss_latency_ms: outcome.miss_latency_ms,
                        ms_per_mib: outcome.ms_per_mib,
                        expected_time_ms: outcome.expected_time_ms(
                            expected_bytes,
                            now,
                            searches,
                            tier_count,
                        ),
                        cooling_down: outcome.cooldown_until.is_some_and(|until| until > now),
                    },
                )
            })
            .collect()
    }

    pub async fn get(
        &self,
        hash: &Hash,
        preferred: Option<&[BlobRouteIdentity]>,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.get_with_size_hint(hash, preferred, None).await
    }

    pub async fn get_with_size_hint(
        &self,
        hash: &Hash,
        preferred: Option<&[BlobRouteIdentity]>,
        expected_bytes: Option<usize>,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.search(
            BlobRequest {
                hash: *hash,
                htl: BLOB_DEFAULT_HTL,
            },
            preferred,
            None,
            BlobRouteCost::Free..=BlobRouteCost::Paid,
            expected_bytes,
        )
        .await
    }

    pub async fn get_request(
        &self,
        request: BlobRequest,
        preferred: Option<&[BlobRouteIdentity]>,
        outer_context: Option<BlobRouteContext>,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.get_request_within_cost(request, preferred, outer_context, BlobRouteCost::Paid)
            .await
    }

    /// [`Self::get_request`] over the routes that cost at most `max_cost`.
    /// With [`BlobRouteCost::Free`] the search never spends money: use it for
    /// a read made on behalf of someone else.
    pub async fn get_request_within_cost(
        &self,
        request: BlobRequest,
        preferred: Option<&[BlobRouteIdentity]>,
        outer_context: Option<BlobRouteContext>,
        max_cost: BlobRouteCost,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let tiers = BlobRouteCost::Free..=max_cost;
        self.search(request, preferred, outer_context, tiers, None)
            .await
    }

    /// [`Self::get_request`] over the routes of one tier only. An owner that
    /// also reads from sources outside this router searches the free tier
    /// beside them, and the paid tier once all of them finished without data.
    pub async fn get_request_at_cost(
        &self,
        request: BlobRequest,
        preferred: Option<&[BlobRouteIdentity]>,
        outer_context: Option<BlobRouteContext>,
        cost: BlobRouteCost,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.search(request, preferred, outer_context, cost..=cost, None)
            .await
    }

    async fn search(
        &self,
        request: BlobRequest,
        preferred: Option<&[BlobRouteIdentity]>,
        outer_context: Option<BlobRouteContext>,
        tiers: RangeInclusive<BlobRouteCost>,
        expected_bytes: Option<usize>,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        if request.htl > BLOB_MAX_HTL {
            return Err(StoreError::Other(format!(
                "Hashtree blob HTL {} exceeds the maximum of {BLOB_MAX_HTL}",
                request.htl
            )));
        }

        let now = Instant::now();
        let own_deadline = now + self.config.request_timeout;
        let deadline = outer_context
            .map(|context| Instant::from_std(context.deadline).min(own_deadline))
            .unwrap_or(own_deadline);
        if deadline <= now {
            return Err(StoreError::Other(
                "blob retrieval deadline expired before the search started".to_string(),
            ));
        }
        let outer_budget = outer_context
            .map(|context| context.attempt_budget)
            .unwrap_or(self.config.max_route_attempts);
        let max_attempts = self.config.max_route_attempts.min(outer_budget);
        if max_attempts == 0 {
            return Err(StoreError::Other(
                "blob retrieval has no route attempt budget".to_string(),
            ));
        }

        let ordered = self.ordered_routes(preferred, tiers, expected_bytes).await;
        if ordered.is_empty() {
            return Ok(None);
        }
        let max_attempts = max_attempts.min(ordered.len());
        let max_in_flight = self.config.max_in_flight.max(1).min(max_attempts);
        let route_context = BlobRouteContext {
            deadline: deadline.into_std(),
            attempt_budget: self.config.route_attempt_budget.min(outer_budget).max(1),
        };

        let mut pending = FuturesUnordered::new();
        let mut pending_attempts: HashMap<BlobRouteIdentity, PendingAttempt> = HashMap::new();
        let mut attempted = 0usize;
        let mut failures = Vec::new();
        let first_hedge = launch_attempt(
            self,
            &ordered,
            &mut attempted,
            &mut pending,
            &mut pending_attempts,
            request,
            route_context,
            expected_bytes,
        )
        .await;
        let mut next_hedge = Instant::now() + first_hedge;
        let deadline_sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(deadline_sleep);

        loop {
            if pending.is_empty() {
                if attempted < max_attempts {
                    let hedge = launch_attempt(
                        self,
                        &ordered,
                        &mut attempted,
                        &mut pending,
                        &mut pending_attempts,
                        request,
                        route_context,
                        expected_bytes,
                    )
                    .await;
                    next_hedge = Instant::now() + hedge;
                } else {
                    break;
                }
            }

            let hedge_at = next_hedge.min(deadline);
            tokio::select! {
                _ = &mut deadline_sleep => {
                    let expired_at = Instant::now();
                    for (identity, attempt) in pending_attempts.drain() {
                        self.record_timeout(
                            &identity,
                            expired_at.saturating_duration_since(attempt.started),
                        )
                        .await;
                    }
                    return Err(StoreError::Other(
                        "blob retrieval deadline expired before the search completed".to_string(),
                    ));
                }
                outcome = pending.next() => {
                    let Some(outcome) = outcome else { continue };
                    let identity = match &outcome {
                        AttemptOutcome::Data { identity, .. }
                        | AttemptOutcome::NoResult { identity, .. }
                        | AttemptOutcome::Failure { identity, .. } => identity.clone(),
                    };
                    let winner_attempt = pending_attempts.remove(&identity);
                    match outcome {
                        AttemptOutcome::Data { identity, data, elapsed } => {
                            if data.len() > BLOB_MAX_BYTES {
                                let message = format!(
                                    "route {} returned {} bytes, exceeding the {BLOB_MAX_BYTES}-byte limit",
                                    identity.as_str(),
                                    data.len()
                                );
                                self.record_failure(&identity, elapsed).await;
                                failures.push(message);
                            } else if hashtree_core::sha256(&data) != request.hash {
                                let message = format!(
                                    "route {} returned content with the wrong hash",
                                    identity.as_str()
                                );
                                self.record_failure(&identity, elapsed).await;
                                failures.push(message);
                            } else {
                                let settled_at = Instant::now();
                                let observed_bytes = expected_bytes.unwrap_or(0).max(data.len());
                                self.record_success(&identity, elapsed, data.len()).await;
                                if !self.config.hedge_delay.is_zero() {
                                    if let Some(winner) = winner_attempt {
                                        let beaten: Vec<(BlobRouteIdentity, Duration)> =
                                            pending_attempts
                                                .iter()
                                                .filter_map(|(other_id, other)| {
                                                    let other_elapsed = settled_at
                                                        .saturating_duration_since(other.started);
                                                    (other.started <= winner.started
                                                        && other_elapsed >= other.hedge_delay)
                                                        .then(|| (other_id.clone(), other_elapsed))
                                                })
                                                .collect();
                                        if !beaten.is_empty() {
                                            self.record_hedge_beaten(
                                                &beaten,
                                                observed_bytes,
                                                settled_at,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                if let Some(cache) = &self.cache {
                                    if !cache.has(&request.hash).await.unwrap_or(false) {
                                        let _ = cache.put(request.hash, data.clone()).await;
                                    }
                                }
                                return Ok(Some(data));
                            }
                        }
                        AttemptOutcome::NoResult { identity, elapsed } => {
                            self.record_no_result(&identity, elapsed).await;
                        }
                        AttemptOutcome::Failure { identity, message, elapsed } => {
                            self.record_failure(&identity, elapsed).await;
                            failures.push(format!("route {}: {message}", identity.as_str()));
                        }
                    }
                    if may_launch(&ordered, attempted, max_attempts, pending.len(), max_in_flight) {
                        let hedge = launch_attempt(
                            self,
                            &ordered,
                            &mut attempted,
                            &mut pending,
                            &mut pending_attempts,
                            request,
                            route_context,
                            expected_bytes,
                        )
                        .await;
                        next_hedge = Instant::now() + hedge;
                    }
                }
                _ = tokio::time::sleep_until(hedge_at), if may_launch(&ordered, attempted, max_attempts, pending.len(), max_in_flight) => {
                    let hedge = launch_attempt(
                        self,
                        &ordered,
                        &mut attempted,
                        &mut pending,
                        &mut pending_attempts,
                        request,
                        route_context,
                        expected_bytes,
                    )
                    .await;
                    next_hedge = Instant::now() + hedge;
                }
            }
        }

        if attempted < ordered.len() {
            return Err(StoreError::Other(format!(
                "blob retrieval exhausted its bounded route attempt budget ({attempted}/{})",
                ordered.len()
            )));
        }
        if let Some(message) = failures.into_iter().next() {
            return Err(StoreError::Other(format!(
                "blob retrieval was incomplete: {message}"
            )));
        }
        Ok(None)
    }

    async fn compute_hedge_delay(
        &self,
        identity: &BlobRouteIdentity,
        expected_bytes: Option<usize>,
    ) -> Duration {
        if self.config.hedge_delay.is_zero() {
            return Duration::ZERO;
        }
        let state = self.state.lock().await;
        state
            .outcomes
            .get(identity)
            .map(|outcome| outcome.compute_hedge_delay(self.config.hedge_delay, expected_bytes))
            .unwrap_or(self.config.hedge_delay)
    }

    /// Routes in the order of attempt: every free route before any paid one,
    /// and within a tier by preference, cooldown, and expected time-to-blob.
    async fn ordered_routes(
        &self,
        preferred: Option<&[BlobRouteIdentity]>,
        tiers: RangeInclusive<BlobRouteCost>,
        expected_bytes: Option<usize>,
    ) -> Vec<BlobRouteEntry> {
        let routes: Vec<(usize, BlobRouteEntry)> = self
            .routes
            .read()
            .await
            .iter()
            .enumerate()
            .filter(|(_, entry)| tiers.contains(&entry.cost))
            .map(|(index, entry)| (index, entry.clone()))
            .collect();
        let preferred_order: Option<HashMap<&BlobRouteIdentity, usize>> =
            preferred.filter(|slice| !slice.is_empty()).map(|slice| {
                slice
                    .iter()
                    .enumerate()
                    .map(|(index, identity)| (identity, index))
                    .collect()
            });

        let mut tier_counts: HashMap<BlobRouteCost, usize> = HashMap::new();
        for (_, entry) in &routes {
            *tier_counts.entry(entry.cost).or_insert(0) += 1;
        }

        let now = Instant::now();
        let mut state = self.state.lock().await;
        state.searches = state.searches.wrapping_add(1);
        let searches = state.searches;
        let explore = self.config.exploration_interval > 0
            && searches.is_multiple_of(self.config.exploration_interval);
        let default_stats = RouteOutcomes::default();
        let mut ordered = routes;
        ordered.sort_by(|(left_idx, left), (right_idx, right)| {
            if left.cost != right.cost {
                return left.cost.cmp(&right.cost);
            }
            if let Some(ref pref) = preferred_order {
                match (pref.get(&left.identity), pref.get(&right.identity)) {
                    (Some(left), Some(right)) => return left.cmp(right),
                    (Some(_), None) => return std::cmp::Ordering::Less,
                    (None, Some(_)) => return std::cmp::Ordering::Greater,
                    (None, None) => {}
                }
            }
            let left_stats = state.outcomes.get(&left.identity).unwrap_or(&default_stats);
            let right_stats = state
                .outcomes
                .get(&right.identity)
                .unwrap_or(&default_stats);
            let left_cooling = left_stats.cooldown_until.is_some_and(|until| until > now);
            let right_cooling = right_stats.cooldown_until.is_some_and(|until| until > now);
            let tier_count = tier_counts.get(&left.cost).copied().unwrap_or(1);
            let left_etb = left_stats.expected_time_ms(expected_bytes, now, searches, tier_count);
            let right_etb = right_stats.expected_time_ms(expected_bytes, now, searches, tier_count);
            left_cooling
                .cmp(&right_cooling)
                .then_with(|| {
                    if (left_etb - right_etb).abs() > 1e-6 {
                        left_etb
                            .partial_cmp(&right_etb)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| left_stats.last_search.cmp(&right_stats.last_search))
                .then_with(|| left_stats.last_attempt.cmp(&right_stats.last_attempt))
                .then_with(|| left_idx.cmp(right_idx))
        });
        if explore {
            // Promote one non-cooling-down probe per tier, keeping the usual ranking for backups.
            for tier in ordered.chunk_by_mut(|(_, left), (_, right)| left.cost == right.cost) {
                let first = match preferred_order {
                    Some(ref pref) => {
                        tier.partition_point(|(_, entry)| pref.contains_key(&entry.identity))
                    }
                    None => 0,
                };
                let candidates = &mut tier[first..];
                if let Some((probe, _)) = candidates
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, entry))| {
                        !state
                            .outcomes
                            .get(&entry.identity)
                            .and_then(|stats| stats.cooldown_until)
                            .is_some_and(|until| until > now)
                    })
                    .min_by_key(|(_, (order_idx, entry))| {
                        let stats = state.outcomes.get(&entry.identity);
                        let last_search = stats.map(|s| s.last_search).unwrap_or(0);
                        let last_attempt = stats.and_then(|s| s.last_attempt);
                        (last_search, last_attempt, *order_idx)
                    })
                {
                    candidates[..=probe].rotate_right(1);
                }
            }
        }
        ordered.into_iter().map(|(_, entry)| entry).collect()
    }

    async fn record_attempt(&self, entry: &BlobRouteEntry) {
        let routes = self.routes.read().await;
        if !routes.iter().any(|current| {
            current.identity == entry.identity && Arc::ptr_eq(&current.route, &entry.route)
        }) {
            return;
        }
        let mut state = self.state.lock().await;
        let searches = state.searches;
        if let Some(outcome) = state.outcomes.get_mut(&entry.identity) {
            outcome.last_attempt = Some(Instant::now());
            outcome.last_search = searches;
        }
    }

    async fn record_success(
        &self,
        identity: &BlobRouteIdentity,
        elapsed: Duration,
        byte_len: usize,
    ) {
        let mut state = self.state.lock().await;
        let searches = state.searches;
        let outcome = state.outcomes.entry(identity.clone()).or_default();
        outcome.decay();
        outcome.successes += 1.0;
        outcome.observations = outcome.observations.saturating_add(1);
        let elapsed_ms = (elapsed.as_secs_f64() * 1_000.0).max(0.1);
        let mb = byte_len as f64 / BYTES_PER_MIB;
        if mb > SIZE_LINEAR_THRESHOLD_MIB {
            let base_rtt = outcome
                .successful_latency_ms
                .unwrap_or_else(|| (elapsed_ms * 0.3).min(60.0));
            let obs_slope = ((elapsed_ms - base_rtt) / mb).max(0.0);
            outcome.ms_per_mib = Some(
                outcome
                    .ms_per_mib
                    .map(|old| 0.75 * old + 0.25 * obs_slope)
                    .unwrap_or(obs_slope),
            );
            if outcome.successful_latency_ms.is_none() {
                outcome.successful_latency_ms = Some(base_rtt);
                outcome.rtt_var_ms = base_rtt * 0.3;
            }
        } else if let Some(old_rtt) = outcome.successful_latency_ms {
            let diff = (elapsed_ms - old_rtt).abs();
            let clamped_diff = diff.min((old_rtt * 1.2).max(25.0));
            outcome.rtt_var_ms = 0.75 * outcome.rtt_var_ms + 0.25 * clamped_diff;
            outcome.successful_latency_ms =
                Some(0.85 * old_rtt + 0.15 * elapsed_ms.min(old_rtt * 3.0 + 50.0));
        } else {
            outcome.successful_latency_ms = Some(elapsed_ms);
            outcome.rtt_var_ms = elapsed_ms * 0.3;
        }
        outcome.consecutive_failures = 0;
        outcome.consecutive_hedge_losses = 0;
        outcome.cooldown_until = None;
        outcome.last_attempt = Some(Instant::now());
        outcome.last_search = searches;
    }

    async fn record_no_result(&self, identity: &BlobRouteIdentity, elapsed: Duration) {
        let mut state = self.state.lock().await;
        let searches = state.searches;
        let outcome = state.outcomes.entry(identity.clone()).or_default();
        outcome.decay();
        outcome.misses += 1.0;
        outcome.observations = outcome.observations.saturating_add(1);
        let elapsed_ms = (elapsed.as_secs_f64() * 1_000.0).max(0.1);
        outcome.miss_latency_ms = Some(
            outcome
                .miss_latency_ms
                .map(|old| 0.8 * old + 0.2 * elapsed_ms)
                .unwrap_or(elapsed_ms),
        );
        outcome.consecutive_failures = 0;
        outcome.consecutive_hedge_losses = 0;
        outcome.cooldown_until = None;
        outcome.last_attempt = Some(Instant::now());
        outcome.last_search = searches;
    }

    async fn record_failure(&self, identity: &BlobRouteIdentity, elapsed: Duration) {
        let mut state = self.state.lock().await;
        let searches = state.searches;
        let now = Instant::now();
        let outcome = state.outcomes.entry(identity.clone()).or_default();
        outcome.decay();
        outcome.failures += 1.0;
        outcome.observations = outcome.observations.saturating_add(1);
        let elapsed_ms = (elapsed.as_secs_f64() * 1_000.0).max(0.1);
        outcome.miss_latency_ms = Some(
            outcome
                .miss_latency_ms
                .map(|old| 0.8 * old + 0.2 * elapsed_ms)
                .unwrap_or(elapsed_ms),
        );
        self.apply_cooldown(outcome, now, searches);
    }

    async fn record_timeout(&self, identity: &BlobRouteIdentity, elapsed: Duration) {
        let mut state = self.state.lock().await;
        let searches = state.searches;
        let now = Instant::now();
        let outcome = state.outcomes.entry(identity.clone()).or_default();
        outcome.decay();
        outcome.timeouts += 1.0;
        outcome.observations = outcome.observations.saturating_add(1);
        let bounded_ms = (elapsed.as_secs_f64() * 1_000.0).max(250.0);
        outcome.miss_latency_ms = Some(
            outcome
                .miss_latency_ms
                .map(|old| 0.8 * old + 0.2 * bounded_ms)
                .unwrap_or(bounded_ms),
        );
        self.apply_cooldown(outcome, now, searches);
    }

    async fn record_hedge_beaten(
        &self,
        beaten: &[(BlobRouteIdentity, Duration)],
        observed_bytes: usize,
        now: Instant,
    ) {
        let mut state = self.state.lock().await;
        let searches = state.searches;
        let mb = observed_bytes as f64 / BYTES_PER_MIB;
        for (identity, elapsed) in beaten {
            let outcome = state.outcomes.entry(identity.clone()).or_default();
            outcome.observations = outcome.observations.saturating_add(1);
            let elapsed_ms = (elapsed.as_secs_f64() * 1_000.0).max(1.0);
            if mb > LARGE_HEDGE_BEATEN_THRESHOLD_MIB
                && outcome.successful_latency_ms.is_some()
                && outcome.successes > 0.5
            {
                let lower_slope = outcome
                    .ms_per_mib
                    .unwrap_or(0.0)
                    .max((elapsed_ms * 3.0) / mb);
                outcome.ms_per_mib = Some(
                    outcome
                        .ms_per_mib
                        .map(|old| 0.4 * old + 0.6 * lower_slope)
                        .unwrap_or(lower_slope),
                );
                outcome.last_attempt = Some(now);
                outcome.last_search = searches;
                continue;
            }
            outcome.decay();
            outcome.timeouts += 1.0;
            let miss_sample = if outcome.miss_latency_ms.is_some() {
                elapsed_ms.max(80.0)
            } else {
                (elapsed_ms * 2.0).max(150.0)
            };
            outcome.miss_latency_ms = Some(
                outcome
                    .miss_latency_ms
                    .map(|old| 0.8 * old + 0.2 * miss_sample)
                    .unwrap_or(miss_sample),
            );
            outcome.consecutive_hedge_losses = outcome.consecutive_hedge_losses.saturating_add(1);
            if outcome.successful_latency_ms.is_none() || outcome.consecutive_hedge_losses >= 2 {
                self.apply_cooldown(outcome, now, searches);
            } else {
                outcome.last_attempt = Some(now);
                outcome.last_search = searches;
            }
        }
    }

    fn apply_cooldown(&self, outcome: &mut RouteOutcomes, now: Instant, searches: u64) {
        outcome.consecutive_failures = outcome.consecutive_failures.saturating_add(1);
        let multiplier =
            2u32.saturating_pow(outcome.consecutive_failures.saturating_sub(1).min(16));
        let cooldown = self
            .config
            .initial_cooldown
            .saturating_mul(multiplier)
            .min(self.config.max_cooldown);
        outcome.last_attempt = Some(now);
        outcome.last_search = searches;
        outcome.cooldown_until = Some(now + cooldown);
    }
}

#[async_trait]
impl BlobRoute for BlobRouter {
    async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        Ok(match self.get_request(request, None, None).await? {
            Some(data) => BlobReply::Data(data),
            None => BlobReply::NoResult,
        })
    }

    async fn route_with_context(
        &self,
        request: BlobRequest,
        context: BlobRouteContext,
    ) -> Result<BlobReply, StoreError> {
        Ok(
            match self.get_request(request, None, Some(context)).await? {
                Some(data) => BlobReply::Data(data),
                None => BlobReply::NoResult,
            },
        )
    }
}

fn validate_routes(routes: &[BlobRouteEntry], max_routes: usize) -> Result<(), StoreError> {
    if routes.len() > max_routes {
        return Err(StoreError::Other(format!(
            "blob router has {} routes, exceeding its bound of {max_routes}",
            routes.len()
        )));
    }
    let mut identities = HashSet::with_capacity(routes.len());
    for entry in routes {
        if entry.identity.as_str().is_empty() {
            return Err(StoreError::Other(
                "blob route identity must not be empty".to_string(),
            ));
        }
        if !identities.insert(entry.identity.clone()) {
            return Err(StoreError::Other(format!(
                "duplicate blob route identity {}",
                entry.identity.as_str()
            )));
        }
    }
    Ok(())
}
