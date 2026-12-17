use super::*;
use async_trait::async_trait;
use hashtree_core::{sha256, BlobReply, Store, BLOB_MAX_BYTES, BLOB_MAX_HTL};
use peer_payments::Controller;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MAX_PENDING_FORWARD_QUOTES: usize = 1_024;
const PENDING_FORWARD_QUOTE_TTL: Duration = Duration::from_secs(TTL);

/// Upstream route usable by [`CreditBlobProvider`] for two-phase multihop
/// `Quote -> Fetch` forwarding.
#[async_trait]
pub trait CreditForwardRoute: Send + Sync {
    /// Probe whether this upstream route can supply `hash` within `max_sat` and
    /// `htl` without moving bytes or charging yet. Returns `Ok(Some(cost_sat))`
    /// when available, `Ok(None)` on miss.
    async fn quote_upstream(
        &self,
        hash: Hash,
        htl: u8,
        max_sat: u64,
    ) -> Result<Option<u64>, StoreError>;

    /// Fetch and SHA-256-verify `hash` within `max_sat` and `htl`.
    async fn fetch_upstream(
        &self,
        hash: Hash,
        htl: u8,
        max_sat: u64,
    ) -> Result<BlobReply, StoreError>;
}

/// Optional per-hash route ordering selector (e.g. from a neighbor root Bloom
/// filter table). Returns candidate indices into `CreditForwarding::routes`.
pub type CreditRouteOrderer = Arc<dyn Fn(&Hash, usize) -> Vec<usize> + Send + Sync>;

/// Lock-free metrics for [`CreditBlobProvider`].
#[derive(Debug, Default)]
pub struct CreditProviderMetrics {
    pub served_blobs: AtomicU64,
    pub served_bytes: AtomicU64,
    pub earned_sat_total: AtomicU64,
    pub forwarded_quotes: AtomicU64,
    pub forwarded_hits: AtomicU64,
    pub forwarded_misses: AtomicU64,
    pub forwarded_cycles_suppressed: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CreditProviderMetricsSnapshot {
    pub served_blobs: u64,
    pub served_bytes: u64,
    pub earned_sat_total: u64,
    pub forwarded_quotes: u64,
    pub forwarded_hits: u64,
    pub forwarded_misses: u64,
    pub forwarded_cycles_suppressed: u64,
}

impl CreditProviderMetrics {
    pub fn snapshot(&self) -> CreditProviderMetricsSnapshot {
        CreditProviderMetricsSnapshot {
            served_blobs: self.served_blobs.load(Ordering::Relaxed),
            served_bytes: self.served_bytes.load(Ordering::Relaxed),
            earned_sat_total: self.earned_sat_total.load(Ordering::Relaxed),
            forwarded_quotes: self.forwarded_quotes.load(Ordering::Relaxed),
            forwarded_hits: self.forwarded_hits.load(Ordering::Relaxed),
            forwarded_misses: self.forwarded_misses.load(Ordering::Relaxed),
            forwarded_cycles_suppressed: self.forwarded_cycles_suppressed.load(Ordering::Relaxed),
        }
    }
}

/// Multihop peer-credit forwarding configuration ("asking for a friend").
#[derive(Clone)]
pub struct CreditForwarding {
    /// Upstream routes probed when a blob is missing locally and `htl > 0`.
    pub routes: Vec<Arc<dyn CreditForwardRoute>>,
    /// Optional per-hash ordering function (e.g. Bloom filter steering).
    pub order_routes: Option<CreditRouteOrderer>,
    /// Relay spread in sat added to upstream cost (`0` = pass-through caching,
    /// `>= 1` = earn spread on relayed hits).
    pub margin_sat: u64,
    /// Upper bound on incoming HTL accepted for forwarding (`1..=BLOB_MAX_HTL`).
    pub max_htl: u8,
    /// Maximum number of upstream neighbors probed on a cold `Quote`.
    pub max_fanout: usize,
    /// Default upstream ceiling when buyer omits `max_sat` in `Quote`.
    pub default_max_upstream_sat: u64,
    /// Global and per-peer concurrent forward caps.
    pub max_concurrent_forwards: usize,
    pub max_per_peer_forwards: usize,
}

impl CreditForwarding {
    pub fn new(routes: Vec<Arc<dyn CreditForwardRoute>>) -> Self {
        Self {
            routes,
            order_routes: None,
            margin_sat: 0,
            max_htl: 6,
            max_fanout: 3,
            default_max_upstream_sat: 4,
            max_concurrent_forwards: 32,
            max_per_peer_forwards: 4,
        }
    }
}

#[derive(Clone, Debug)]
struct PendingForwardQuote {
    route_index: usize,
    upstream_htl: u8,
    upstream_cost_sat: u64,
    quoted_price_sat: u64,
    expires_at: Instant,
}

type PendingQuoteKey = (String, Hash, u64);

struct CreditForwardState {
    global_slots: Arc<Semaphore>,
    inner: Mutex<CreditForwardInner>,
}

#[derive(Default)]
struct CreditForwardInner {
    active_hashes: HashMap<Hash, u8>,
    per_peer_inflight: HashMap<String, usize>,
    pending_quotes: HashMap<PendingQuoteKey, PendingForwardQuote>,
}

impl CreditForwardState {
    fn new(max_concurrent: usize) -> Self {
        Self {
            global_slots: Arc::new(Semaphore::new(max_concurrent.max(1))),
            inner: Mutex::new(CreditForwardInner::default()),
        }
    }

