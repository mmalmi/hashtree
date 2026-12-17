//! Paid retrieval in the daemon: sell blobs from the local store, and buy
//! blobs that no free route returned. Both are off unless `[paid_retrieval]`
//! is configured; see `docs/paid-retrieval.md`.
//!
//! Only this module is started with the daemon, and `htree paid` acts on the
//! same account files through it while the daemon is not running.

#[cfg(test)]
mod command_tests;
mod commands;
mod config;
pub mod credit;
#[cfg(all(test, feature = "cashu-simulation"))]
pub(crate) mod durable_tests;
mod dynamic_fips;
mod http;
mod spend_store;
mod status;
#[cfg(test)]
mod tests;

use std::fs::{self, File, TryLockError};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use tokio::sync::Semaphore;

use anyhow::{bail, Context, Result};
use hashtree_buckets::{BucketManager, ReadEndpoint};
use hashtree_core::{BlobReply, BlobRequest, BlobRoute, Store, StoreBlobRoute, StoreError};
use hashtree_network::{BlobRouteCost, BlobRouteEntry, BlobRouter, BlobRouterConfig};
use hashtree_paid_retrieval::{
    account_for_peer, DurableCashuReceiver, DurableCashuWallet, FileAccountStore, FileLedgerStore,
    FipsPaidBlobService, FipsPaidConfig, LimitedWallet, PaidBlobProvider, PaidBlobRoute,
    PaidBlobTransport, PaymentReceiver, RetrievalWallet, SpendingLimit,
};

pub use commands::{clear_block, ensure_accounts_free, offline_status, settle, ClearedBlock};
pub use config::{
    ClientSettings, PaidClientConfig, PaidProviderConfig, PaidProviderPeerConfig,
    PaidRetrievalConfig, PaidRetrievalSettings, PaidTariffConfig, ProviderPeer, ProviderPlace,
    ProviderSettings, DEFAULT_MAX_LOSS_MSAT, DEFAULT_MAX_PREPAID_MSAT, DEFAULT_MAX_REDEEM_FEE_MSAT,
    DEFAULT_MAX_TARIFF, DEFAULT_MAX_TOKEN_FEE_SAT, DEFAULT_SPENDING_LIMIT_SAT, DEFAULT_TARIFF,
    DEFAULT_TOPUP_SAT, PAID_RETRIEVAL_DIR,
};
pub use http::{paid_blob_endpoint, HttpPaidTransport, PAID_BLOB_HTTP_PATH};
pub use spend_store::FileSpendStore;
pub use status::format_paid_status;

use crate::cashu_helper::DurableCashuHelperClient;
use crate::config::Config;
use crate::fips_transport::{BlockingStoreRoute, DaemonFipsHandle};
use crate::storage::HashtreeStore;
use crate::storage_buckets::BucketScopedRoute;

/// Same-host priority of the paid capability, as for the free blob service.
const SAME_HOST_PROVIDER_PRIORITY: i16 = 100;

/// One provider the daemon buys from.
struct ClientRoute {
    name: String,
    place: ProviderPlace,
    route: PaidBlobRoute,
}

struct SellingSide {
    provider: PaidBlobProvider,
    /// Separate ledger/provider for unauthenticated HTTP `POST /paid-blob`
    /// requests so bearer accounts can never collide with FIPS peer accounts
    /// across restarts.
    http_provider: Option<PaidBlobProvider>,
    paying_only: bool,
    /// Also sold at `POST /paid-blob`, at most this many exchanges at once.
    http: Option<Arc<Semaphore>>,
}

/// Exchanges the HTTP endpoint runs at once, as many as the FIPS carrier
/// seats connections. A redemption holds one for a mint round trip.
const MAX_HTTP_EXCHANGES: usize = 16;

struct BuyingSide {
    limit: Arc<SpendingLimit>,
    routes: Vec<ClientRoute>,
    dynamic_fips: Option<Arc<dynamic_fips::DynamicFipsPaidRoute>>,
    /// The paid routes only. The daemon's FIPS resolver never sees them, so
    /// a peer's request cannot reach them.
    router: Arc<BlobRouter>,
    /// Whether a read through the HTTP listener may spend money.
    pays_for_http_reads: bool,
    /// Held while the accounts are in use; `htree paid` refuses meanwhile.
    _lock: File,
}

