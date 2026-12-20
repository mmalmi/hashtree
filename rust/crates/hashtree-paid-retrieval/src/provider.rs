//! Hashtree glue for the selling side: blobs from a source `BlobRoute`, with
//! optional budget-gated multihop HTL forwarding and local caching.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hashtree_core::{
    sha256, BlobReply, BlobRequest, BlobRoute, Hash, Store, BLOB_MAX_BYTES, BLOB_MAX_HTL,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::ledger::AccountBalance;
use crate::message::{AccountId, ContentHash, Credit, ErrorCode, Payment, Quote, Reply, Request};
use crate::seller::{account_for_peer, PaidSeller, PaymentReceiver, ProviderConfig, Sale};
use crate::store::LedgerStore;

/// Optional metadata probe returning the authorized byte size of a blob before
/// loading its body bytes (so unfunded probes quote without reading 16 MiB and
/// private blobs return `NoResult` without touching the backing store).
pub type BlobSizeProbe = Arc<dyn Fn(&Hash) -> Option<u64> + Send + Sync>;

/// Optional steering hint saying whether an upstream peer likely holds `hash`
/// (e.g. via a merged neighbor root Bloom filter).
pub type ForwardHintProbe = Arc<dyn Fn(&Hash) -> bool + Send + Sync>;

/// Optional callback fired whenever a non-duplicate paid blob sale charges `msat > 0`:
/// `(hash, blob_bytes, charged_msat)`.
pub type PaidSaleHook = Arc<dyn Fn(&Hash, u64, u64) + Send + Sync>;

/// Optional callback fired whenever a verified forwarded blob is written to the
/// local cache so relays can advertise newly cached content in their Bloom table.
pub type CachedForwardHook = Arc<dyn Fn(&Hash) + Send + Sync>;

/// Lock-free provider counters for telemetry, Node API, and network simulations.
#[derive(Debug, Default)]
pub struct PaidProviderMetrics {
    pub served_blobs: AtomicU64,
    pub served_bytes: AtomicU64,
    pub charged_msat_total: AtomicU64,
    pub forwarded_hits: AtomicU64,
    pub forwarded_misses: AtomicU64,
    pub forwarded_rejected_unfunded: AtomicU64,
    pub forwarded_cycles_suppressed: AtomicU64,
}

/// Snapshot of [`PaidProviderMetrics`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaidProviderMetricsSnapshot {
    pub served_blobs: u64,
    pub served_bytes: u64,
    pub charged_msat_total: u64,
    pub forwarded_hits: u64,
    pub forwarded_misses: u64,
    pub forwarded_rejected_unfunded: u64,
    pub forwarded_cycles_suppressed: u64,
}

impl PaidProviderMetrics {
    pub fn snapshot(&self) -> PaidProviderMetricsSnapshot {
        PaidProviderMetricsSnapshot {
            served_blobs: self.served_blobs.load(Ordering::Relaxed),
            served_bytes: self.served_bytes.load(Ordering::Relaxed),
            charged_msat_total: self.charged_msat_total.load(Ordering::Relaxed),
            forwarded_hits: self.forwarded_hits.load(Ordering::Relaxed),
            forwarded_misses: self.forwarded_misses.load(Ordering::Relaxed),
            forwarded_rejected_unfunded: self.forwarded_rejected_unfunded.load(Ordering::Relaxed),
            forwarded_cycles_suppressed: self.forwarded_cycles_suppressed.load(Ordering::Relaxed),
        }
    }
}

/// Policy bounds for multihop HTL paid forwarding on a [`PaidBlobProvider`].
#[derive(Clone, Debug)]
pub struct PaidForwardingPolicy {
    /// Minimum buyer funds (`balance + grace - in_flight_reserved`) required
    /// before spending upstream. Defaults to `max(tariff.min_msat, 1)`.
    pub min_buyer_budget_msat: u64,
    /// Optional markup added on top of this provider's normal tariff for
    /// upstream-forwarded blobs (still strictly capped by the buyer's `max_msat`).
    pub relay_markup_msat: u64,
    /// Upper bound on incoming HTL accepted for forwarding (`1..=BLOB_MAX_HTL`).
    pub max_htl: u8,
    /// Global cap on concurrent upstream forwarding requests.
    pub max_concurrent_forwards: usize,
    /// Per-account cap on concurrent upstream forwarding requests.
    pub max_per_peer_forwards: usize,
    /// When `true`, an unfunded buyer asking with `htl > 0` receives a minimum
    /// deposit `Quote` (`size = 0`) when either no `hint_probe` is configured or
    /// the hint probe indicates an upstream path exists.
    pub quote_unfunded_on_hint: bool,
}