    fn try_acquire(
        self: &Arc<Self>,
        hash: Hash,
        htl: u8,
        peer: &str,
        max_per_peer: usize,
    ) -> Result<CreditForwardGuard, CreditForwardAcquireError> {
        let Ok(permit) = Arc::clone(&self.global_slots).try_acquire_owned() else {
            return Err(CreditForwardAcquireError::Busy);
        };
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(&active_htl) = inner.active_hashes.get(&hash) {
            if htl <= active_htl {
                return Err(CreditForwardAcquireError::Cycle);
            }
        }
        let inflight = inner.per_peer_inflight.get(peer).copied().unwrap_or(0);
        if inflight >= max_per_peer.max(1) {
            return Err(CreditForwardAcquireError::Busy);
        }
        let prev_htl = inner.active_hashes.insert(hash, htl);
        *inner
            .per_peer_inflight
            .entry(peer.to_owned())
            .or_insert(0) += 1;
        Ok(CreditForwardGuard {
            state: Arc::clone(self),
            _permit: permit,
            hash,
            prev_htl,
            peer: peer.to_owned(),
        })
    }

    fn record_quote(&self, key: PendingQuoteKey, quote: PendingForwardQuote) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        if inner.pending_quotes.len() >= MAX_PENDING_FORWARD_QUOTES {
            inner.pending_quotes.retain(|_, q| q.expires_at > now);
            if inner.pending_quotes.len() >= MAX_PENDING_FORWARD_QUOTES {
                if let Some(oldest) = inner
                    .pending_quotes
                    .iter()
                    .min_by_key(|(_, q)| q.expires_at)
                    .map(|(k, _)| k.clone())
                {
                    inner.pending_quotes.remove(&oldest);
                }
            }
        }
        inner.pending_quotes.insert(key, quote);
    }

    fn take_quote(&self, key: &PendingQuoteKey) -> Option<PendingForwardQuote> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let quote = inner.pending_quotes.remove(key)?;
        (quote.expires_at > Instant::now()).then_some(quote)
    }
}

enum CreditForwardAcquireError {
    Cycle,
    Busy,
}

struct CreditForwardGuard {
    state: Arc<CreditForwardState>,
    _permit: OwnedSemaphorePermit,
    hash: Hash,
    prev_htl: Option<u8>,
    peer: String,
}

