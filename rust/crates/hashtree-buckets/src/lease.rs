use async_trait::async_trait;
use hashtree_core::sha256;
use serde::{Deserialize, Serialize};

use crate::journal::JournalEntry;
use crate::manager::{random_id, BucketManager};
use crate::model::{
    BucketRole, Grant, GrantSource, GrantState, PurchaseRecord, PurchaseState, RestoreTerms,
    StorageQuote,
};
use crate::{BucketError, Result};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LeaseReceiveError {
    /// Permanent token rejection (malformed, wrong mint, spent elsewhere).
    #[error("lease payment rejected: {0}")]
    Rejected(String),
    /// Transient mint/helper/IPC error; redemption state is unknown and must
    /// remain pending so a retry can reconcile without losing buyer funds.
    #[error("lease payment temporarily unavailable: {0}")]
    Unavailable(String),
}

/// Payment settlement boundary for fixed-term storage leases.
///
/// Kept explicitly separate from `hashtree-paid-retrieval`'s retrieval account
/// ledger so lease debits never silently draw down a buyer's retrieval balance.
#[async_trait]
pub trait LeasePaymentReceiver: Send + Sync {
    async fn receive(
        &self,
        mint_url: &str,
        token: &str,
    ) -> std::result::Result<u64, LeaseReceiveError>;

    async fn already_received(
        &self,
        _mint_url: &str,
        _token: &str,
    ) -> std::result::Result<Option<u64>, LeaseReceiveError> {
        Ok(None)
    }
}

/// One advertised fixed-term quota plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeasePlan {
    pub plan_id: String,
    pub label: String,
    pub bucket: String,
    pub quota_bytes: u64,
    pub term_secs: u64,
    pub price_sat: u64,
    #[serde(default)]
    pub restore_terms: RestoreTerms,
}

/// Provider configuration for selling fixed-term prepaid logical storage quota.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseOfferConfig {
    pub provider_id: String,
    pub accepted_mints: Vec<String>,
    #[serde(default = "default_quote_ttl_secs")]
    pub quote_ttl_secs: u64,
    pub plans: Vec<LeasePlan>,
}