impl Default for PaidForwardingPolicy {
    fn default() -> Self {
        Self {
            min_buyer_budget_msat: 1,
            relay_markup_msat: 0,
            max_htl: 6,
            max_concurrent_forwards: 32,
            max_per_peer_forwards: 4,
            quote_unfunded_on_hint: true,
        }
    }
}

/// Configuration for forwarding local misses (`htl > 0`) upstream on behalf of
/// funded buyers, caching verified hits locally.
#[derive(Clone)]
pub struct PaidForwarding {
    /// Optional free upstream route tried before spending money upstream.
    pub free_upstream: Option<Arc<dyn BlobRoute>>,
    /// Paid upstream route (neighbor paid/credit routes). `PaidBlobProvider`
    /// decrements `htl` by 1 and tracks cycles before calling this route.
    pub paid_upstream: Arc<dyn BlobRoute>,
    /// Optional local cache to store hash-verified blobs retrieved upstream so
    /// subsequent requests are served locally at zero upstream cost.
    pub cache: Option<Arc<dyn Store>>,
    /// Optional steering hint saying whether an upstream peer likely holds `hash`.
    pub hint_probe: Option<ForwardHintProbe>,
    pub policy: PaidForwardingPolicy,
}

struct ForwardingState {
    global_slots: Arc<Semaphore>,
    inner: Mutex<ForwardingInner>,
}

#[derive(Default)]
struct ForwardingInner {
    active_hashes: HashMap<Hash, u8>,
    per_account_inflight: HashMap<AccountId, usize>,
    reserved_msat: HashMap<AccountId, u64>,
}

impl ForwardingState {
    fn new(max_concurrent: usize) -> Self {
        Self {
            global_slots: Arc::new(Semaphore::new(max_concurrent.max(1))),
            inner: Mutex::new(ForwardingInner::default()),
        }
    }

    fn reserved_for(&self, account: &AccountId) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reserved_msat
            .get(account)
            .copied()
            .unwrap_or(0)
    }

    fn try_acquire(
        self: &Arc<Self>,
        hash: Hash,
        htl: u8,
        account: AccountId,
        reserve_msat: u64,
        max_per_peer: usize,
    ) -> Result<ForwardGuard, ForwardAcquireError> {
        let Ok(permit) = Arc::clone(&self.global_slots).try_acquire_owned() else {
            return Err(ForwardAcquireError::Busy);
        };
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(&active_htl) = inner.active_hashes.get(&hash) {
            if htl <= active_htl {
                return Err(ForwardAcquireError::Cycle);
            }
        }
        let inflight = inner
            .per_account_inflight
            .get(&account)
            .copied()
            .unwrap_or(0);
        if inflight >= max_per_peer.max(1) {
            return Err(ForwardAcquireError::Busy);
        }
        let prev_htl = inner.active_hashes.insert(hash, htl);
        *inner.per_account_inflight.entry(account).or_insert(0) += 1;
        if reserve_msat > 0 {
            let entry = inner.reserved_msat.entry(account).or_insert(0);
            *entry = entry.saturating_add(reserve_msat);
        }
        Ok(ForwardGuard {
            state: Arc::clone(self),
            _permit: permit,
            hash,
            prev_htl,
            account,
            reserve_msat,
        })
    }
}

enum ForwardAcquireError {
    Cycle,
    Busy,
}

struct ForwardGuard {
    state: Arc<ForwardingState>,
    _permit: OwnedSemaphorePermit,
    hash: Hash,
    prev_htl: Option<u8>,
    account: AccountId,
    reserve_msat: u64,
}