/// The daemon's running paid retrieval.
pub struct DaemonPaidRetrieval {
    /// The paid FIPS service, when FIPS is on and something needs it.
    service: tokio::sync::Mutex<Option<FipsPaidBlobService>>,
    selling: Option<SellingSide>,
    buying: Option<BuyingSide>,
    credit: Option<credit::RunningCredit>,
}

/// What `POST /paid-blob` answers.
pub enum HttpExchange {
    /// The daemon does not sell over HTTP.
    NotSold,
    /// Every exchange slot is taken; try again shortly.
    Busy,
    /// One encoded reply, whatever its protocol outcome.
    Reply(Vec<u8>),
}

impl DaemonPaidRetrieval {
    /// Answer one encoded request that arrived over HTTP. The buyer there is
    /// not authenticated, so it is nobody's peer and gets no grace.
    pub async fn exchange_over_http(&self, request: &[u8]) -> HttpExchange {
        let Some(selling) = &self.selling else {
            return HttpExchange::NotSold;
        };
        let Some(slots) = &selling.http else {
            return HttpExchange::NotSold;
        };
        let Some(http_provider) = &selling.http_provider else {
            return HttpExchange::NotSold;
        };
        let Ok(_slot) = slots.try_acquire() else {
            return HttpExchange::Busy;
        };
        HttpExchange::Reply(http_provider.handle(None, request).await)
    }

    /// Whether a read that arrives at the HTTP listener may spend money.
    pub fn pays_for_http_reads(&self) -> bool {
        let buying = self.buying.as_ref();
        buying.is_some_and(|buying| buying.pays_for_http_reads)
            || self
                .credit
                .as_ref()
                .is_some_and(|credit| credit.router.is_some())
    }

    /// The router of the paid providers, for reads through the HTTP
    /// listener where they may spend money.
    pub fn http_read_router(&self) -> Option<Arc<BlobRouter>> {
        if let Some(router) = self.credit.as_ref().and_then(|side| side.router.clone()) {
            return Some(router);
        }
        let buying = self.buying.as_ref()?;
        buying
            .pays_for_http_reads
            .then(|| Arc::clone(&buying.router))
    }

    /// Ask the paid providers for one blob, one after another. Call it only
    /// after every free source of the read has finished without data.
    pub async fn buy(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        let router = self
            .credit
            .as_ref()
            .and_then(|side| side.router.as_ref())
            .or_else(|| self.buying.as_ref().map(|side| &side.router));
        let Some(router) = router else {
            return Ok(BlobReply::NoResult);
        };
        let found = router.get_request_at_cost(request, None, None, BlobRouteCost::Paid);
        Ok(match found.await? {
            Some(data) => BlobReply::Data(data),
            None => BlobReply::NoResult,
        })
    }

    pub fn provider_metrics(&self) -> Option<hashtree_paid_retrieval::PaidProviderMetricsSnapshot> {
        self.selling.as_ref().map(|s| s.provider.metrics())
    }

    pub fn credit_balances_sat(&self) -> (u64, u64) {
        self.credit
            .as_ref()
            .map_or((0, 0), |c| c.balances_sat())
    }

    pub fn credit_metrics(
        &self,
    ) -> Option<hashtree_paid_retrieval::credit::CreditProviderMetricsSnapshot> {
        self.credit
            .as_ref()
            .and_then(|c| c.provider.as_ref().map(|p| p.metrics()))
    }

    /// Whether `peer` currently has an active paid Cashu account or trusted
    /// peer-credit relationship with this daemon.
    pub fn is_paying_or_credited_peer(&self, peer: &hashtree_fips_transport::PeerIdentity) -> bool {
        if let Some(selling) = &self.selling {
            let account = account_for_peer(&peer.pubkey().to_string());
            if selling.provider.accounts().into_iter().any(|entry| {
                entry.account == account && (entry.paid_msat > 0 || entry.balance_msat() > 0)
            }) {
                return true;
            }
        }
        if let Some(credit) = &self.credit {
            if credit.is_credited_peer(peer) {
                return true;
            }
        }
        false
    }

    /// Resend every unacknowledged payment and try unresolved tokens again,
    /// provider by provider.
    pub async fn settle(&self) -> Vec<(String, Result<(), StoreError>)> {
        let mut settled = Vec::new();
        for entry in self.buying.iter().flat_map(|buying| &buying.routes) {
            settled.push((entry.name.clone(), entry.route.settle().await));
        }
        if let Some(dyn_fips) = self
            .buying
            .as_ref()
            .and_then(|buying| buying.dynamic_fips.as_ref())
        {
            settled.extend(dyn_fips.settle_all().await);
        }
        settled
    }

