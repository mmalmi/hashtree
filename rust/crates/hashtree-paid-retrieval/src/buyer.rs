//! The buying side of the exchange: one account with one provider.
//!
//! Nothing here fetches or verifies data. The caller asks for a unit, checks
//! what arrived against its hash, and tells the buyer; the buyer keeps the
//! ledger, decides about quotes and pays. A Hashtree blob route and a
//! BitTorrent downloader can share it as it is.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use hashtree_core::StoreError;

use crate::account::{AccountState, AccountStore, ClientPolicy, PaidRouteStats, PendingPayment};
use crate::funding::Funding;
use crate::message::{AccountId, ContentHash, LockKey, Quote, Reply, Request};
use crate::transport::PaidBlobTransport;
use crate::wallet::RetrievalWallet;

/// Charges remembered so that a free repeat is not counted a second time.
const MAX_COUNTED: usize = 128;

/// Terms from the provider's latest quote, needed to settle a debt later.
#[derive(Clone, Debug)]
pub(crate) struct Terms {
    pub mints: Vec<String>,
    pub methods: Vec<String>,
    pub min_topup_sat: u64,
    pub lock: Option<LockKey>,
}

pub(crate) struct State {
    pub account: AccountState,
    pub terms: Option<Terms>,
    /// Units whose charge is already in `charged_msat`, newest last.
    pub counted: VecDeque<ContentHash>,
    pub in_flight: usize,
    /// Payments the provider has acknowledged, to tell stale replies apart.
    pub credits: u64,
    /// The account was restored from a store: charges made since its last
    /// save are unknown until the provider reports its balance.
    pub resync: bool,
    /// Loaded cap for the one-time startup resync (kept separate from
    /// `account.resync_cap_msat`, which tracks the bound for a future crash).
    pub startup_resync_cap: Option<u64>,
    /// What the requests in flight authorised the provider to charge.
    pub in_flight_msat: u64,
    /// `charged_msat` as of the most recent durable save.
    pub persisted_charged_msat: u64,
    /// `resync_cap_msat` as of the most recent durable save.
    pub persisted_resync_cap_msat: Option<u64>,
    pub stats: PaidRouteStats,
}

pub(crate) struct Inner {
    pub provider: String,
    pub transport: Arc<dyn PaidBlobTransport>,
    pub wallet: Arc<dyn RetrievalWallet>,
    pub policy: ClientPolicy,
    pub store: Option<Arc<dyn AccountStore>>,
    pub state: Mutex<State>,
    /// Serialises payments so that concurrent requests share one top-up.
    pub paying: tokio::sync::Mutex<()>,
}

impl Inner {
    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The account id to name on the wire: none on a carrier that
    /// authenticates this client, whose identity is then the account.
    pub(crate) fn wire_account(&self) -> Option<AccountId> {
        match self.transport.authenticates_peer() {
            true => None,
            false => Some(self.state().account.account),
        }
    }

    /// Save the account where a restart will find it.
    pub(crate) fn persist(&self) -> Result<(), StoreError> {
        self.persist_with_cap(None)
    }