impl Drop for ForwardGuard {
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
        if let Some(count) = inner.per_account_inflight.get_mut(&self.account) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                inner.per_account_inflight.remove(&self.account);
            }
        }
        if self.reserve_msat > 0 {
            if let Some(res) = inner.reserved_msat.get_mut(&self.account) {
                *res = res.saturating_sub(self.reserve_msat);
                if *res == 0 {
                    inner.reserved_msat.remove(&self.account);
                }
            }
        }
    }
}

#[derive(Clone)]
struct ForwardingRuntime {
    config: PaidForwarding,
    state: Arc<ForwardingState>,
}

/// Answers paid-retrieval requests for Hashtree blobs. Cheap to clone.
///
/// `source` must return hash-verified data, as `StoreBlobRoute` does.
#[derive(Clone)]
pub struct PaidBlobProvider {
    source: Arc<dyn BlobRoute>,
    seller: PaidSeller,
    /// Accounts bound to transport-authenticated peers; unauthenticated
    /// requests may never reference them by explicit bearer id.
    peer_accounts: Arc<Mutex<HashSet<AccountId>>>,
    size_probe: Option<BlobSizeProbe>,
    forwarding: Option<ForwardingRuntime>,
    on_sale: Option<PaidSaleHook>,
    on_cached_forward: Option<CachedForwardHook>,
    metrics: Arc<PaidProviderMetrics>,
}

impl PaidBlobProvider {
    /// A provider whose accounts live in memory only.
    pub fn new(
        source: Arc<dyn BlobRoute>,
        receiver: Arc<dyn PaymentReceiver>,
        config: ProviderConfig,
    ) -> Self {
        Self {
            source,
            seller: PaidSeller::new(receiver, config),
            peer_accounts: Arc::new(Mutex::new(HashSet::new())),
            size_probe: None,
            forwarding: None,
            on_sale: None,
            on_cached_forward: None,
            metrics: Arc::new(PaidProviderMetrics::default()),
        }
    }

    /// A provider whose accounts, credited payments and tokens are kept in
    /// `store` and restored from it.
    pub fn open(
        source: Arc<dyn BlobRoute>,
        receiver: Arc<dyn PaymentReceiver>,
        config: ProviderConfig,
        store: Arc<dyn LedgerStore>,
    ) -> io::Result<Self> {
        Ok(Self {
            source,
            seller: PaidSeller::open(receiver, config, store)?,
            peer_accounts: Arc::new(Mutex::new(HashSet::new())),
            size_probe: None,
            forwarding: None,
            on_sale: None,
            on_cached_forward: None,
            metrics: Arc::new(PaidProviderMetrics::default()),
        })
    }

    /// Attach a metadata size probe so missing/unauthorized hashes return
    /// `NoResult` and unfunded probes return `Quote` without reading the blob body.
    pub fn with_size_probe(mut self, probe: BlobSizeProbe) -> Self {
        self.size_probe = Some(probe);
        self
    }

    /// Enable budget-gated multihop HTL forwarding for local misses (`htl > 0`).
    pub fn with_forwarding(mut self, forwarding: PaidForwarding) -> Self {
        let state = Arc::new(ForwardingState::new(
            forwarding.policy.max_concurrent_forwards,
        ));
        self.forwarding = Some(ForwardingRuntime {
            config: forwarding,
            state,
        });
        self
    }

    /// Attach a callback invoked after every non-duplicate charged sale (`msat > 0`).
    pub fn with_on_sale(mut self, hook: PaidSaleHook) -> Self {
        self.on_sale = Some(hook);
        self
    }

    /// Attach a callback invoked whenever a verified forwarded hit is cached locally.
    pub fn with_on_cached_forward(mut self, hook: CachedForwardHook) -> Self {
        self.on_cached_forward = Some(hook);
        self
    }

    /// Snapshot lock-free delivery and forwarding metrics for this provider.
    pub fn metrics(&self) -> PaidProviderMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// The accounts and payment handling behind this provider.
    pub fn seller(&self) -> &PaidSeller {
        &self.seller
    }

    /// Every account as it stands now.
    pub fn accounts(&self) -> Vec<AccountBalance> {
        self.seller.accounts()
    }