    /// What `htree status` shows. It holds no token and no account id.
    pub fn status(&self) -> serde_json::Value {
        status::status(self)
    }

    /// Stop serving and write the charges that are not on disk yet. Call it
    /// before the FIPS endpoint is shut down.
    pub async fn shutdown(&self) {
        if let Some(credit) = &self.credit {
            credit.shutdown().await;
        }
        if let Some(service) = self.service.lock().await.take() {
            if let Err(error) = service.shutdown().await {
                tracing::warn!("failed to stop the paid blob service: {error}");
            }
        }
        if let Some(selling) = &self.selling {
            let provider = selling.provider.clone();
            match tokio::task::spawn_blocking(move || provider.flush()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!("failed to flush the paid ledger: {error}"),
                Err(error) => tracing::warn!("failed to flush the paid ledger: {error}"),
            }
            if let Some(http_provider) = selling.http_provider.clone() {
                match tokio::task::spawn_blocking(move || http_provider.flush()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!("failed to flush the HTTP paid ledger: {error}")
                    }
                    Err(error) => tracing::warn!("failed to flush the HTTP paid ledger: {error}"),
                }
            }
        }
    }
}

/// Start what `[paid_retrieval]` asks for, with the `htree-cashu` helper as
/// the wallet. `Ok(None)` when nothing is configured: then no service is
/// bound, no file is opened and no route is registered.
pub async fn start_daemon_paid_retrieval(
    config: &Config,
    data_dir: &Path,
    bind_address: &str,
    fips: Option<&DaemonFipsHandle>,
    store: &Arc<HashtreeStore>,
) -> Result<Option<Arc<DaemonPaidRetrieval>>> {
    let keys = config
        .paid_retrieval
        .credit
        .as_ref()
        .and(fips)
        .map(|_| crate::config::read_keys())
        .transpose()?;
    start_daemon_with_keys(config, data_dir, bind_address, fips, store, keys.as_ref()).await
}

pub async fn start_daemon_with_keys(
    config: &Config,
    data_dir: &Path,
    bind_address: &str,
    fips: Option<&DaemonFipsHandle>,
    store: &Arc<HashtreeStore>,
    keys: Option<&nostr::Keys>,
) -> Result<Option<Arc<DaemonPaidRetrieval>>> {
    start_daemon_with_keys_and_buckets(config, data_dir, bind_address, fips, store, keys, None)
        .await
}

pub async fn start_daemon_with_keys_and_buckets(
    config: &Config,
    data_dir: &Path,
    bind_address: &str,
    fips: Option<&DaemonFipsHandle>,
    store: &Arc<HashtreeStore>,
    keys: Option<&nostr::Keys>,
    buckets: Option<Arc<BucketManager>>,
) -> Result<Option<Arc<DaemonPaidRetrieval>>> {
    let cashu = start_daemon_cashu(config, data_dir, bind_address, fips, store, buckets).await?;
    let Some(credit) = &config.paid_retrieval.credit else {
        return Ok(cashu);
    };
    let fips = fips.context("Peer credit requires an authenticated FIPS endpoint")?;
    let keys = keys.context("Peer credit requires the active FIPS identity")?;
    let mut paid = match cashu {
        Some(paid) => {
            Arc::try_unwrap(paid).map_err(|_| anyhow::anyhow!("paid retrieval already shared"))?
        }
        None => DaemonPaidRetrieval {
            service: tokio::sync::Mutex::new(None),
            buying: None,
            selling: None,
            credit: None,
        },
    };
    let fallback = paid
        .buying
        .as_ref()
        .filter(|side| side.pays_for_http_reads)
        .map(|side| side.router.clone());
    paid.credit = Some(
        credit::RunningCredit::start(
            credit,
            data_dir,
            bind_address,
            fips,
            keys,
            store,
            fallback,
            config.paid_retrieval.cache_ciphertext_only,
        )
        .await?,
    );
    Ok(Some(Arc::new(paid)))
}