    /// Save the account with an explicit or automatically computed restart
    /// resync cap. When `in_flight == 0`, the cap is `0` so a restart with no
    /// outstanding read cannot write off missing balance.
    pub(crate) fn persist_with_cap(&self, explicit_cap: Option<u64>) -> Result<(), StoreError> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let account = {
            let mut state = self.state();
            let cap = explicit_cap.unwrap_or_else(|| {
                if state.in_flight == 0 {
                    0
                } else {
                    state
                        .in_flight_msat
                        .saturating_add(self.policy.max_loss_msat)
                }
            });
            state.account.resync_cap_msat = Some(cap);
            state.account.clone()
        };
        store.save(&account).map_err(|error| {
            StoreError::Other(format!("paid route cannot save its account: {error}"))
        })?;
        let mut state = self.state();
        state.persisted_charged_msat = account.charged_msat;
        state.persisted_resync_cap_msat = account.resync_cap_msat;
        Ok(())
    }

    pub(crate) async fn exchange(
        &self,
        request: &Request,
        deadline: Instant,
    ) -> Result<Reply, StoreError> {
        let deadline = tokio::time::Instant::from_std(deadline);
        let reply = tokio::time::timeout_at(deadline, self.transport.exchange(request.encode()))
            .await
            .map_err(|_| {
                StoreError::Other("paid route timed out; availability is unknown".into())
            })??;
        Reply::decode(&reply)
            .map_err(|error| StoreError::Other(format!("paid route provider sent an {error}")))
    }

    /// Record the provider's reported balance and stop paying a provider that
    /// took more than verified deliveries explain. `request` is the caller's
    /// own request in flight, if the balance came in a reply to one; while
    /// other requests are in flight the reported balance may already include
    /// their charges.
    pub(crate) fn note_balance(
        &self,
        state: &mut State,
        balance_msat: i64,
        request: Option<&InFlight>,
    ) {
        // A reply to a request sent before the latest acknowledged payment may
        // predate that credit; its balance says nothing about the account now.
        if request.is_some_and(|request| request.credits != state.credits) {
            return;
        }
        let own = usize::from(request.is_some());
        state.account.balance_msat = balance_msat;
        if state.in_flight > own || state.account.blocked.is_some() {
            return;
        }
        let loss_msat = state.account.loss_msat();
        if std::mem::take(&mut state.resync) {
            // Charges since the last save were never recorded here, so the
            // first balance after a restart may resync up to the persisted
            // `resync_cap_msat` (bounded by outstanding authorizations when
            // checkpointed). A provider may never use resync to invent
            // unbounded debt or write off missing balance when no read was
            // outstanding.
            let min_resync_balance = if self.transport.authenticates_peer() {
                -i64::try_from(self.policy.max_prepaid_msat).unwrap_or(i64::MAX)
            } else {
                0
            };
            if balance_msat >= min_resync_balance {
                let cap = state.startup_resync_cap.take().unwrap_or(u64::MAX);
                let writeoff = loss_msat.min(cap);
                state.account.charged_msat = state.account.charged_msat.saturating_add(writeoff);
                state.stats.resynced_msat += writeoff;
                let remaining_loss = state.account.loss_msat();
                if remaining_loss > self.policy.max_loss_msat {
                    state.account.blocked = Some(format!(
                        "provider balance is {remaining_loss} msat lower than verified deliveries explain"
                    ));
                }
                return;
            }
        }
        if loss_msat > self.policy.max_loss_msat {
            state.account.blocked = Some(format!(
                "provider balance is {loss_msat} msat lower than verified deliveries explain"
            ));
        }
    }
}

/// One request for a unit that the provider has not answered yet.
pub struct InFlight {
    inner: Arc<Inner>,
    authorised_msat: u64,
    credits: u64,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut state = self.inner.state();
        state.in_flight -= 1;
        state.in_flight_msat = state.in_flight_msat.saturating_sub(self.authorised_msat);
    }
}

/// The client's account with one provider: ledger, quote decisions, payment.
#[derive(Clone)]
pub struct PaidBuyer {
    inner: Arc<Inner>,
}

impl PaidBuyer {
    /// `provider` is the application's name for the seller, passed to the
    /// wallet with every payment. Nothing is saved: use
    /// [`PaidBuyer::with_store`] wherever real money is paid.
    pub fn new(
        provider: impl Into<String>,
        transport: Arc<dyn PaidBlobTransport>,
        wallet: Arc<dyn RetrievalWallet>,
        policy: ClientPolicy,
        account: AccountState,
    ) -> Self {
        Self::build(provider.into(), transport, wallet, policy, account, None)
    }

    /// A buyer that saves its account in `store` before it asks the wallet
    /// for a payment and whenever a payment changes state. `account` is what
    /// the store held, or a new account.
    pub fn with_store(
        provider: impl Into<String>,
        transport: Arc<dyn PaidBlobTransport>,
        wallet: Arc<dyn RetrievalWallet>,
        policy: ClientPolicy,
        account: AccountState,
        store: Arc<dyn AccountStore>,
    ) -> Self {
        Self::build(
            provider.into(),
            transport,
            wallet,
            policy,
            account,
            Some(store),
        )
    }

    fn build(
        provider: String,
        transport: Arc<dyn PaidBlobTransport>,
        wallet: Arc<dyn RetrievalWallet>,
        policy: ClientPolicy,
        account: AccountState,
        store: Option<Arc<dyn AccountStore>>,
    ) -> Self {
        let resync = account.has_history();
        let startup_resync_cap = account.resync_cap_msat;
        let persisted_charged_msat = account.charged_msat;
        let persisted_resync_cap_msat = account.resync_cap_msat;
        Self {
            inner: Arc::new(Inner {
                provider,
                transport,
                wallet,
                policy,
                store,
                state: Mutex::new(State {
                    account,
                    terms: None,
                    counted: VecDeque::new(),
                    in_flight: 0,
                    in_flight_msat: 0,
                    persisted_charged_msat,
                    persisted_resync_cap_msat,
                    credits: 0,
                    resync,
                    startup_resync_cap,
                    stats: PaidRouteStats::default(),
                }),
                paying: tokio::sync::Mutex::new(()),
            }),
        }
    }