    /// Load accounts into a provider that has no store.
    pub fn restore_accounts(&self, accounts: &[AccountBalance]) {
        self.seller.restore_accounts(accounts);
    }

    /// Write charges that are not in the store yet; see [`PaidSeller::flush`].
    pub fn flush(&self) -> io::Result<()> {
        self.seller.flush()
    }

    /// Answer one encoded request with one encoded reply. `peer` is the
    /// transport-authenticated identity of the sender, if there is one; a
    /// request that names no account is charged to that identity.
    pub async fn handle(&self, peer: Option<&str>, request: &[u8]) -> Vec<u8> {
        let reply = match Request::decode(request) {
            Err(error) => Reply::error(ErrorCode::Bad, error.0),
            Ok(Request::Get {
                hash,
                account,
                max_msat,
                htl,
                payment,
            }) => match self.resolve_account(account, peer) {
                Ok(account) => self.get(peer, hash, account, max_msat, htl, payment).await,
                Err(reply) => reply,
            },
            Ok(Request::Pay { account, payment }) => match self.resolve_account(account, peer) {
                Ok(account) => self.seller.pay(account, payment).await,
                Err(reply) => reply,
            },
        };
        reply.encode()
    }

    fn resolve_account(
        &self,
        account: Option<AccountId>,
        peer: Option<&str>,
    ) -> Result<AccountId, Reply> {
        if let Some(peer) = peer {
            let derived = match account {
                None => account_for_peer(peer),
                Some(explicit) => {
                    let default_id = account_for_peer(peer);
                    if explicit == default_id {
                        default_id
                    } else {
                        account_for_peer_subaccount(peer, explicit)
                    }
                }
            };
            self.peer_accounts
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(derived);
            return Ok(derived);
        }
        let Some(explicit) = account else {
            return Err(no_account());
        };
        if self
            .peer_accounts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains(&explicit)
        {
            return Err(Reply::error(
                ErrorCode::Bad,
                "account belongs to an authenticated peer",
            ));
        }
        Ok(explicit)
    }

    async fn deliver_blob(
        &self,
        peer: Option<&str>,
        content: ContentHash,
        account: AccountId,
        max_msat: u64,
        price_msat: u64,
        payment: Option<Payment>,
        existing_credit: Option<Credit>,
        data: Vec<u8>,
    ) -> Reply {
        let credit = match (existing_credit, payment) {
            (Some(c), _) => Some(c),
            (None, None) => None,
            (None, Some(payment)) => match self.seller.pay(account, payment).await {
                Reply::Paid {
                    payment,
                    credited_msat,
                    ..
                } => Some(Credit {
                    payment,
                    credited_msat,
                }),
                refused => return refused,
            },
        };
        match self.seller.charge_price(
            &account,
            peer,
            content,
            data.len() as u64,
            price_msat,
            max_msat,
        ) {
            Sale::Charged {
                charged_msat,
                balance_msat,
                duplicate,
            } => {
                self.metrics.served_blobs.fetch_add(1, Ordering::Relaxed);
                self.metrics
                    .served_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                if !duplicate {
                    self.metrics
                        .charged_msat_total
                        .fetch_add(charged_msat, Ordering::Relaxed);
                    if charged_msat > 0 {
                        if let (Some(hook), Some(hash)) = (&self.on_sale, content.sha256()) {
                            hook(&hash, data.len() as u64, charged_msat);
                        }
                    }
                }
                Reply::Data {
                    hash: content,
                    charged_msat,
                    balance_msat,
                    duplicate,
                    credit,
                    data,
                }
            }
            Sale::Quote(quote) => Reply::Quote(Quote { credit, ..quote }),
            Sale::Full => Reply::error(ErrorCode::Full, "no room for another account"),
        }
    }