async fn start_daemon_cashu(
    config: &Config,
    data_dir: &Path,
    bind_address: &str,
    fips: Option<&DaemonFipsHandle>,
    store: &Arc<HashtreeStore>,
    buckets: Option<Arc<BucketManager>>,
) -> Result<Option<Arc<DaemonPaidRetrieval>>> {
    let wallet_mints = &config.cashu.accepted_mints;
    let settings =
        PaidRetrievalSettings::from_config(&config.paid_retrieval, wallet_mints, data_dir)
            .context("Paid retrieval is configured but cannot start")?;
    let Some(settings) = settings else {
        return Ok(None);
    };
    let helper = DurableCashuHelperClient::discover(data_dir)
        .context("Paid retrieval needs the htree-cashu wallet helper")?;
    let trusted_mints = settings.client.as_ref().map(|client| &client.policy.mints);
    let wallet =
        DurableCashuWallet::new(helper.clone(), trusted_mints.cloned().unwrap_or_default());
    let started = start_paid_retrieval_with_buckets(
        settings,
        bind_address,
        fips,
        store,
        buckets,
        Arc::new(wallet),
        Arc::new(DurableCashuReceiver::new(helper)),
    )
    .await
    .context("Paid retrieval is configured but cannot start")?;
    Ok(Some(started))
}

/// [`start_daemon_paid_retrieval`] with the wallet and the receiver supplied.
#[cfg(test)]
pub(crate) async fn start_paid_retrieval(
    settings: PaidRetrievalSettings,
    bind_address: &str,
    fips: Option<&DaemonFipsHandle>,
    store: &Arc<HashtreeStore>,
    wallet: Arc<dyn RetrievalWallet>,
    receiver: Arc<dyn PaymentReceiver>,
) -> Result<Arc<DaemonPaidRetrieval>> {
    start_paid_retrieval_with_buckets(settings, bind_address, fips, store, None, wallet, receiver)
        .await
}

pub(crate) async fn start_paid_retrieval_with_buckets(
    settings: PaidRetrievalSettings,
    bind_address: &str,
    fips: Option<&DaemonFipsHandle>,
    store: &Arc<HashtreeStore>,
    buckets: Option<Arc<BucketManager>>,
    wallet: Arc<dyn RetrievalWallet>,
    receiver: Arc<dyn PaymentReceiver>,
) -> Result<Arc<DaemonPaidRetrieval>> {
    let fips_off =
        "the FIPS endpoint is off (server.enable_fips, or a server mode without hash reads)";
    if fips.is_none() {
        if settings
            .provider
            .as_ref()
            .is_some_and(|provider| !provider.http)
        {
            bail!("{fips_off} and paid_retrieval.provider.http is false: there is nowhere to sell");
        }
        let fips_providers = settings
            .client
            .iter()
            .flat_map(|client| &client.providers)
            .filter(|peer| matches!(peer.place, ProviderPlace::Fips { .. }))
            .map(|peer| peer.name.as_str())
            .collect::<Vec<_>>();
        if !fips_providers.is_empty() {
            bail!(
                "{fips_off}, and {} can be reached only over FIPS",
                fips_providers.join(", ")
            );
        }
        if settings
            .client
            .as_ref()
            .is_some_and(|client| client.discover_fips_peers)
        {
            bail!("{fips_off}, and paid_retrieval.client.discover_fips_peers requires FIPS");
        }
    }
    let needs_fips_client = settings.client.iter().any(|client| {
        client.discover_fips_peers
            || client
                .providers
                .iter()
                .any(|peer| matches!(peer.place, ProviderPlace::Fips { .. }))
    });
    let fwd_paid_slot: Arc<std::sync::OnceLock<Arc<BlobRouter>>> =
        Arc::new(std::sync::OnceLock::new());
    let cache_store: Arc<dyn Store> = if settings.cache_ciphertext_only {
        Arc::new(CiphertextOnlyCacheStore::new(store.store_arc()))
    } else {
        store.store_arc()
    };
    let selling = match settings.provider {
        Some(provider) => Some(open_provider(
            provider,
            store,
            Arc::clone(&cache_store),
            buckets,
            receiver,
            fips,
            Arc::clone(&fwd_paid_slot),
        )?),
        None => None,
    };
    let carrier = FipsPaidConfig::default();
    let service = match (fips, &selling) {
        (Some(fips), Some(selling)) => Some(
            FipsPaidBlobService::serve_advertised(
                fips.endpoint.clone(),
                selling.provider.clone(),
                carrier,
                SAME_HOST_PROVIDER_PRIORITY,
            )
            .await,
        ),
        (Some(fips), None) if needs_fips_client => {
            Some(FipsPaidBlobService::client(fips.endpoint.clone(), carrier).await)
        }
        _ => None,
    }
    .transpose()
    .context("Failed to bind the paid blob service")?;
    let buying = match settings.client {
        Some(client) => {
            // A blob that was paid for is kept, never bought twice (subject to
            // ciphertext-only cache filtering when configured).
            let service = service.as_ref();
            Some(open_client(
                client,
                bind_address,
                fips,
                service,
                wallet,
                Some(cache_store),
            )?)
        }
        None => None,
    };
    if let Some(buying) = &buying {
        let _ = fwd_paid_slot.set(Arc::clone(&buying.router));
    }
    if let Some(selling) = &selling {
        let tariff = selling.provider.seller().config().tariff;
        tracing::info!(
            "Paid retrieval: selling at {} msat per {} bytes, at least {} msat per blob",
            tariff.rate.msat,
            tariff.rate.per_bytes,
            tariff.min_msat
        );
    }
    if let Some(buying) = &buying {
        tracing::info!(
            "Paid retrieval: buying from {} provider(s), {} sat left of {}",
            buying.routes.len(),
            buying.limit.remaining_sat(),
            buying.limit.limit_sat()
        );
    }
    Ok(Arc::new(DaemonPaidRetrieval {
        service: tokio::sync::Mutex::new(service),
        selling,
        buying,
        credit: None,
    }))
}