fn default_quote_ttl_secs() -> u64 {
    300
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteRequest {
    pub plan_id: String,
    pub owner_pubkey: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renew_grant_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseRequest {
    /// Stable client-generated idempotency key (one purchase_id -> one grant -> one debit).
    pub purchase_id: String,
    pub quote_id: String,
    pub owner_pubkey: [u8; 32],
    pub mint_url: String,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseOutcome {
    pub purchase_id: String,
    pub quote_id: String,
    pub grant: Grant,
    pub paid_sat: u64,
    pub replayed: bool,
}

fn normalize_mint(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

impl BucketManager {
    /// Issue a bound fixed-term storage quote, reserving actual physical store
    /// capacity BEFORE any funds are accepted.
    pub fn create_lease_quote(
        &self,
        request: &QuoteRequest,
        offer: &LeaseOfferConfig,
    ) -> Result<StorageQuote> {
        if offer.accepted_mints.is_empty() {
            return Err(BucketError::InvalidConfig(
                "lease offer has no accepted mints".into(),
            ));
        }
        let plan = offer
            .plans
            .iter()
            .find(|p| p.plan_id == request.plan_id)
            .ok_or_else(|| {
                BucketError::InvalidQuote(format!("unknown plan '{}'", request.plan_id))
            })?;
        if plan.quota_bytes == 0 || plan.term_secs == 0 || plan.price_sat == 0 {
            return Err(BucketError::InvalidConfig(format!(
                "plan '{}' must have positive quota_bytes, term_secs, and price_sat",
                plan.plan_id
            )));
        }

        let now = self.now_unix_secs();
        let mut inner = self.lock_inner();
        let bucket = inner
            .buckets
            .get(&plan.bucket)
            .ok_or_else(|| BucketError::BucketNotFound(plan.bucket.clone()))?
            .clone();
        if bucket.role != BucketRole::Hosted {
            return Err(BucketError::InvalidConfig(format!(
                "plan '{}' targets non-hosted bucket '{}'",
                plan.plan_id, plan.bucket
            )));
        }

        let incremental_bytes = if let Some(ref renew_id) = request.renew_grant_id {
            let existing = inner
                .state
                .grants
                .get(renew_id)
                .ok_or_else(|| BucketError::GrantNotFound(renew_id.clone()))?;
            if existing.owner_pubkey != request.owner_pubkey {
                return Err(BucketError::InvalidQuote(
                    "cannot renew another uploader's grant".into(),
                ));
            }
            if existing.bucket != plan.bucket {
                return Err(BucketError::InvalidQuote(
                    "renewal plan bucket does not match existing grant".into(),
                ));
            }
            if existing.revoked || existing.purged_at.is_some() {
                return Err(BucketError::InvalidQuote(
                    "cannot renew a revoked or purged grant".into(),
                ));
            }
            if plan.quota_bytes < existing.used_bytes {
                return Err(BucketError::QuotaExceeded {
                    required: existing.used_bytes,
                    quota: plan.quota_bytes,
                });
            }
            plan.quota_bytes.saturating_sub(existing.quota_bytes)
        } else {
            plan.quota_bytes
        };

        // Fail before issuing any quote or accepting funds if physical capacity
        // (including already-sold unused quota and active quotes) is exhausted.
        inner.check_bucket_capacity_headroom(&plan.bucket, incremental_bytes, now)?;

        let quote = StorageQuote {
            quote_id: random_id("quote"),
            provider_id: offer.provider_id.clone(),
            owner_pubkey: request.owner_pubkey,
            bucket: bucket.name,
            store_id: bucket.store_id,
            quota_bytes: plan.quota_bytes,
            term_secs: plan.term_secs,
            grace_secs: plan.restore_terms.grace_secs,
            price_sat: plan.price_sat,
            created_at: now,
            valid_until: now.saturating_add(offer.quote_ttl_secs.max(30)),
            restore_terms: plan.restore_terms.clone(),
            accepted_mints: offer.accepted_mints.clone(),
            renew_grant_id: request.renew_grant_id.clone(),
            reserved_capacity_bytes: incremental_bytes,
        };
        inner.append_and_apply(vec![JournalEntry::QuoteSave(quote.clone())])?;
        Ok(quote)
    }

    /// Crash-safe fixed-term lease purchase or renewal.
    ///
    /// Guarantees:
    /// - One `purchase_id` -> at most one redemption and one grant activation.
    /// - Replaying an activated `purchase_id` returns the original grant & expiry.
    /// - A crash after redemption and before activation resumes activation on retry
    ///   without redeeming again.
    pub async fn settle_lease_purchase(
        &self,
        request: &PurchaseRequest,
        receiver: &dyn LeasePaymentReceiver,
    ) -> Result<PurchaseOutcome> {
        self.settle_lease_purchase_with_hook(request, receiver, || Ok(()))
            .await
    }

    /// Same as [`Self::settle_lease_purchase`], with a deterministic crash hook
    /// invoked immediately after durable redemption recording and before grant
    /// activation.
    pub async fn settle_lease_purchase_with_hook<F>(
        &self,
        request: &PurchaseRequest,
        receiver: &dyn LeasePaymentReceiver,
        after_redemption_hook: F,
    ) -> Result<PurchaseOutcome>
    where
        F: FnOnce() -> Result<()>,
    {
        if request.purchase_id.trim().is_empty() || request.purchase_id.len() > 128 {
            return Err(BucketError::PurchaseConflict(
                "purchase_id must be 1..=128 bytes".into(),
            ));
        }

        struct PurchaseFlightGuard {
            id: String,
            set: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
        }
        impl Drop for PurchaseFlightGuard {
            fn drop(&mut self) {
                self.set
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .remove(&self.id);
            }
        }
        {
            let mut active = self
                .inflight_purchases
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !active.insert(request.purchase_id.clone()) {
                return Err(BucketError::PaymentUnavailable(
                    "purchase settlement already in progress".into(),
                ));
            }
        }
        let _flight_guard = PurchaseFlightGuard {
            id: request.purchase_id.clone(),
            set: std::sync::Arc::clone(&self.inflight_purchases),
        };

        let now = self.now_unix_secs();
        let token_hash = sha256(request.token.as_bytes());
        let normalized_mint = normalize_mint(&request.mint_url);

        enum Step {
            Replay(PurchaseOutcome),
            ActivateAlreadyRedeemed {
                quote: StorageQuote,
                received_sat: u64,
                mint_url: String,
                token_hash: [u8; 32],
            },
            Redeem {
                quote: StorageQuote,
                recover: bool,
                mint_url: String,
            },
        }

        let step = {
            let mut inner = self.lock_inner();

            if let Some(existing) = inner.state.purchases.get(&request.purchase_id).cloned() {
                if existing.owner_pubkey != request.owner_pubkey
                    || existing.quote_id != request.quote_id
                {
                    return Err(BucketError::PurchaseConflict(
                        "purchase_id already bound to a different quote or uploader".into(),
                    ));
                }
                match existing.status {
                    PurchaseState::Activated {
                        grant_id, paid_sat, ..
                    } => {
                        let grant = inner
                            .state
                            .grants
                            .get(&grant_id)
                            .ok_or_else(|| BucketError::GrantNotFound(grant_id.clone()))?
                            .clone();
                        Step::Replay(PurchaseOutcome {
                            purchase_id: existing.purchase_id,
                            quote_id: existing.quote_id,
                            grant,
                            paid_sat,
                            replayed: true,
                        })
                    }
                    PurchaseState::Redeemed {
                        token_hash: saved_hash,
                        mint_url,
                        received_sat,
                        ..
                    } => {
                        let quote = inner
                            .state
                            .quotes
                            .get(&existing.quote_id)
                            .ok_or_else(|| BucketError::InvalidQuote(existing.quote_id.clone()))?
                            .clone();
                        Step::ActivateAlreadyRedeemed {
                            quote,
                            received_sat,
                            mint_url,
                            token_hash: saved_hash,
                        }
                    }
                    PurchaseState::PendingSettlement {
                        token_hash: saved_hash,
                        mint_url,
                        ..
                    } => {
                        if saved_hash != token_hash {
                            return Err(BucketError::PurchaseConflict(
                                "purchase_id already pending with a different token".into(),
                            ));
                        }
                        let quote = inner
                            .state
                            .quotes
                            .get(&existing.quote_id)
                            .ok_or_else(|| BucketError::InvalidQuote(existing.quote_id.clone()))?
                            .clone();
                        Step::Redeem {
                            quote,
                            recover: true,
                            mint_url,
                        }
                    }
                    PurchaseState::Failed { reason, .. } => {
                        return Err(BucketError::PaymentRejected(reason));
                    }
                }
            } else {
                // Reject replaying a token already bound to another purchase.
                if let Some(other_pid) = inner.state.purchases_by_token.get(&token_hash) {
                    if other_pid != &request.purchase_id {
                        return Err(BucketError::TokenReplay);
                    }
                }

                let quote = inner
                    .state
                    .quotes
                    .get(&request.quote_id)
                    .ok_or_else(|| BucketError::InvalidQuote(request.quote_id.clone()))?
                    .clone();
                if quote.owner_pubkey != request.owner_pubkey {
                    return Err(BucketError::InvalidQuote(
                        "quote belongs to another uploader".into(),
                    ));
                }
                if now >= quote.valid_until {
                    return Err(BucketError::InvalidQuote("quote has expired".into()));
                }
                let matched_mint = quote
                    .accepted_mints
                    .iter()
                    .find(|m| normalize_mint(m) == normalized_mint)
                    .cloned()
                    .ok_or_else(|| {
                        BucketError::PaymentRejected(format!(
                            "mint '{}' is not accepted for this quote",
                            request.mint_url
                        ))
                    })?;

                // Persist PendingSettlement BEFORE asking the mint to redeem.
                let pending = PurchaseRecord {
                    purchase_id: request.purchase_id.clone(),
                    quote_id: quote.quote_id.clone(),
                    owner_pubkey: request.owner_pubkey,
                    status: PurchaseState::PendingSettlement {
                        token_hash,
                        mint_url: matched_mint.clone(),
                        created_at: now,
                    },
                };
                inner.append_and_apply(vec![JournalEntry::PurchaseUpdate(pending)])?;
                Step::Redeem {
                    quote,
                    recover: false,
                    mint_url: matched_mint,
                }
            }
        };

        let (quote, received_sat, mint_url, final_token_hash) = match step {
            Step::Replay(outcome) => return Ok(outcome),
            Step::ActivateAlreadyRedeemed {
                quote,
                received_sat,
                mint_url,
                token_hash,
            } => (quote, received_sat, mint_url, token_hash),
            Step::Redeem {
                quote,
                recover,
                mint_url,
            } => {
                let received_sat = match receiver.receive(&mint_url, &request.token).await {
                    Ok(sat) => sat,
                    Err(LeaseReceiveError::Unavailable(reason)) => {
                        // Keep PendingSettlement open in the journal so retries
                        // reconcile safely without losing buyer funds.
                        return Err(BucketError::PaymentUnavailable(reason));
                    }
                    Err(LeaseReceiveError::Rejected(reason)) => {
                        let recovered = if recover {
                            match receiver.already_received(&mint_url, &request.token).await {
                                Ok(Some(sat)) => Some(sat),
                                Ok(None) => None,
                                Err(LeaseReceiveError::Unavailable(err)) => {
                                    return Err(BucketError::PaymentUnavailable(err));
                                }
                                Err(LeaseReceiveError::Rejected(_)) => None,
                            }
                        } else {
                            None
                        };
                        match recovered {
                            Some(sat) => sat,
                            None => {
                                let failed_at = self.now_unix_secs();
                                let mut inner = self.lock_inner();
                                let _ = inner.append_and_apply(vec![JournalEntry::PurchaseUpdate(
                                    PurchaseRecord {
                                        purchase_id: request.purchase_id.clone(),
                                        quote_id: quote.quote_id.clone(),
                                        owner_pubkey: request.owner_pubkey,
                                        status: PurchaseState::Failed {
                                            reason: reason.clone(),
                                            failed_at,
                                        },
                                    },
                                )]);
                                return Err(BucketError::PaymentRejected(reason));
                            }
                        }
                    }
                };

                if received_sat < quote.price_sat {
                    let reason = format!(
                        "received {received_sat} sat, but quote requires {} sat",
                        quote.price_sat
                    );
                    let failed_at = self.now_unix_secs();
                    let mut inner = self.lock_inner();
                    let _ = inner.append_and_apply(vec![JournalEntry::PurchaseUpdate(
                        PurchaseRecord {
                            purchase_id: request.purchase_id.clone(),
                            quote_id: quote.quote_id.clone(),
                            owner_pubkey: request.owner_pubkey,
                            status: PurchaseState::Failed {
                                reason: reason.clone(),
                                failed_at,
                            },
                        },
                    )]);
                    return Err(BucketError::PaymentRejected(reason));
                }

                // Durably record Redeemed BEFORE grant activation so a crash in
                // between never asks the mint twice and resumes activation cleanly.
                let redeemed_at = self.now_unix_secs();
                {
                    let mut inner = self.lock_inner();
                    inner.append_and_apply(vec![JournalEntry::PurchaseUpdate(PurchaseRecord {
                        purchase_id: request.purchase_id.clone(),
                        quote_id: quote.quote_id.clone(),
                        owner_pubkey: request.owner_pubkey,
                        status: PurchaseState::Redeemed {
                            token_hash,
                            mint_url: mint_url.clone(),
                            received_sat,
                            redeemed_at,
                        },
                    })])?;
                }

                after_redemption_hook()?;

                (quote, received_sat, mint_url, token_hash)
            }
        };

        // Step C: Atomically activate (or renew) the grant and mark purchase Activated.
        let activated_at = self.now_unix_secs();
        let mut inner = self.lock_inner();

        // Guard against concurrent duplicate caller finishing activation first.
        if let Some(existing) = inner.state.purchases.get(&request.purchase_id) {
            if let PurchaseState::Activated {
                grant_id, paid_sat, ..
            } = &existing.status
            {
                let grant = inner
                    .state
                    .grants
                    .get(grant_id)
                    .ok_or_else(|| BucketError::GrantNotFound(grant_id.clone()))?
                    .clone();
                return Ok(PurchaseOutcome {
                    purchase_id: request.purchase_id.clone(),
                    quote_id: quote.quote_id.clone(),
                    grant,
                    paid_sat: *paid_sat,
                    replayed: true,
                });
            }
        }

        let (grant, expires_at, grace_until) = if let Some(ref renew_id) = quote.renew_grant_id {
            let mut existing = inner
                .state
                .grants
                .get(renew_id)
                .ok_or_else(|| BucketError::GrantNotFound(renew_id.clone()))?
                .clone();
            let base = existing
                .expires_at
                .map_or(activated_at, |prev| prev.max(activated_at));
            let new_expires = base.saturating_add(quote.term_secs);
            let new_grace = new_expires.saturating_add(quote.grace_secs);
            existing.quota_bytes = quote.quota_bytes;
            existing.expires_at = Some(new_expires);
            existing.grace_until = Some(new_grace);
            existing.restore_terms = quote.restore_terms.clone();
            existing.source = GrantSource::Paid {
                purchase_id: request.purchase_id.clone(),
                quote_id: quote.quote_id.clone(),
                price_sat: received_sat,
                mint_url: mint_url.clone(),
            };
            (existing, new_expires, new_grace)
        } else {
            let grant_id = format!("lease-{}", request.purchase_id);
            let expires_at = activated_at.saturating_add(quote.term_secs);
            let grace_until = expires_at.saturating_add(quote.grace_secs);
            let grant = Grant {
                grant_id,
                bucket: quote.bucket.clone(),
                store_id: quote.store_id.clone(),
                owner_pubkey: quote.owner_pubkey,
                quota_bytes: quote.quota_bytes,
                issued_at: activated_at,
                expires_at: Some(expires_at),
                grace_until: Some(grace_until),
                restore_terms: quote.restore_terms.clone(),
                source: GrantSource::Paid {
                    purchase_id: request.purchase_id.clone(),
                    quote_id: quote.quote_id.clone(),
                    price_sat: received_sat,
                    mint_url: mint_url.clone(),
                },
                revoked: false,
                purged_at: None,
                used_bytes: 0,
                claim_count: 0,
            };
            (grant, expires_at, grace_until)
        };

        let grant_id = grant.grant_id.clone();
        let purchase_record = PurchaseRecord {
            purchase_id: request.purchase_id.clone(),
            quote_id: quote.quote_id.clone(),
            owner_pubkey: quote.owner_pubkey,
            status: PurchaseState::Activated {
                token_hash: final_token_hash,
                mint_url,
                grant_id: grant_id.clone(),
                expires_at,
                grace_until,
                paid_sat: received_sat,
                activated_at,
            },
        };

        inner.append_and_apply(vec![
            JournalEntry::GrantUpsert(grant),
            JournalEntry::PurchaseUpdate(purchase_record),
        ])?;

        let stored_grant = inner
            .state
            .grants
            .get(&grant_id)
            .expect("grant activated")
            .clone();

        Ok(PurchaseOutcome {
            purchase_id: request.purchase_id.clone(),
            quote_id: quote.quote_id,
            grant: stored_grant,
            paid_sat: received_sat,
            replayed: false,
        })
    }

    /// Look up a settled purchase record by `purchase_id`.
    pub fn get_purchase(&self, purchase_id: &str) -> Option<PurchaseRecord> {
        self.lock_inner().state.purchases.get(purchase_id).cloned()
    }

    /// Look up a quote by `quote_id`.
    pub fn get_quote(&self, quote_id: &str) -> Option<StorageQuote> {
        self.lock_inner().state.quotes.get(quote_id).cloned()
    }

    /// Active unexpired quotes (useful for operator diagnostics/status).
    pub fn list_active_quotes(&self) -> Vec<StorageQuote> {
        let now = self.now_unix_secs();
        let inner = self.lock_inner();
        let open = inner.open_purchase_quote_ids();
        inner
            .state
            .quotes
            .values()
            .filter(|q| crate::manager::Inner::quote_holds_capacity(q, now, &open))
            .cloned()
            .collect()
    }

    /// Check whether a grant is still within its restore window (Active or Grace).
    pub fn grant_allows_restore(&self, grant_id: &str) -> bool {
        let now = self.now_unix_secs();
        let inner = self.lock_inner();
        inner
            .state
            .grants
            .get(grant_id)
            .is_some_and(|g| matches!(g.state_at(now), GrantState::Active | GrantState::Grace))
    }
}