impl Drop for CreditForwardGuard {
    fn drop(&mut self) {
        let mut inner = self.state.inner.lock().unwrap_or_else(|p| p.into_inner());
        match self.prev_htl {
            Some(prev) => {
                inner.active_hashes.insert(self.hash, prev);
            }
            None => {
                inner.active_hashes.remove(&self.hash);
            }
        }
        if let Some(count) = inner.per_peer_inflight.get_mut(&self.peer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                inner.per_peer_inflight.remove(&self.peer);
            }
        }
    }
}

#[derive(Clone)]
struct CreditForwardRuntime {
    config: CreditForwarding,
    state: Arc<CreditForwardState>,
}

/// Optional callback fired whenever a verified peer-credit receipt earns `msat > 0`:
/// `(hash, earned_msat)`.
pub type CreditSaleHook = Arc<dyn Fn(&Hash, u64) + Send + Sync>;

/// Optional callback fired whenever a verified forwarded hit is cached locally.
pub type CreditCachedForwardHook = Arc<dyn Fn(&Hash) + Send + Sync>;

#[derive(Clone)]
pub struct CreditBlobProvider {
    local: Arc<dyn Store>,
    account: CreditAccount,
    price_sat: u64,
    forwarding: Option<CreditForwardRuntime>,
    on_sale: Option<CreditSaleHook>,
    on_cached_forward: Option<CreditCachedForwardHook>,
    metrics: Arc<CreditProviderMetrics>,
}

impl CreditBlobProvider {
    pub fn new(
        local: Arc<dyn Store>,
        account: CreditAccount,
        price_sat: u64,
    ) -> Result<Self, StoreError> {
        if price_sat == 0 {
            return Err(failed("zero price"));
        }
        Ok(Self {
            local,
            account,
            price_sat,
            forwarding: None,
            on_sale: None,
            on_cached_forward: None,
            metrics: Arc::new(CreditProviderMetrics::default()),
        })
    }

    /// Enable credit-gated multihop HTL forwarding for local misses (`htl > 0`).
    pub fn with_forwarding(mut self, forwarding: CreditForwarding) -> Self {
        let state = Arc::new(CreditForwardState::new(
            forwarding.max_concurrent_forwards,
        ));
        self.forwarding = Some(CreditForwardRuntime {
            config: forwarding,
            state,
        });
        self
    }

    /// Attach a callback invoked after every verified peer-credit receipt (`msat > 0`).
    pub fn with_on_sale(mut self, hook: CreditSaleHook) -> Self {
        self.on_sale = Some(hook);
        self
    }

    /// Attach a callback invoked whenever a verified forwarded hit is cached locally.
    pub fn with_on_cached_forward(mut self, hook: CreditCachedForwardHook) -> Self {
        self.on_cached_forward = Some(hook);
        self
    }

    pub fn metrics(&self) -> CreditProviderMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// The transport supplies the authenticated x-only identity. Do not bind
    /// this entry point to a bearer-account or an unauthenticated transport.
    pub async fn handle(&self, peer: &str, request: &[u8]) -> Vec<u8> {
        match self.exchange(peer, request).await {
            Ok(reply) => reply,
            Err(_) => encode(CONTROL, &Reply::Refused).expect("fixed reply"),
        }
    }