/// Store wrapper that admits `put` writes only for blobs passing strict
/// ciphertext-only checks (`validate_ciphertext_only_blob`). Reads and deletes
/// delegate straight through to the inner store.
pub(crate) struct CiphertextOnlyCacheStore {
    inner: Arc<dyn Store>,
}

impl CiphertextOnlyCacheStore {
    pub(crate) fn new(inner: Arc<dyn Store>) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl Store for CiphertextOnlyCacheStore {
    async fn put(&self, hash: hashtree_core::Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        if let Err(rej) = crate::server::ingest_filter::validate_ciphertext_only_blob(&data) {
            return Err(StoreError::Other(rej.reason));
        }
        self.inner.put(hash, data).await
    }

    async fn get(&self, hash: &hashtree_core::Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get(hash).await
    }

    async fn has(&self, hash: &hashtree_core::Hash) -> Result<bool, StoreError> {
        self.inner.has(hash).await
    }

    async fn delete(&self, hash: &hashtree_core::Hash) -> Result<bool, StoreError> {
        self.inner.delete(hash).await
    }
}

fn open_provider(
    settings: ProviderSettings,
    store: &Arc<HashtreeStore>,
    cache_store: Arc<dyn Store>,
    buckets: Option<Arc<BucketManager>>,
    receiver: Arc<dyn PaymentReceiver>,
    fips: Option<&DaemonFipsHandle>,
    fwd_paid_slot: Arc<std::sync::OnceLock<Arc<BlobRouter>>>,
) -> Result<SellingSide> {
    fs::create_dir_all(&settings.ledger_dir).context("Failed to create the paid ledger")?;
    keep_private(&settings.ledger_dir)?;
    let ledger = FileLedgerStore::open(&settings.ledger_dir)
        .context("Failed to open the paid ledger (is another daemon using it?)")?;
    // Only what this node stores AND allows on PaidRetrieval is sold;
    // private/owner-only blobs are never quoted or read.
    let local = StoreBlobRoute::new(store.store_arc());
    let base_source: Arc<dyn BlobRoute> = Arc::new(BlockingStoreRoute(Arc::new(local)));
    let source: Arc<dyn BlobRoute> = match buckets.clone() {
        Some(mgr) => Arc::new(BucketScopedRoute::new(
            base_source,
            mgr,
            ReadEndpoint::PaidRetrieval,
            None,
        )),
        None => base_source,
    };
    let probe_store = Arc::clone(store);
    let probe_buckets = buckets;
    let size_probe: hashtree_paid_retrieval::BlobSizeProbe = Arc::new(move |hash| {
        if let Some(mgr) = probe_buckets.as_deref() {
            if !mgr.allows_read(hash, None, ReadEndpoint::PaidRetrieval) {
                return None;
            }
        }
        probe_store.blob_size(hash).ok().flatten()
    });
    let sale_store = Arc::clone(store);
    let sale_hook: hashtree_paid_retrieval::PaidSaleHook = Arc::new(move |hash, bytes, msat| {
        sale_store.record_paid_sale(hash, bytes, msat);
    });
    let mut provider = PaidBlobProvider::open(
        source.clone(),
        receiver.clone(),
        settings.config.clone(),
        Arc::new(ledger),
    )
    .context("Failed to read the paid ledger")?
    .with_size_probe(size_probe.clone())
    .with_on_sale(sale_hook.clone());
    if settings.forward {
        struct DeferredPaidUpstream(Arc<std::sync::OnceLock<Arc<BlobRouter>>>);
        #[async_trait::async_trait]
        impl BlobRoute for DeferredPaidUpstream {
            async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
                let Some(router) = self.0.get() else {
                    return Ok(BlobReply::NoResult);
                };
                match router
                    .get_request_at_cost(request, None, None, BlobRouteCost::Paid)
                    .await?
                {
                    Some(data) => Ok(BlobReply::Data(data)),
                    None => Ok(BlobReply::NoResult),
                }
            }
        }
        let free_upstream: Option<Arc<dyn BlobRoute>> = fips.map(|f| {
            struct FreeResolverRoute(Arc<BlobRouter>);
            #[async_trait::async_trait]
            impl BlobRoute for FreeResolverRoute {
                async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
                    match self.0.get_request(request, None, None).await? {
                        Some(data) => Ok(BlobReply::Data(data)),
                        None => Ok(BlobReply::NoResult),
                    }
                }
            }
            Arc::new(FreeResolverRoute(Arc::clone(&f.blob_resolver))) as Arc<dyn BlobRoute>
        });
        let hint_probe: Option<hashtree_paid_retrieval::ForwardHintProbe> = fips.map(|f| {
            let bloom = Arc::clone(&f.root_bloom);
            Arc::new(move |hash: &hashtree_core::Hash| bloom.any_neighbor_hints(hash))
                as hashtree_paid_retrieval::ForwardHintProbe
        });
        let fwd = hashtree_paid_retrieval::PaidForwarding {
            free_upstream,
            paid_upstream: Arc::new(DeferredPaidUpstream(fwd_paid_slot)),
            cache: Some(cache_store),
            hint_probe,
            policy: hashtree_paid_retrieval::PaidForwardingPolicy {
                min_buyer_budget_msat: settings.config.tariff.min_msat.max(1),
                relay_markup_msat: settings.forward_markup_msat,
                max_htl: settings.forward_max_htl,
                ..Default::default()
            },
        };
        provider = provider.with_forwarding(fwd);
    }
    let http_provider = if settings.http {
        let http_ledger_dir = settings.ledger_dir.join("http");
        fs::create_dir_all(&http_ledger_dir).context("Failed to create the HTTP paid ledger")?;
        keep_private(&http_ledger_dir)?;
        let http_ledger = FileLedgerStore::open(&http_ledger_dir)
            .context("Failed to open the HTTP paid ledger")?;
        Some(
            PaidBlobProvider::open(source, receiver, settings.config, Arc::new(http_ledger))
                .context("Failed to read the HTTP paid ledger")?
                .with_size_probe(size_probe)
                .with_on_sale(sale_hook),
        )
    } else {
        None
    };
    let http = settings
        .http
        .then(|| Arc::new(Semaphore::new(MAX_HTTP_EXCHANGES)));
    Ok(SellingSide {
        provider,
        http_provider,
        paying_only: settings.paying_only,
        http,
    })
}

