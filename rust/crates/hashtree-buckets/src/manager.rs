use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use rand::RngCore;

use crate::journal::{BucketState, FileBucketJournal, JournalEntry};
use crate::model::{
    BucketConfig, BucketRole, BucketStatus, Grant, GrantSource, GrantState, GrantStatus,
    PhysicalStoreConfig, PurchaseState, ReadAudience, ReadEndpoint, RestoreTerms, StorageQuote,
    DEFAULT_STORE_ID,
};
use crate::reservation::{InFlightReservations, UploadReservation};
use crate::{BucketError, Clock, Result, SystemClock};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalStoreCapacity {
    pub store_id: String,
    pub capacity_bytes: u64,
    pub reserved_non_hosted_bytes: u64,
    pub max_hosted_capacity_bytes: Option<u64>,
    pub allocated_grant_bytes: u64,
    pub quoted_reserved_bytes: u64,
    pub available_sellable_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimCommitReport {
    pub grant_id: String,
    pub bucket: String,
    pub store_id: String,
    pub newly_claimed: bool,
    pub logical_used_bytes: u64,
    pub quota_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseOutcome {
    pub released_grants: Vec<String>,
    pub owner_still_holds_claim: bool,
    pub remaining_claims_on_hash: usize,
    pub store_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpirySweepReport {
    pub expired_grant_ids: Vec<String>,
    /// `(owner_pubkey, hash)` pairs where `owner_pubkey` no longer has any
    /// active/grace grant claiming `hash`.
    pub released_owner_hashes: Vec<([u8; 32], [u8; 32])>,
    /// `(store_id, hash)` pairs whose grant claim count dropped to zero.
    pub unclaimed_hashes: Vec<(String, [u8; 32])>,
    pub expired_quote_ids: Vec<String>,
}

pub(crate) struct Inner {
    pub(crate) journal: FileBucketJournal,
    pub(crate) state: BucketState,
    pub(crate) stores: BTreeMap<String, PhysicalStoreConfig>,
    pub(crate) buckets: BTreeMap<String, BucketConfig>,
}

impl Inner {
    pub(crate) fn append_and_apply(&mut self, entries: Vec<JournalEntry>) -> Result<()> {
        let mut next = self.state.clone();
        for entry in &entries {
            next.apply(entry.clone());
        }
        self.journal.append(&entries, &next)?;
        self.state = next;
        Ok(())
    }

    pub(crate) fn open_purchase_quote_ids(&self) -> HashSet<String> {
        self.state
            .purchases
            .values()
            .filter(|record| {
                matches!(
                    record.status,
                    PurchaseState::PendingSettlement { .. } | PurchaseState::Redeemed { .. }
                )
            })
            .map(|record| record.quote_id.clone())
            .collect()
    }

    pub(crate) fn quote_holds_capacity(
        quote: &StorageQuote,
        now: u64,
        open_purchase_quotes: &HashSet<String>,
    ) -> bool {
        now < quote.valid_until || open_purchase_quotes.contains(&quote.quote_id)
    }

    pub(crate) fn store_capacity(&self, store_id: &str, now: u64) -> Result<PhysicalStoreCapacity> {
        let store = self
            .stores
            .get(store_id)
            .ok_or_else(|| BucketError::StoreNotFound(store_id.to_string()))?;
        let allocated_grant_bytes = self
            .state
            .grants
            .values()
            .filter(|grant| grant.store_id == store_id && grant.holds_capacity())
            .fold(0u64, |acc, grant| acc.saturating_add(grant.quota_bytes));
        let open_purchase_quotes = self.open_purchase_quote_ids();
        let quoted_reserved_bytes = self
            .state
            .quotes
            .values()
            .filter(|quote| {
                quote.store_id == store_id
                    && Self::quote_holds_capacity(quote, now, &open_purchase_quotes)
            })
            .fold(0u64, |acc, quote| {
                acc.saturating_add(quote.reserved_capacity_bytes)
            });
        let max_hosted_capacity_bytes = store.max_hosted_capacity_bytes();
        let available_sellable_bytes = max_hosted_capacity_bytes.map(|max| {
            max.saturating_sub(allocated_grant_bytes)
                .saturating_sub(quoted_reserved_bytes)
        });
        Ok(PhysicalStoreCapacity {
            store_id: store.store_id.clone(),
            capacity_bytes: store.capacity_bytes,
            reserved_non_hosted_bytes: store.reserved_non_hosted_bytes,
            max_hosted_capacity_bytes,
            allocated_grant_bytes,
            quoted_reserved_bytes,
            available_sellable_bytes,
        })
    }

    pub(crate) fn check_bucket_capacity_headroom(
        &self,
        bucket_name: &str,
        incremental_bytes: u64,
        now: u64,
    ) -> Result<()> {
        let bucket = self
            .buckets
            .get(bucket_name)
            .ok_or_else(|| BucketError::BucketNotFound(bucket_name.to_string()))?;
        let store_cap = self.store_capacity(&bucket.store_id, now)?;
        if let Some(available) = store_cap.available_sellable_bytes {
            if incremental_bytes > available {
                return Err(BucketError::PhysicalCapacityExceeded {
                    required: incremental_bytes,
                    available,
                });
            }
        }
        if let Some(bucket_max) = bucket.max_size_bytes {
            let allocated_in_bucket = self
                .state
                .grants
                .values()
                .filter(|g| g.bucket == bucket_name && g.holds_capacity())
                .fold(0u64, |acc, g| acc.saturating_add(g.quota_bytes));
            let open_purchase_quotes = self.open_purchase_quote_ids();
            let quoted_in_bucket = self
                .state
                .quotes
                .values()
                .filter(|q| {
                    q.bucket == bucket_name
                        && Self::quote_holds_capacity(q, now, &open_purchase_quotes)
                })
                .fold(0u64, |acc, q| acc.saturating_add(q.reserved_capacity_bytes));
            let available = bucket_max
                .saturating_sub(allocated_in_bucket)
                .saturating_sub(quoted_in_bucket);
            if incremental_bytes > available {
                return Err(BucketError::PhysicalCapacityExceeded {
                    required: incremental_bytes,
                    available,
                });
            }
        }
        Ok(())
    }
}

/// Manages named logical storage buckets, physical store capacity reservations,
/// operator-issued and paid quota grants, concurrent upload reservations,
/// retention claims, read audience evaluation, and expiry sweeps.
pub struct BucketManager {
    pub(crate) inner: Mutex<Inner>,
    pub(crate) inflight: Arc<Mutex<InFlightReservations>>,
    pub(crate) inflight_purchases: Arc<Mutex<HashSet<String>>>,
    pub(crate) clock: Arc<dyn Clock>,
}

impl BucketManager {
    pub fn open(
        journal_dir: impl AsRef<Path>,
        stores: Vec<PhysicalStoreConfig>,
        buckets: Vec<BucketConfig>,
    ) -> Result<Self> {
        Self::open_with_clock(journal_dir, stores, buckets, Arc::new(SystemClock))
    }

    pub fn open_with_clock(
        journal_dir: impl AsRef<Path>,
        stores: Vec<PhysicalStoreConfig>,
        buckets: Vec<BucketConfig>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self> {
        let mut store_map = BTreeMap::new();
        if stores.is_empty() {
            store_map.insert(
                DEFAULT_STORE_ID.to_string(),
                PhysicalStoreConfig::new(DEFAULT_STORE_ID, 0),
            );
        } else {
            for store in stores {
                if store.store_id.trim().is_empty() {
                    return Err(BucketError::InvalidConfig(
                        "physical store_id must not be empty".into(),
                    ));
                }
                store_map.insert(store.store_id.clone(), store);
            }
        }

        let mut bucket_map = BTreeMap::new();
        let configured_buckets = if buckets.is_empty() {
            BucketConfig::default_buckets()
        } else {
            buckets
        };
        for bucket in configured_buckets {
            if bucket.name.trim().is_empty() {
                return Err(BucketError::InvalidConfig(
                    "bucket name must not be empty".into(),
                ));
            }
            if !store_map.contains_key(&bucket.store_id) {
                return Err(BucketError::InvalidConfig(format!(
                    "bucket '{}' references unknown physical store '{}'",
                    bucket.name, bucket.store_id
                )));
            }
            bucket_map.insert(bucket.name.clone(), bucket);
        }

        let (journal, state) = FileBucketJournal::open(journal_dir)?;

        Ok(Self {
            inner: Mutex::new(Inner {
                journal,
                state,
                stores: store_map,
                buckets: bucket_map,
            }),
            inflight: Arc::new(Mutex::new(InFlightReservations::default())),
            inflight_purchases: Arc::new(Mutex::new(HashSet::new())),
            clock,
        })
    }

    pub(crate) fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub(crate) fn lock_inflight(&self) -> MutexGuard<'_, InFlightReservations> {
        self.inflight
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn now_unix_secs(&self) -> u64 {
        self.clock.now_unix_secs()
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    pub fn store_capacity(&self, store_id: &str) -> Result<PhysicalStoreCapacity> {
        let now = self.now_unix_secs();
        self.lock_inner().store_capacity(store_id, now)
    }

    pub fn list_stores(&self) -> Vec<PhysicalStoreCapacity> {
        let now = self.now_unix_secs();
        let inner = self.lock_inner();
        inner
            .stores
            .keys()
            .filter_map(|id| inner.store_capacity(id, now).ok())
            .collect()
    }

    pub fn list_buckets(&self) -> Vec<BucketStatus> {
        let now = self.now_unix_secs();
        let inner = self.lock_inner();
        let inflight = self.lock_inflight();
        inner
            .buckets
            .values()
            .map(|bucket| {
                let mut active_grants = 0usize;
                let mut grace_grants = 0usize;
                let mut logical_used_bytes = 0u64;
                let mut logical_reserved_bytes = 0u64;
                let mut allocated_quota_bytes = 0u64;
                for grant in inner
                    .state
                    .grants
                    .values()
                    .filter(|g| g.bucket == bucket.name)
                {
                    match grant.state_at(now) {
                        GrantState::Active => active_grants += 1,
                        GrantState::Grace => grace_grants += 1,
                        _ => {}
                    }
                    if grant.holds_capacity() {
                        allocated_quota_bytes =
                            allocated_quota_bytes.saturating_add(grant.quota_bytes);
                        logical_used_bytes = logical_used_bytes.saturating_add(grant.used_bytes);
                        logical_reserved_bytes = logical_reserved_bytes
                            .saturating_add(inflight.reserved_for_grant(&grant.grant_id));
                    }
                }
                if bucket.role == BucketRole::Own {
                    for ((b, _), size) in &inner.state.private_blobs {
                        if b == &bucket.name {
                            logical_used_bytes = logical_used_bytes.saturating_add(*size);
                        }
                    }
                }
                BucketStatus {
                    name: bucket.name.clone(),
                    store_id: bucket.store_id.clone(),
                    role: bucket.role,
                    read_audience: bucket.read_audience,
                    require_encrypted: bucket.require_encrypted,
                    max_size_bytes: bucket.max_size_bytes,
                    active_grants,
                    grace_grants,
                    logical_used_bytes,
                    logical_reserved_bytes,
                    allocated_quota_bytes,
                    mirror_targets: bucket.mirror_targets.clone(),
                }
            })
            .collect()
    }

    pub fn get_bucket(&self, name: &str) -> Option<BucketConfig> {
        self.lock_inner().buckets.get(name).cloned()
    }

    /// Issue an operator-authorized logical quota grant on a `Hosted` bucket.
    #[allow(clippy::too_many_arguments)]
    pub fn issue_operator_grant(
        &self,
        grant_id: Option<String>,
        bucket_name: &str,
        owner_pubkey: [u8; 32],
        quota_bytes: u64,
        expires_at: Option<u64>,
        restore_terms: RestoreTerms,
        note: Option<String>,
    ) -> Result<Grant> {
        if quota_bytes == 0 {
            return Err(BucketError::InvalidConfig(
                "grant quota_bytes must be greater than zero".into(),
            ));
        }
        let now = self.now_unix_secs();
        let mut inner = self.lock_inner();
        let bucket = inner
            .buckets
            .get(bucket_name)
            .ok_or_else(|| BucketError::BucketNotFound(bucket_name.to_string()))?
            .clone();
        if bucket.role != BucketRole::Hosted {
            return Err(BucketError::InvalidConfig(format!(
                "bucket '{}' has role {:?}; grants require role hosted",
                bucket.name, bucket.role
            )));
        }
        let grant_id = grant_id.unwrap_or_else(|| random_id("op"));
        let incremental_bytes = inner
            .state
            .grants
            .get(&grant_id)
            .filter(|existing| existing.holds_capacity())
            .map_or(quota_bytes, |existing| {
                quota_bytes.saturating_sub(existing.quota_bytes)
            });
        inner.check_bucket_capacity_headroom(bucket_name, incremental_bytes, now)?;

        let grace_until = expires_at.map(|exp| exp.saturating_add(restore_terms.grace_secs));
        let grant = Grant {
            grant_id: grant_id.clone(),
            bucket: bucket.name,
            store_id: bucket.store_id,
            owner_pubkey,
            quota_bytes,
            issued_at: now,
            expires_at,
            grace_until,
            restore_terms,
            source: GrantSource::Operator { note },
            revoked: false,
            purged_at: None,
            used_bytes: 0,
            claim_count: 0,
        };
        inner.append_and_apply(vec![JournalEntry::GrantUpsert(grant)])?;
        Ok(inner
            .state
            .grants
            .get(&grant_id)
            .expect("grant just inserted")
            .clone())
    }

    /// Revoke a grant immediately. New uploads are denied immediately; existing
    /// claims are released on the next `sweep_expired` (or immediately if
    /// `purge_claims_now` is true).
    pub fn revoke_grant(&self, grant_id: &str) -> Result<Grant> {
        let mut inner = self.lock_inner();
        let mut grant = inner
            .state
            .grants
            .get(grant_id)
            .ok_or_else(|| BucketError::GrantNotFound(grant_id.to_string()))?
            .clone();
        grant.revoked = true;
        inner.append_and_apply(vec![JournalEntry::GrantUpsert(grant)])?;
        Ok(inner
            .state
            .grants
            .get(grant_id)
            .expect("grant exists")
            .clone())
    }

    /// List grants (optionally filtered by owner pubkey).
    pub fn list_grants(&self, owner_pubkey: Option<[u8; 32]>) -> Vec<GrantStatus> {
        let now = self.now_unix_secs();
        let inner = self.lock_inner();
        let inflight = self.lock_inflight();
        inner
            .state
            .grants
            .values()
            .filter(|g| owner_pubkey.is_none_or(|pk| g.owner_pubkey == pk))
            .map(|g| GrantStatus {
                grant_id: g.grant_id.clone(),
                bucket: g.bucket.clone(),
                store_id: g.store_id.clone(),
                owner_pubkey: hex::encode(g.owner_pubkey),
                state: g.state_at(now),
                quota_bytes: g.quota_bytes,
                used_bytes: g.used_bytes,
                reserved_bytes: inflight.reserved_for_grant(&g.grant_id),
                claim_count: g.claim_count,
                issued_at: g.issued_at,
                expires_at: g.expires_at,
                grace_until: g.effective_grace_until(),
                restore_terms: g.restore_terms.clone(),
                source: g.source.clone(),
            })
            .collect()
    }

    pub fn get_grant(&self, grant_id: &str) -> Option<GrantStatus> {
        let now = self.now_unix_secs();
        let inner = self.lock_inner();
        let inflight = self.lock_inflight();
        inner.state.grants.get(grant_id).map(|g| GrantStatus {
            grant_id: g.grant_id.clone(),
            bucket: g.bucket.clone(),
            store_id: g.store_id.clone(),
            owner_pubkey: hex::encode(g.owner_pubkey),
            state: g.state_at(now),
            quota_bytes: g.quota_bytes,
            used_bytes: g.used_bytes,
            reserved_bytes: inflight.reserved_for_grant(&g.grant_id),
            claim_count: g.claim_count,
            issued_at: g.issued_at,
            expires_at: g.expires_at,
            grace_until: g.effective_grace_until(),
            restore_terms: g.restore_terms.clone(),
            source: g.source.clone(),
        })
    }

    /// True if `owner_pubkey` has at least one currently active hosted grant.
    pub fn has_active_grant(&self, owner_pubkey: &[u8; 32]) -> bool {
        let now = self.now_unix_secs();
        let inner = self.lock_inner();
        inner
            .state
            .grants
            .values()
            .any(|g| &g.owner_pubkey == owner_pubkey && g.state_at(now) == GrantState::Active)
    }

    /// True if `owner_pubkey` has any known grant (active, grace, or expired).
    pub fn has_any_grant(&self, owner_pubkey: &[u8; 32]) -> bool {
        let inner = self.lock_inner();
        inner
            .state
            .grants
            .values()
            .any(|g| &g.owner_pubkey == owner_pubkey && g.purged_at.is_none())
    }

    /// Reserve logical quota for one upload before admitting/writing bytes.
    ///
    /// - Retries of an already-claimed `(grant_id, hash)` reserve zero bytes.
    /// - Parallel uploads of distinct hashes reserve their full logical size
    ///   atomically so concurrent callers cannot race past `quota_bytes`.
    pub fn reserve_upload(
        &self,
        owner_pubkey: [u8; 32],
        hash: [u8; 32],
        size_bytes: u64,
        preferred_bucket: Option<&str>,
        is_encrypted_payload: bool,
    ) -> Result<UploadReservation> {
        let now = self.now_unix_secs();
        let inner = self.lock_inner();
        let mut inflight = self.lock_inflight();

        let owner_grants: Vec<&Grant> = inner
            .state
            .grants
            .values()
            .filter(|g| {
                g.owner_pubkey == owner_pubkey
                    && preferred_bucket.is_none_or(|b| g.bucket == b)
            })
            .collect();

        if owner_grants.is_empty() {
            return Err(BucketError::NoActiveGrant);
        }

        // 1. Prefer an active grant that already holds a claim (0-byte retry)
        //    or already has an active in-flight reservation for this exact hash.
        for grant in &owner_grants {
            if grant.state_at(now) != GrantState::Active {
                continue;
            }
            let already_claimed = inner
                .state
                .claims
                .contains_key(&(grant.grant_id.clone(), hash));
            let already_inflight = inflight.is_reserved(&grant.grant_id, &hash);
            if already_claimed || already_inflight {
                if let Some(bucket) = inner.buckets.get(&grant.bucket) {
                    if bucket.require_encrypted && !is_encrypted_payload {
                        return Err(BucketError::EncryptionRequired);
                    }
                }
                if already_claimed {
                    return Ok(UploadReservation {
                        grant_id: grant.grant_id.clone(),
                        bucket: grant.bucket.clone(),
                        store_id: grant.store_id.clone(),
                        owner_pubkey,
                        hash,
                        size_bytes,
                        already_claimed: true,
                        holds_inflight: false,
                        inflight: Arc::clone(&self.inflight),
                    });
                }
                inflight.add(&grant.grant_id, hash, size_bytes);
                return Ok(UploadReservation {
                    grant_id: grant.grant_id.clone(),
                    bucket: grant.bucket.clone(),
                    store_id: grant.store_id.clone(),
                    owner_pubkey,
                    hash,
                    size_bytes,
                    already_claimed: false,
                    holds_inflight: true,
                    inflight: Arc::clone(&self.inflight),
                });
            }
        }

        // 2. Find an active grant with sufficient remaining logical quota.
        let mut saw_active = false;
        let mut saw_grace = false;
        let mut saw_expired = false;
        let mut encryption_blocked = false;
        let mut best_quota_err: Option<(u64, u64)> = None;

        for grant in &owner_grants {
            match grant.state_at(now) {
                GrantState::Active => {
                    saw_active = true;
                    if let Some(bucket) = inner.buckets.get(&grant.bucket) {
                        if bucket.require_encrypted && !is_encrypted_payload {
                            encryption_blocked = true;
                            continue;
                        }
                    }
                    let reserved = inflight.reserved_for_grant(&grant.grant_id);
                    let required = grant
                        .used_bytes
                        .saturating_add(reserved)
                        .saturating_add(size_bytes);
                    if required <= grant.quota_bytes {
                        inflight.add(&grant.grant_id, hash, size_bytes);
                        return Ok(UploadReservation {
                            grant_id: grant.grant_id.clone(),
                            bucket: grant.bucket.clone(),
                            store_id: grant.store_id.clone(),
                            owner_pubkey,
                            hash,
                            size_bytes,
                            already_claimed: false,
                            holds_inflight: true,
                            inflight: Arc::clone(&self.inflight),
                        });
                    }
                    best_quota_err = Some((required, grant.quota_bytes));
                }
                GrantState::Grace => saw_grace = true,
                GrantState::Expired => saw_expired = true,
                GrantState::Revoked | GrantState::Purged => {}
            }
        }

        if let Some((required, quota)) = best_quota_err {
            return Err(BucketError::QuotaExceeded { required, quota });
        }
        if encryption_blocked && saw_active {
            return Err(BucketError::EncryptionRequired);
        }
        if saw_grace {
            return Err(BucketError::GrantInGrace);
        }
        if saw_expired {
            return Err(BucketError::GrantExpired);
        }
        Err(BucketError::NoActiveGrant)
    }

    /// Atomically reserve logical quota for a batch of uploads into one active grant.
    pub fn reserve_upload_batch(
        &self,
        owner_pubkey: [u8; 32],
        items: &[([u8; 32], u64)],
        preferred_bucket: Option<&str>,
        all_encrypted: bool,
    ) -> Result<Vec<UploadReservation>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let now = self.now_unix_secs();
        let inner = self.lock_inner();
        let mut inflight = self.lock_inflight();

        let owner_grants: Vec<&Grant> = inner
            .state
            .grants
            .values()
            .filter(|g| {
                g.owner_pubkey == owner_pubkey
                    && preferred_bucket.is_none_or(|b| g.bucket == b)
            })
            .collect();

        if owner_grants.is_empty() {
            return Err(BucketError::NoActiveGrant);
        }

        let mut saw_grace = false;
        let mut saw_expired = false;
        let mut encryption_blocked = false;
        let mut best_quota_err: Option<(u64, u64)> = None;

        for grant in &owner_grants {
            match grant.state_at(now) {
                GrantState::Active => {
                    if let Some(bucket) = inner.buckets.get(&grant.bucket) {
                        if bucket.require_encrypted && !all_encrypted {
                            encryption_blocked = true;
                            continue;
                        }
                    }
                    let mut seen_new = HashSet::new();
                    let mut incremental = 0u64;
                    for &(hash, size) in items {
                        if inner
                            .state
                            .claims
                            .contains_key(&(grant.grant_id.clone(), hash))
                            || inflight.is_reserved(&grant.grant_id, &hash)
                        {
                            continue;
                        }
                        if seen_new.insert(hash) {
                            incremental = incremental.saturating_add(size);
                        }
                    }
                    let reserved = inflight.reserved_for_grant(&grant.grant_id);
                    let required = grant
                        .used_bytes
                        .saturating_add(reserved)
                        .saturating_add(incremental);
                    if required <= grant.quota_bytes {
                        let mut out = Vec::with_capacity(items.len());
                        for &(hash, size_bytes) in items {
                            let already_claimed = inner
                                .state
                                .claims
                                .contains_key(&(grant.grant_id.clone(), hash));
                            if already_claimed {
                                out.push(UploadReservation {
                                    grant_id: grant.grant_id.clone(),
                                    bucket: grant.bucket.clone(),
                                    store_id: grant.store_id.clone(),
                                    owner_pubkey,
                                    hash,
                                    size_bytes,
                                    already_claimed: true,
                                    holds_inflight: false,
                                    inflight: Arc::clone(&self.inflight),
                                });
                            } else {
                                inflight.add(&grant.grant_id, hash, size_bytes);
                                out.push(UploadReservation {
                                    grant_id: grant.grant_id.clone(),
                                    bucket: grant.bucket.clone(),
                                    store_id: grant.store_id.clone(),
                                    owner_pubkey,
                                    hash,
                                    size_bytes,
                                    already_claimed: false,
                                    holds_inflight: true,
                                    inflight: Arc::clone(&self.inflight),
                                });
                            }
                        }
                        return Ok(out);
                    }
                    best_quota_err = Some((required, grant.quota_bytes));
                }
                GrantState::Grace => saw_grace = true,
                GrantState::Expired => saw_expired = true,
                GrantState::Revoked | GrantState::Purged => {}
            }
        }

        if let Some((required, quota)) = best_quota_err {
            return Err(BucketError::QuotaExceeded { required, quota });
        }
        if encryption_blocked {
            return Err(BucketError::EncryptionRequired);
        }
        if saw_grace {
            return Err(BucketError::GrantInGrace);
        }
        if saw_expired {
            return Err(BucketError::GrantExpired);
        }
        Err(BucketError::NoActiveGrant)
    }

    /// Durably commit an admitted upload reservation as a retention claim.
    pub fn commit_upload(&self, mut reservation: UploadReservation) -> Result<ClaimCommitReport> {
        let now = self.now_unix_secs();
        let mut inner = self.lock_inner();
        let grant = inner
            .state
            .grants
            .get(&reservation.grant_id)
            .ok_or_else(|| BucketError::GrantNotFound(reservation.grant_id.clone()))?
            .clone();
        if grant.revoked || grant.purged_at.is_some() {
            return Err(BucketError::GrantExpired);
        }

        let key = (reservation.grant_id.clone(), reservation.hash);
        let newly_claimed = if inner.state.claims.contains_key(&key) {
            false
        } else {
            let required = grant.used_bytes.saturating_add(reservation.size_bytes);
            if required > grant.quota_bytes {
                return Err(BucketError::QuotaExceeded {
                    required,
                    quota: grant.quota_bytes,
                });
            }
            inner.append_and_apply(vec![JournalEntry::ClaimAdd {
                grant_id: reservation.grant_id.clone(),
                owner_pubkey: reservation.owner_pubkey,
                hash: reservation.hash,
                size_bytes: reservation.size_bytes,
                claimed_at: now,
            }])?;
            true
        };

        let updated = inner
            .state
            .grants
            .get(&reservation.grant_id)
            .expect("grant exists");
        let report = ClaimCommitReport {
            grant_id: updated.grant_id.clone(),
            bucket: updated.bucket.clone(),
            store_id: updated.store_id.clone(),
            newly_claimed,
            logical_used_bytes: updated.used_bytes,
            quota_bytes: updated.quota_bytes,
        };
        reservation.disarm();
        Ok(report)
    }

    /// Durably commit a batch of upload reservations in a single journal sync.
    pub fn commit_upload_batch(
        &self,
        mut reservations: Vec<UploadReservation>,
    ) -> Result<Vec<ClaimCommitReport>> {
        if reservations.is_empty() {
            return Ok(Vec::new());
        }
        let now = self.now_unix_secs();
        let mut inner = self.lock_inner();
        let mut entries = Vec::new();
        let mut planned_new: HashSet<(String, [u8; 32])> = HashSet::new();
        let mut planned_bytes_by_grant: BTreeMap<String, u64> = BTreeMap::new();

        for res in &reservations {
            let grant = inner
                .state
                .grants
                .get(&res.grant_id)
                .ok_or_else(|| BucketError::GrantNotFound(res.grant_id.clone()))?;
            if grant.revoked || grant.purged_at.is_some() {
                return Err(BucketError::GrantExpired);
            }
            let key = (res.grant_id.clone(), res.hash);
            if inner.state.claims.contains_key(&key) || !planned_new.insert(key) {
                continue;
            }
            let add_total = planned_bytes_by_grant
                .entry(res.grant_id.clone())
                .or_insert(0);
            *add_total = add_total.saturating_add(res.size_bytes);
            let required = grant.used_bytes.saturating_add(*add_total);
            if required > grant.quota_bytes {
                return Err(BucketError::QuotaExceeded {
                    required,
                    quota: grant.quota_bytes,
                });
            }
            entries.push(JournalEntry::ClaimAdd {
                grant_id: res.grant_id.clone(),
                owner_pubkey: res.owner_pubkey,
                hash: res.hash,
                size_bytes: res.size_bytes,
                claimed_at: now,
            });
        }

        if !entries.is_empty() {
            inner.append_and_apply(entries)?;
        }

        let mut reports = Vec::with_capacity(reservations.len());
        for res in &mut reservations {
            let updated = inner
                .state
                .grants
                .get(&res.grant_id)
                .expect("grant exists");
            let newly_claimed = planned_new.contains(&(res.grant_id.clone(), res.hash));
            reports.push(ClaimCommitReport {
                grant_id: updated.grant_id.clone(),
                bucket: updated.bucket.clone(),
                store_id: updated.store_id.clone(),
                newly_claimed,
                logical_used_bytes: updated.used_bytes,
                quota_bytes: updated.quota_bytes,
            });
            res.disarm();
        }
        Ok(reports)
    }

    /// Release an uploader's retention claim(s) for `hash` (e.g. Blossom DELETE).
    /// Other uploaders' grants holding the same hash are strictly preserved.
    pub fn release_owner_claim(
        &self,
        owner_pubkey: [u8; 32],
        hash: [u8; 32],
        grant_id: Option<&str>,
    ) -> Result<ReleaseOutcome> {
        let mut inner = self.lock_inner();
        let matching: Vec<String> = inner
            .state
            .claims_by_owner_hash
            .get(&(owner_pubkey, hash))
            .map(|set| {
                set.iter()
                    .filter(|gid| grant_id.is_none_or(|target| gid.as_str() == target))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        if matching.is_empty() {
            let remaining = inner
                .state
                .claims_by_hash
                .get(&hash)
                .map_or(0, HashSet::len);
            let owner_still = inner
                .state
                .claims_by_owner_hash
                .contains_key(&(owner_pubkey, hash));
            return Ok(ReleaseOutcome {
                released_grants: Vec::new(),
                owner_still_holds_claim: owner_still,
                remaining_claims_on_hash: remaining,
                store_ids: Vec::new(),
            });
        }

        let mut store_ids = HashSet::new();
        let mut entries = Vec::with_capacity(matching.len());
        for gid in &matching {
            if let Some(grant) = inner.state.grants.get(gid) {
                store_ids.insert(grant.store_id.clone());
            }
            entries.push(JournalEntry::ClaimRemove {
                grant_id: gid.clone(),
                hash,
            });
        }
        inner.append_and_apply(entries)?;

        let remaining = inner
            .state
            .claims_by_hash
            .get(&hash)
            .map_or(0, HashSet::len);
        let owner_still = inner
            .state
            .claims_by_owner_hash
            .contains_key(&(owner_pubkey, hash));
        Ok(ReleaseOutcome {
            released_grants: matching,
            owner_still_holds_claim: owner_still,
            remaining_claims_on_hash: remaining,
            store_ids: store_ids.into_iter().collect(),
        })
    }

    /// Sweep all grants whose restore grace window has elapsed (or that were
    /// revoked) and release ONLY those grants' claims.
    ///
    /// Grants still in `Active` or `Grace` are never purged.
    pub fn sweep_expired(&self) -> Result<ExpirySweepReport> {
        let now = self.now_unix_secs();
        let mut inner = self.lock_inner();
        let mut report = ExpirySweepReport::default();

        let to_purge: Vec<String> = inner
            .state
            .grants
            .values()
            .filter(|grant| {
                grant.purged_at.is_none()
                    && matches!(
                        grant.state_at(now),
                        GrantState::Expired | GrantState::Revoked
                    )
            })
            .map(|grant| grant.grant_id.clone())
            .collect();

        let open_purchase_quotes = inner.open_purchase_quote_ids();
        let expired_quotes: Vec<String> = inner
            .state
            .quotes
            .values()
            .filter(|q| !Inner::quote_holds_capacity(q, now, &open_purchase_quotes))
            .map(|q| q.quote_id.clone())
            .collect();

        if to_purge.is_empty() && expired_quotes.is_empty() {
            return Ok(report);
        }

        let mut touched_owner_hashes: HashSet<([u8; 32], [u8; 32])> = HashSet::new();
        let mut touched_store_hashes: HashSet<(String, [u8; 32])> = HashSet::new();
        let mut entries = Vec::with_capacity(to_purge.len() + expired_quotes.len());

        for gid in &to_purge {
            if let Some(grant) = inner.state.grants.get(gid) {
                let owner = grant.owner_pubkey;
                let store_id = grant.store_id.clone();
                if let Some(hashes) = inner.state.hashes_by_grant.get(gid) {
                    for &hash in hashes {
                        touched_owner_hashes.insert((owner, hash));
                        touched_store_hashes.insert((store_id.clone(), hash));
                    }
                }
            }
            entries.push(JournalEntry::GrantPurgeClaims {
                grant_id: gid.clone(),
                purged_at: now,
            });
        }
        for qid in &expired_quotes {
            entries.push(JournalEntry::QuoteExpire {
                quote_id: qid.clone(),
            });
        }

        inner.append_and_apply(entries)?;

        report.expired_grant_ids = to_purge;
        report.expired_quote_ids = expired_quotes;
        for (owner, hash) in touched_owner_hashes {
            if !inner.state.claims_by_owner_hash.contains_key(&(owner, hash)) {
                report.released_owner_hashes.push((owner, hash));
            }
        }
        for (store_id, hash) in touched_store_hashes {
            if !inner.state.claims_by_hash.contains_key(&hash)
                && !inner.state.private_buckets_by_hash.contains_key(&hash)
            {
                report.unclaimed_hashes.push((store_id, hash));
            }
        }
        Ok(report)
    }

    /// Record a blob placed into a local/private (`Own`) bucket so read-audience
    /// checks can enforce least-privilege routing without duplicating bytes.
    pub fn record_private_blob(
        &self,
        bucket_name: &str,
        hash: [u8; 32],
        size_bytes: u64,
    ) -> Result<()> {
        let mut inner = self.lock_inner();
        let Some(bucket) = inner.buckets.get(bucket_name) else {
            return Err(BucketError::BucketNotFound(bucket_name.to_string()));
        };
        if bucket.role != BucketRole::Own {
            return Err(BucketError::InvalidConfig(format!(
                "bucket '{}' is not an own/private bucket",
                bucket_name
            )));
        }
        if inner
            .state
            .private_blobs
            .contains_key(&(bucket_name.to_string(), hash))
        {
            return Ok(());
        }
        inner.append_and_apply(vec![JournalEntry::PrivateBlobAdd {
            bucket: bucket_name.to_string(),
            hash,
            size_bytes,
        }])
    }

    pub fn remove_private_blob(&self, bucket_name: &str, hash: [u8; 32]) -> Result<()> {
        let mut inner = self.lock_inner();
        if !inner
            .state
            .private_blobs
            .contains_key(&(bucket_name.to_string(), hash))
        {
            return Ok(());
        }
        inner.append_and_apply(vec![JournalEntry::PrivateBlobRemove {
            bucket: bucket_name.to_string(),
            hash,
        }])
    }

    pub fn has_any_claim(&self, hash: &[u8; 32]) -> bool {
        let inner = self.lock_inner();
        inner.state.claims_by_hash.contains_key(hash)
            || inner.state.private_buckets_by_hash.contains_key(hash)
    }

    pub fn has_owner_claim(&self, owner_pubkey: &[u8; 32], hash: &[u8; 32]) -> bool {
        let inner = self.lock_inner();
        inner
            .state
            .claims_by_owner_hash
            .contains_key(&(*owner_pubkey, *hash))
    }

    pub fn claim_count_for_hash(&self, hash: &[u8; 32]) -> usize {
        let inner = self.lock_inner();
        inner
            .state
            .claims_by_hash
            .get(hash)
            .map_or(0, HashSet::len)
    }

    /// Least-privilege read audience check.
    ///
    /// - Local owner reads are always permitted.
    /// - Blobs with no bucket claims (legacy existing data in place) remain
    ///   readable under existing endpoint policy.
    /// - Blobs claimed only by `Private` buckets are NEVER served on public
    ///   HTTP/Blossom, FIPS mesh, or paid-retrieval endpoints.
    /// - Blobs claimed by `OwnerOnly` hosted buckets are served only to the
    ///   authenticated owner holding an Active or Grace claim (unless another
    ///   `Public` bucket also holds a claim on the same ciphertext hash).
    pub fn allows_read(
        &self,
        hash: &[u8; 32],
        caller_pubkey: Option<[u8; 32]>,
        endpoint: ReadEndpoint,
    ) -> bool {
        if endpoint == ReadEndpoint::LocalOwner {
            return true;
        }
        let now = self.now_unix_secs();
        let inner = self.lock_inner();

        let grant_ids = inner.state.claims_by_hash.get(hash);
        let private_buckets = inner.state.private_buckets_by_hash.get(hash);

        // Legacy unbucketed blob: preserve existing in-place behavior.
        if grant_ids.is_none() && private_buckets.is_none() {
            return true;
        }

        if let Some(grant_ids) = grant_ids {
            for gid in grant_ids {
                let Some(grant) = inner.state.grants.get(gid) else {
                    continue;
                };
                if !matches!(grant.state_at(now), GrantState::Active | GrantState::Grace) {
                    continue;
                }
                let Some(bucket) = inner.buckets.get(&grant.bucket) else {
                    continue;
                };
                match bucket.read_audience {
                    ReadAudience::Public => return true,
                    ReadAudience::AuthenticatedOwners => {
                        if let Some(caller) = caller_pubkey {
                            let caller_has_bucket_grant =
                                inner.state.grants.values().any(|g| {
                                    g.bucket == bucket.name
                                        && g.owner_pubkey == caller
                                        && matches!(
                                            g.state_at(now),
                                            GrantState::Active | GrantState::Grace
                                        )
                                });
                            if caller_has_bucket_grant {
                                return true;
                            }
                        }
                    }
                    ReadAudience::OwnerOnly => {
                        if caller_pubkey == Some(grant.owner_pubkey) {
                            return true;
                        }
                    }
                    ReadAudience::Private => {}
                }
            }
        }

        if let Some(buckets) = private_buckets {
            for bname in buckets {
                if let Some(bucket) = inner.buckets.get(bname) {
                    if bucket.read_audience == ReadAudience::Public {
                        return true;
                    }
                }
            }
        }

        false
    }
}

pub(crate) fn random_id(prefix: &str) -> String {
    let mut bytes = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    format!("{prefix}-{}", hex::encode(bytes))
}