    async fn forward_quote(
        &self,
        fwd: &CreditForwardRuntime,
        peer: &str,
        owner: &str,
        hash: Hash,
        created_at: u64,
        htl: u8,
        max_sat: Option<u64>,
        avail_credit_sat: u64,
    ) -> Result<Reply, StoreError> {
        let effective_htl = htl.min(fwd.config.max_htl).min(BLOB_MAX_HTL);
        if effective_htl == 0 || fwd.config.routes.is_empty() {
            return Ok(Reply::Miss);
        }
        let buyer_cap = max_sat
            .unwrap_or_else(|| {
                self.price_sat
                    .saturating_add(fwd.config.default_max_upstream_sat)
            })
            .min(avail_credit_sat);
        if buyer_cap < self.price_sat {
            return Ok(Reply::Miss);
        }
        let upstream_budget = buyer_cap.saturating_sub(fwd.config.margin_sat);
        if upstream_budget == 0 {
            return Ok(Reply::Miss);
        }
        let _guard = match fwd.state.try_acquire(
            hash,
            effective_htl,
            peer,
            fwd.config.max_per_peer_forwards,
        ) {
            Ok(g) => g,
            Err(CreditForwardAcquireError::Cycle) => {
                self.metrics
                    .forwarded_cycles_suppressed
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(Reply::Miss);
            }
            Err(CreditForwardAcquireError::Busy) => {
                return Ok(Reply::Refused);
            }
        };

        let next_htl = effective_htl.saturating_sub(1);
        let route_count = fwd.config.routes.len();
        let ordered: Vec<usize> = match &fwd.config.order_routes {
            Some(order) => order(&hash, route_count)
                .into_iter()
                .filter(|&i| i < route_count)
                .take(fwd.config.max_fanout.max(1))
                .collect(),
            None => (0..route_count)
                .take(fwd.config.max_fanout.max(1))
                .collect(),
        };

        for idx in ordered {
            match fwd.config.routes[idx]
                .quote_upstream(hash, next_htl, upstream_budget)
                .await
            {
                Ok(Some(upstream_cost)) => {
                    let total_price = upstream_cost
                        .saturating_add(fwd.config.margin_sat)
                        .max(self.price_sat);
                    if total_price > buyer_cap {
                        continue;
                    }
                    let agreement = terms(peer, owner, &hash, created_at, total_price)?;
                    let now_ts = now()?;
                    let quote = self
                        .account
                        .with(move |db, key| {
                            if db.book().seller().available_credit_sat(&agreement.payer)?
                                < agreement.price_sat
                            {
                                return Err(Error::Limit);
                            }
                            Controller::new(db, key)?.offer(agreement, now_ts)
                        })
                        .await?;
                    fwd.state.record_quote(
                        (peer.to_owned(), hash, created_at),
                        PendingForwardQuote {
                            route_index: idx,
                            upstream_htl: next_htl,
                            upstream_cost_sat: upstream_cost,
                            quoted_price_sat: total_price,
                            expires_at: Instant::now() + PENDING_FORWARD_QUOTE_TTL,
                        },
                    );
                    self.metrics
                        .forwarded_quotes
                        .fetch_add(1, Ordering::Relaxed);
                    return Ok(Reply::Offer(quote));
                }
                Ok(None) | Err(_) => continue,
            }
        }
        self.metrics
            .forwarded_misses
            .fetch_add(1, Ordering::Relaxed);
        Ok(Reply::Miss)
    }