    async fn forward_get(
        &self,
        fwd: &ForwardingRuntime,
        peer: Option<&str>,
        content: ContentHash,
        hash: Hash,
        account: AccountId,
        max_msat: u64,
        htl: u8,
        mut payment: Option<Payment>,
    ) -> Reply {
        let effective_htl = htl.min(fwd.config.policy.max_htl).min(BLOB_MAX_HTL);
        if effective_htl == 0 {
            return Reply::NoResult { hash: content };
        }
        let next_htl = effective_htl.saturating_sub(1);

        // 1. Try free upstream routes first (zero financial risk to this relay).
        if let Some(free_upstream) = &fwd.config.free_upstream {
            let guard = match fwd.state.try_acquire(
                hash,
                effective_htl,
                account,
                0,
                fwd.config.policy.max_per_peer_forwards,
            ) {
                Ok(g) => g,
                Err(ForwardAcquireError::Cycle) => {
                    self.metrics
                        .forwarded_cycles_suppressed
                        .fetch_add(1, Ordering::Relaxed);
                    return Reply::NoResult { hash: content };
                }
                Err(ForwardAcquireError::Busy) => {
                    return Reply::error(ErrorCode::Retry, "forwarding queue is busy");
                }
            };
            let free_res = free_upstream
                .route(BlobRequest {
                    hash,
                    htl: next_htl,
                })
                .await;
            drop(guard);
            if let Ok(BlobReply::Data(data)) = free_res {
                if data.len() <= BLOB_MAX_BYTES && sha256(&data) == hash {
                    if let Some(cache) = &fwd.config.cache {
                        if cache.put(hash, data.clone()).await.is_ok() {
                            if let Some(hook) = &self.on_cached_forward {
                                hook(&hash);
                            }
                        }
                    }
                    self.metrics.forwarded_hits.fetch_add(1, Ordering::Relaxed);
                    let price_msat = self
                        .seller
                        .config()
                        .tariff
                        .price_msat(data.len() as u64)
                        .saturating_add(fwd.config.policy.relay_markup_msat);
                    return self
                        .deliver_blob(
                            peer, content, account, max_msat, price_msat, payment, None, data,
                        )
                        .await;
                }
            }
        }

        // 2. Paid upstream forwarding: NEVER spend money upstream on behalf of
        //    an unfunded stranger. Require buyer funds (balance + grace - reserved)
        //    and authorization >= min_needed first.
        let min_needed = fwd
            .config
            .policy
            .min_buyer_budget_msat
            .max(self.seller.config().tariff.min_msat)
            .max(1);
        if max_msat < min_needed {
            self.metrics
                .forwarded_rejected_unfunded
                .fetch_add(1, Ordering::Relaxed);
            return Reply::NoResult { hash: content };
        }

        let mut existing_credit: Option<Credit> = None;
        let mut avail = self
            .seller
            .available_msat(&account, peer)
            .saturating_sub(fwd.state.reserved_for(&account));

        if avail < min_needed {
            if let Some(p) = payment.take() {
                match self.seller.pay(account, p).await {
                    Reply::Paid {
                        payment: payment_id,
                        credited_msat,
                        ..
                    } => {
                        existing_credit = Some(Credit {
                            payment: payment_id,
                            credited_msat,
                        });
                        avail = self
                            .seller
                            .available_msat(&account, peer)
                            .saturating_sub(fwd.state.reserved_for(&account));
                    }
                    refused => return refused,
                }
            }
        }

        if avail < min_needed {
            let hinted = fwd
                .config
                .hint_probe
                .as_ref()
                .map_or(true, |probe| probe(&hash));
            if fwd.config.policy.quote_unfunded_on_hint && hinted {
                let mut quote = self
                    .seller
                    .quote_for(&account, peer, content, 0, min_needed);
                quote.credit = existing_credit;
                return Reply::Quote(quote);
            }
            self.metrics
                .forwarded_rejected_unfunded
                .fetch_add(1, Ordering::Relaxed);
            return Reply::NoResult { hash: content };
        }

        let reserve_msat = max_msat.min(avail);
        let guard = match fwd.state.try_acquire(
            hash,
            effective_htl,
            account,
            reserve_msat,
            fwd.config.policy.max_per_peer_forwards,
        ) {
            Ok(g) => g,
            Err(ForwardAcquireError::Cycle) => {
                self.metrics
                    .forwarded_cycles_suppressed
                    .fetch_add(1, Ordering::Relaxed);
                return Reply::NoResult { hash: content };
            }
            Err(ForwardAcquireError::Busy) => {
                return Reply::error(ErrorCode::Retry, "forwarding queue is busy");
            }
        };

        let upstream_res = fwd
            .config
            .paid_upstream
            .route(BlobRequest {
                hash,
                htl: next_htl,
            })
            .await;
        drop(guard);

        match upstream_res {
            Ok(BlobReply::Data(data)) => {
                if data.len() > BLOB_MAX_BYTES || sha256(&data) != hash {
                    return Reply::error(ErrorCode::Retry, "upstream blob failed verification");
                }
                if let Some(cache) = &fwd.config.cache {
                    if cache.put(hash, data.clone()).await.is_ok() {
                        if let Some(hook) = &self.on_cached_forward {
                            hook(&hash);
                        }
                    }
                }
                self.metrics.forwarded_hits.fetch_add(1, Ordering::Relaxed);
                let price_msat = self
                    .seller
                    .config()
                    .tariff
                    .price_msat(data.len() as u64)
                    .saturating_add(fwd.config.policy.relay_markup_msat);
                self.deliver_blob(
                    peer,
                    content,
                    account,
                    max_msat,
                    price_msat,
                    payment,
                    existing_credit,
                    data,
                )
                .await
            }
            Ok(BlobReply::NoResult) => {
                self.metrics
                    .forwarded_misses
                    .fetch_add(1, Ordering::Relaxed);
                Reply::NoResult { hash: content }
            }
            Err(_) => Reply::error(ErrorCode::Retry, "upstream paid route failed"),
        }
    }