/// Take the accounts of `state_dir` for this process. Another htree process
/// that holds them, normally the running daemon, makes this fail.
fn lock_accounts(state_dir: &Path) -> Result<File> {
    let accounts = state_dir.join("accounts");
    fs::create_dir_all(&accounts).context("Failed to create the paid account directory")?;
    keep_private(state_dir)?;
    keep_private(&accounts)?;
    let lock = File::create(state_dir.join("accounts.lock"))
        .context("Failed to open the paid account lock")?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => bail!(
            "the paid accounts in {} are in use by another htree process; \
             if the daemon is running, stop it first",
            state_dir.display()
        ),
        Err(TryLockError::Error(error)) => {
            Err(error).context("Failed to lock the paid account directory")
        }
    }
}

fn open_client(
    settings: ClientSettings,
    bind_address: &str,
    fips: Option<&DaemonFipsHandle>,
    service: Option<&FipsPaidBlobService>,
    wallet: Arc<dyn RetrievalWallet>,
    cache: Option<Arc<dyn Store>>,
) -> Result<BuyingSide> {
    let lock = lock_accounts(&settings.state_dir)?;
    let accounts = settings.state_dir.join("accounts");
    let spend_store = Arc::new(FileSpendStore::new(settings.state_dir.join("spent")));
    let spent_sat = spend_store
        .load()
        .context("Failed to read what paid retrieval has spent")?;
    let limit = SpendingLimit::with_store(settings.spending_limit_sat, spent_sat, spend_store);
    let wallet: Arc<dyn RetrievalWallet> = Arc::new(LimitedWallet::new(wallet, limit.clone()));
    let mut routes = Vec::with_capacity(settings.providers.len());
    let mut explicit_npubs = std::collections::HashSet::new();
    for peer in settings.providers {
        if let ProviderPlace::Fips { ref npub, .. } = peer.place {
            explicit_npubs.insert(npub.clone());
        }
        let account_store = FileAccountStore::new(accounts.join(account_file(&peer.place)));
        let account = account_store
            .load()
            .with_context(|| format!("Failed to read the paid account with {}", peer.name))?
            .unwrap_or_default();
        let transport: Arc<dyn PaidBlobTransport> = match (&peer.place, service) {
            (ProviderPlace::Fips { identity, .. }, Some(service)) => {
                Arc::new(service.transport_to(*identity))
            }
            (ProviderPlace::Fips { .. }, None) => {
                bail!("{} can be reached only over FIPS, which is off", peer.name)
            }
            (ProviderPlace::Http { url }, _) => {
                Arc::new(HttpPaidTransport::at_endpoint(url.clone())?)
            }
        };
        let route = PaidBlobRoute::with_store(
            peer.name.clone(),
            transport,
            wallet.clone(),
            settings.policy.clone(),
            account,
            Arc::new(account_store),
        );
        routes.push(ClientRoute {
            name: peer.name,
            place: peer.place,
            route,
        });
    }
    let mut entries: Vec<BlobRouteEntry> = routes
        .iter()
        .map(|provider| {
            let route = Arc::new(provider.route.clone());
            BlobRouteEntry::paid(format!("paid:{}", provider.name), route)
        })
        .collect();
    let dynamic_fips = if settings.discover_fips_peers {
        match (fips, service) {
            (Some(fips), Some(service)) => {
                let dyn_route = Arc::new(dynamic_fips::DynamicFipsPaidRoute::new(
                    Arc::clone(&fips.endpoint),
                    service.transport_factory(),
                    wallet.clone(),
                    settings.policy.clone(),
                    accounts,
                    explicit_npubs,
                    Some(Arc::clone(&fips.root_bloom)),
                ));
                entries.push(BlobRouteEntry::paid(
                    "paid:fips-peers",
                    Arc::clone(&dyn_route) as Arc<dyn BlobRoute>,
                ));
                Some(dyn_route)
            }
            _ => bail!("discover_fips_peers requires an active FIPS endpoint and paid service"),
        }
    } else {
        None
    };
    let router_config = BlobRouterConfig {
        request_timeout: settings.policy.request_timeout,
        ..BlobRouterConfig::default()
    };
    let router = BlobRouter::new(entries, cache, router_config)
        .map_err(anyhow::Error::msg)
        .context("Failed to set up the paid blob routes")?;
    Ok(BuyingSide {
        limit,
        routes,
        dynamic_fips,
        router: Arc::new(router),
        pays_for_http_reads: settings.pay_for_remote_reads || binds_loopback(bind_address),
        _lock: lock,
    })
}

/// The file of the account with one provider: named by its npub, or by a
/// hash of its gateway's endpoint.
fn account_file(place: &ProviderPlace) -> String {
    match place {
        ProviderPlace::Fips { npub, .. } => format!("{npub}.account"),
        ProviderPlace::Http { url } => {
            let digest = hashtree_core::sha256(url.as_str().as_bytes());
            format!("http-{}.account", hex::encode(&digest[..16]))
        }
    }
}

/// The account files hold bearer ids and unredeemed tokens, and the ledger
/// the account ids of its buyers.
fn keep_private(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .context("Failed to make a paid retrieval directory private")?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn binds_loopback(bind_address: &str) -> bool {
    match bind_address.parse::<SocketAddr>() {
        Ok(address) => address.ip().is_loopback(),
        Err(_) => bind_address
            .rsplit_once(':')
            .is_some_and(|(host, _)| host.eq_ignore_ascii_case("localhost")),
    }
}