    async fn exchange(&self, peer: &str, request: &[u8]) -> Result<Vec<u8>, StoreError> {
        let peer = peer.to_owned();
        let owner = &self.account.owner;
        let reply = match decode(REQUEST, request)? {
            Request::Quote {
                hash,
                created_at,
                htl,
                max_sat,
            } => {
                let agreement = terms(&peer, owner, &hash, created_at, self.price_sat)?;
                // Check credit policy BEFORE letting a peer query inventory or
                // trigger upstream forwarding probes.
                let now_ts = now()?;
                let peer_for_check = peer.clone();
                let min_price = self.price_sat;
                let (avail_credit, local_quote) = self
                    .account
                    .with(move |db, key| {
                        let avail = db.book().seller().available_credit_sat(&peer_for_check)?;
                        if avail < min_price {
                            return Err(Error::Limit);
                        }
                        let quote = Controller::new(db, key)?.offer(agreement, now_ts)?;
                        Ok((avail, quote))
                    })
                    .await?;
                if self.local.has(&hash).await? {
                    Reply::Offer(local_quote)
                } else if htl > 0 {
                    if let Some(fwd) = &self.forwarding {
                        self.forward_quote(
                            fwd,
                            &peer,
                            owner,
                            hash,
                            created_at,
                            htl,
                            max_sat,
                            avail_credit,
                        )
                        .await?
                    } else {
                        Reply::Miss
                    }
                } else {
                    Reply::Miss
                }
            }
            Request::Fetch {
                hash,
                offer,
                accepted,
            } => {
                let pending_fwd = self.forwarding.as_ref().and_then(|fwd| {
                    fwd.state
                        .take_quote(&(peer.clone(), hash, offer.payload.created_at))
                });
                let expected_price = pending_fwd
                    .as_ref()
                    .map_or(self.price_sat, |p| p.quoted_price_sat);
                if offer.payload
                    != terms(
                        &peer,
                        owner,
                        &hash,
                        offer.payload.created_at,
                        expected_price,
                    )?
                {
                    return Err(failed("mismatched service terms"));
                }
                let now_ts = now()?;
                let mut allowance = self
                    .account
                    .with(move |db, key| {
                        Controller::new(db, key)?
                            .open(&offer, &accepted, now_ts)?
                            .allowance
                            .ok_or(Error::Closed)
                    })
                    .await?;
                let mut blob = match self.local.get(&hash).await? {
                    Some(local_blob) => local_blob,
                    None => match (&self.forwarding, pending_fwd) {
                        (Some(fwd), Some(pending))
                            if pending.route_index < fwd.config.routes.len() =>
                        {
                            let fetched = fwd.config.routes[pending.route_index]
                                .fetch_upstream(
                                    hash,
                                    pending.upstream_htl,
                                    pending.upstream_cost_sat,
                                )
                                .await?;
                            match fetched {
                                BlobReply::Data(data)
                                    if data.len() <= BLOB_MAX_BYTES && sha256(&data) == hash =>
                                {
                                    if self.local.put(hash, data.clone()).await.is_ok() {
                                        if let Some(hook) = &self.on_cached_forward {
                                            hook(&hash);
                                        }
                                    }
                                    self.metrics.forwarded_hits.fetch_add(1, Ordering::Relaxed);
                                    data
                                }
                                _ => return Err(failed("unavailable upstream blob")),
                            }
                        }
                        _ => return Err(failed("unavailable blob")),
                    },
                };
                if blob.len() > BLOB_MAX_BYTES
                    || sha256(&blob) != hash
                    || !allowance.admit(1, super::now()?)
                {
                    return Err(failed("invalid blob or revoked credit"));
                }
                self.metrics.served_blobs.fetch_add(1, Ordering::Relaxed);
                self.metrics
                    .served_bytes
                    .fetch_add(blob.len() as u64, Ordering::Relaxed);
                blob.extend_from_slice(DATA);
                return Ok(blob);
            }
            Request::Receipt { hash, receipt } => {
                let expected_id = id(&peer, owner, &hash);
                let resource = hex::encode(hash);
                if receipt.payload.agreement_id != expected_id
                    || receipt.payload.payer != peer
                    || receipt.payload.provider != *owner
                    || receipt.payload.cumulative_units != 1
                    || !receipt.payload.final_receipt
                {
                    return Err(failed("wrong blob receipt"));
                }
                let (ack, earned_sat) = self
                    .account
                    .with(move |db, key| {
                        let a = db
                            .book()
                            .seller()
                            .agreement(&expected_id)
                            .ok_or(Error::Unknown)?;
                        if a.service != SERVICE
                            || a.resource != resource
                            || a.payer != peer
                            || a.max_units != 1
                            || a.commitment()? != receipt.payload.agreement_commitment
                        {
                            return Err(Error::Authentication);
                        }
                        let price_sat = a.price_sat;
                        let ack = Controller::new(db, key)?.receive_receipt(&receipt, 1)?;
                        Ok((ack, price_sat))
                    })
                    .await?;
                self.metrics
                    .earned_sat_total
                    .fetch_add(earned_sat, Ordering::Relaxed);
                if earned_sat > 0 {
                    if let Some(hook) = &self.on_sale {
                        hook(&hash, earned_sat.saturating_mul(1_000));
                    }
                }
                Reply::Ack(ack)
            }
        };
        encode(CONTROL, &reply)
    }
}