    async fn get(
        &self,
        peer: Option<&str>,
        content: ContentHash,
        account: AccountId,
        max_msat: u64,
        htl: u8,
        payment: Option<Payment>,
    ) -> Reply {
        // Hashtree blobs are addressed by SHA-256 only.
        let Some(hash) = content.sha256() else {
            return Reply::NoResult { hash: content };
        };
        let mut local_miss = false;
        if let Some(probe) = &self.size_probe {
            match probe(&hash) {
                Some(size) => {
                    if size as usize > BLOB_MAX_BYTES {
                        return Reply::NoResult { hash: content };
                    }
                    if payment.is_none()
                        && !self
                            .seller
                            .can_cover(&account, peer, &content, size, max_msat)
                    {
                        return match self.seller.charge(&account, peer, content, size, max_msat) {
                            Sale::Quote(quote) => Reply::Quote(quote),
                            Sale::Full => {
                                Reply::error(ErrorCode::Full, "no room for another account")
                            }
                            Sale::Charged { .. } => {
                                unreachable!("can_cover was false")
                            }
                        };
                    }
                }
                None => {
                    local_miss = true;
                }
            }
        }

        if !local_miss {
            let source_htl = if self.forwarding.is_some() { 0 } else { htl };
            match self
                .source
                .route(BlobRequest {
                    hash,
                    htl: source_htl,
                })
                .await
            {
                Ok(BlobReply::Data(data)) if data.len() <= BLOB_MAX_BYTES => {
                    let price_msat = self.seller.config().tariff.price_msat(data.len() as u64);
                    return self
                        .deliver_blob(
                            peer, content, account, max_msat, price_msat, payment, None, data,
                        )
                        .await;
                }
                Ok(_) => {
                    local_miss = true;
                }
                Err(_) => return Reply::error(ErrorCode::Retry, "the blob source failed"),
            }
        }

        if local_miss {
            if let Some(fwd) = &self.forwarding {
                if htl > 0 {
                    return self
                        .forward_get(fwd, peer, content, hash, account, max_msat, htl, payment)
                        .await;
                }
            }
        }

        Reply::NoResult { hash: content }
    }
}

fn account_for_peer_subaccount(peer: &str, explicit: AccountId) -> AccountId {
    const DOMAIN: &[u8] = b"hashtree-paid-retrieval-peer-subaccount-v1\0";
    let mut input = Vec::with_capacity(DOMAIN.len() + peer.len() + 1 + explicit.len());
    input.extend_from_slice(DOMAIN);
    input.extend_from_slice(peer.as_bytes());
    input.push(0);
    input.extend_from_slice(&explicit);
    sha256(&input)
}

fn no_account() -> Reply {
    Reply::error(ErrorCode::Bad, "an account is needed on this carrier")
}