    pub fn policy(&self) -> &ClientPolicy {
        &self.inner.policy
    }

    pub fn account_id(&self) -> AccountId {
        self.inner.state().account.account
    }

    /// The account as it should be persisted.
    pub fn account_state(&self) -> AccountState {
        self.inner.state().account.clone()
    }

    pub fn stats(&self) -> PaidRouteStats {
        self.inner.state().stats.clone()
    }

    /// Pay this provider again after a block, writing off the recorded loss.
    /// Saves the account when the buyer has a store; a failed save is
    /// returned and the change stays in memory.
    pub fn clear_block(&self) -> Result<(), StoreError> {
        {
            let mut state = self.inner.state();
            let loss_msat = state.account.loss_msat();
            state.account.charged_msat = state.account.charged_msat.saturating_add(loss_msat);
            state.account.blocked = None;
        }
        self.inner.persist()
    }

    /// Get ready to request a unit: an unacknowledged token or a debt comes
    /// first. Returns `false` when this provider is blocked.
    pub async fn prepare(&self, deadline: Instant) -> Result<bool, StoreError> {
        let unsettled = {
            let mut state = self.inner.state();
            if state.account.blocked.is_some() {
                state.stats.declined_blocked += 1;
                return Ok(false);
            }
            state.account.intent.is_some()
                || state.account.pending.is_some()
                || state.account.balance_msat < 0
        };
        if unsettled {
            Funding::run(&self.inner, None, false, deadline).await?;
        }
        Ok(true)
    }

    /// Like [`PaidBuyer::prepare`], for a request that will carry a fresh
    /// pending token itself: such a token is returned instead of being sent
    /// on its own.
    pub(crate) async fn prepare_carrying(
        &self,
        deadline: Instant,
    ) -> Result<Option<Option<PendingPayment>>, StoreError> {
        let (unsettled, carried) = {
            let mut state = self.inner.state();
            if state.account.blocked.is_some() {
                state.stats.declined_blocked += 1;
                return Ok(None);
            }
            let fresh = state
                .account
                .pending
                .clone()
                .filter(|pending| pending.attempts == 0 && state.account.intent.is_none());
            let unsettled = state.account.intent.is_some()
                || (state.account.pending.is_some() && fresh.is_none())
                || (state.account.balance_msat < 0 && fresh.is_none());
            (unsettled, fresh)
        };
        if unsettled {
            Funding::run(&self.inner, None, false, deadline).await?;
            let pending = self.inner.state().account.pending.clone();
            return Ok(Some(pending.filter(|pending| pending.attempts == 0)));
        }
        Ok(Some(carried))
    }

    /// Take the payment lock for a request that carries `pending`, so that
    /// one request at a time carries a token. Returns the lock and the token
    /// if it is still unsettled once the lock is held.
    pub(crate) async fn carry(
        &self,
        pending: Option<PendingPayment>,
    ) -> (
        Option<tokio::sync::MutexGuard<'_, ()>>,
        Option<PendingPayment>,
    ) {
        let Some(pending) = pending else {
            return (None, None);
        };
        let guard = self.inner.paying.lock().await;
        let current = self.inner.state().account.pending.as_ref().map(|p| p.id);
        match current == Some(pending.id) {
            true => (Some(guard), Some(pending)),
            false => (None, None),
        }
    }

    /// Fund a quote, leaving a new token for the next request to carry.
    pub(crate) async fn fund_carrying(
        &self,
        quote: Quote,
        deadline: Instant,
    ) -> Result<bool, StoreError> {
        Funding::run(&self.inner, Some(quote), true, deadline).await
    }

    /// Settle a token that `request` carried, from the reply to it. After a
    /// credit, the reply's balance counts as current for `request`.
    pub(crate) async fn settle_carried(
        &self,
        request: &mut InFlight,
        pending: &PendingPayment,
        reply: &Reply,
    ) -> Result<(), StoreError> {
        if self.inner.settle_carried(pending, reply).await? {
            request.credits = self.inner.state().credits;
        }
        Ok(())
    }

    /// The account id to name on the wire, if the carrier needs one.
    pub(crate) fn wire_account(&self) -> Option<AccountId> {
        self.inner.wire_account()
    }

    /// Persist the current verified charges and exact outstanding debit
    /// authorizations. Calling this before shutdown (when no reads are in
    /// flight) sets `resync_cap_msat = Some(0)` so a restart cannot write off
    /// missing balance.
    pub fn checkpoint(&self) -> Result<(), StoreError> {
        let cap = self.inner.state().in_flight_msat;
        self.inner.persist_with_cap(Some(cap))
    }

    /// Mark a request as outstanding until the returned guard is dropped.
    /// `authorised_msat` is the most the request lets the provider charge.
    pub fn begin(&self, authorised_msat: u64) -> InFlight {
        let (credits, need_checkpoint) = {
            let mut state = self.inner.state();
            state.in_flight += 1;
            state.in_flight_msat = state.in_flight_msat.saturating_add(authorised_msat);
            let need_checkpoint = self.inner.store.is_some()
                && state.account.has_history()
                && state.persisted_resync_cap_msat.is_some_and(|cap| {
                    let unpersisted = state
                        .account
                        .charged_msat
                        .saturating_sub(state.persisted_charged_msat);
                    unpersisted.saturating_add(state.in_flight_msat) > cap
                });
            (state.credits, need_checkpoint)
        };
        if need_checkpoint {
            let _ = self.inner.persist();
        }
        InFlight {
            inner: Arc::clone(&self.inner),
            authorised_msat,
            credits,
        }
    }

    /// Send one request over the transport and decode its reply.
    pub async fn exchange(
        &self,
        request: &Request,
        deadline: Instant,
    ) -> Result<Reply, StoreError> {
        self.inner.exchange(request, deadline).await
    }

    /// Take note of a quote. Returns `false` when its price is above
    /// `max_tariff`, in which case it must not be funded.
    pub fn quoted(&self, request: &InFlight, quote: &Quote) -> bool {
        let mut state = self.inner.state();
        if quote.price_msat > self.inner.policy.max_tariff.price_msat(quote.size) {
            state.stats.declined_price += 1;
            return false;
        }
        self.inner
            .note_balance(&mut state, quote.balance_msat, Some(request));
        state.terms = Some(Terms {
            mints: quote.mints.clone(),
            methods: quote.methods.clone(),
            min_topup_sat: quote.min_topup_sat,
            lock: quote.lock,
        });
        true
    }

    /// Record a unit of `size` bytes that arrived and matched its hash.
    pub fn delivered(
        &self,
        request: &InFlight,
        content: ContentHash,
        size: u64,
        charged_msat: u64,
        balance_msat: i64,
        duplicate: bool,
    ) {
        let mut state = self.inner.state();
        // A free repeat reports the original charge. It is counted only if
        // that charge's first reply never arrived here.
        if !(duplicate && state.counted.contains(&content)) {
            state.account.charged_msat = state.account.charged_msat.saturating_add(charged_msat);
            state.counted.push_back(content);
            if state.counted.len() > MAX_COUNTED {
                state.counted.pop_front();
            }
        }
        state.stats.blobs += 1;
        state.stats.bytes += size;
        let fair_msat = self.inner.policy.max_tariff.price_msat(size);
        if charged_msat > request.authorised_msat.min(fair_msat) && state.account.blocked.is_none()
        {
            state.account.blocked = Some(format!(
                "provider charged {charged_msat} msat for a unit worth at most {fair_msat}"
            ));
        }
        self.inner
            .note_balance(&mut state, balance_msat, Some(request));
    }

    /// Record a reply whose bytes did not match the hash. It is not a
    /// delivery: its charge stays unexplained and counts towards the loss
    /// that blocks this provider.
    pub fn undelivered(&self, request: &InFlight, balance_msat: i64) {
        let mut state = self.inner.state();
        state.stats.invalid_blobs += 1;
        self.inner
            .note_balance(&mut state, balance_msat, Some(request));
    }

    /// Make the account able to pay for `quote`; without one, resend an
    /// unacknowledged payment and pay any debt. Returns `false` when the
    /// client declines to pay (limit, mint, blocked provider).
    pub async fn fund(&self, quote: Option<Quote>, deadline: Instant) -> Result<bool, StoreError> {
        Funding::run(&self.inner, quote, false, deadline).await
    }

    /// Resend an unacknowledged payment, try the oldest unresolved token
    /// again and pay any debt now.
    pub async fn settle(&self) -> Result<(), StoreError> {
        let deadline = Instant::now() + self.inner.policy.request_timeout;
        self.fund(None, deadline).await.map(|_| ())
    }
}
