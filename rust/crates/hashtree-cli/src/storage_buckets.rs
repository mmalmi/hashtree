//! Node wiring for reusable named logical storage allocations ("buckets"),
//! operator-issued and paid storage grants, expiry sweeps, and least-privilege
//! read audience scoping above [`HashtreeStore`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use hashtree_buckets::{
    BucketConfig, BucketManager, Clock, ExpirySweepReport, PhysicalStoreConfig, ReadEndpoint,
    SystemClock, DEFAULT_STORE_ID,
};
use hashtree_core::{BlobReply, BlobRequest, BlobRoute, Hash, StoreError};
use nostr::nips::nip19::FromBech32;
use serde_json::{json, Value};

use crate::blob_cache::BlobCache;
use crate::config::StorageConfig;
use crate::storage::HashtreeStore;

pub const BUCKETS_DIR_NAME: &str = "buckets";

pub fn buckets_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(BUCKETS_DIR_NAME)
}

/// Build the configured physical store list and logical bucket list, preserving
/// the existing default store in place when no explicit buckets are configured.
pub fn resolve_stores_and_buckets(
    storage: &StorageConfig,
) -> (Vec<PhysicalStoreConfig>, Vec<BucketConfig>) {
    let default_capacity_bytes = storage.max_size_gb.saturating_mul(1024 * 1024 * 1024);
    let default_reserved_non_hosted = storage
        .reserved_non_hosted_gb
        .saturating_mul(1024 * 1024 * 1024);

    let mut stores = storage.stores.clone();
    if !stores.iter().any(|s| s.store_id == DEFAULT_STORE_ID) {
        stores.insert(
            0,
            PhysicalStoreConfig {
                store_id: DEFAULT_STORE_ID.to_string(),
                capacity_bytes: default_capacity_bytes,
                reserved_non_hosted_bytes: default_reserved_non_hosted,
            },
        );
    }

    let buckets = if storage.buckets.is_empty() {
        BucketConfig::default_buckets()
    } else {
        storage.buckets.clone()
    };

    (stores, buckets)
}

pub fn open_bucket_manager(data_dir: &Path, storage: &StorageConfig) -> Result<BucketManager> {
    open_bucket_manager_with_clock(data_dir, storage, Arc::new(SystemClock))
}

pub fn open_bucket_manager_with_clock(
    data_dir: &Path,
    storage: &StorageConfig,
    clock: Arc<dyn Clock>,
) -> Result<BucketManager> {
    let (stores, buckets) = resolve_stores_and_buckets(storage);
    BucketManager::open_with_clock(buckets_dir(data_dir), stores, buckets, clock)
        .context("Failed to open storage bucket manager")
}

/// Sweep expired grants (past their restore grace window), release Blossom owner
/// claims for those expired grants, and delete physical blobs ONLY when no other
/// grant, owner, local pin, or indexed tree protects them.
pub fn run_bucket_expiry_sweep(
    buckets: &BucketManager,
    store: &HashtreeStore,
) -> Result<ExpirySweepReport> {
    run_bucket_expiry_sweep_with_cache(buckets, store, None)
}

pub(crate) fn run_bucket_expiry_sweep_with_cache(
    buckets: &BucketManager,
    store: &HashtreeStore,
    blob_cache: Option<&BlobCache>,
) -> Result<ExpirySweepReport> {
    run_bucket_expiry_sweep_preserving(buckets, store, blob_cache, None)
}

pub(crate) fn run_bucket_expiry_sweep_preserving(
    buckets: &BucketManager,
    store: &HashtreeStore,
    blob_cache: Option<&BlobCache>,
    social_plaintext_bucket: Option<&crate::social_plaintext_bucket::SocialPlaintextBucket>,
) -> Result<ExpirySweepReport> {
    let report = buckets
        .sweep_expired()
        .context("Failed to sweep expired storage grants")?;

    for &(owner_pubkey, hash) in &report.released_owner_hashes {
        // Double-check whether another active/grace grant, private bucket, or
        // social-plaintext bucket still retains this hash before allowing
        // physical deletion.
        let keep_bytes = buckets.has_any_claim(&hash)
            || social_plaintext_bucket.is_some_and(|b| b.has_any_claim(&hash));
        let deleted = store.delete_blossom_blob_preserving(&hash, &owner_pubkey, keep_bytes)?;
        if deleted {
            if let Some(cache) = blob_cache {
                cache.remove(&hex::encode(hash));
            }
        }
    }

    Ok(report)
}

/// Parse either an `npub1...` bech32 string or 64-char hex pubkey into `[u8; 32]`.
pub fn parse_pubkey_32(raw: &str) -> Result<[u8; 32]> {
    let trimmed = raw.trim();
    if trimmed.starts_with("npub1") {
        let pk = nostr::PublicKey::from_bech32(trimmed)
            .with_context(|| format!("Invalid npub: {trimmed}"))?;
        return Ok(pk.to_bytes());
    }
    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        let bytes = hex::decode(trimmed).context("Invalid hex pubkey")?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("Pubkey must be 32 bytes"))?;
        return Ok(arr);
    }
    bail!("Expected npub1... or 64-character hex pubkey, got: {trimmed}")
}

/// JSON summary exposed by `/api/status` and `htree storage buckets`.
pub fn buckets_status_json(buckets: &BucketManager) -> Value {
    let stores = buckets.list_stores();
    let bucket_list = buckets.list_buckets();
    let grants = buckets.list_grants(None);
    json!({
        "stores": stores.into_iter().map(|s| json!({
            "store_id": s.store_id,
            "capacity_bytes": s.capacity_bytes,
            "reserved_non_hosted_bytes": s.reserved_non_hosted_bytes,
            "max_hosted_capacity_bytes": s.max_hosted_capacity_bytes,
            "allocated_grant_bytes": s.allocated_grant_bytes,
            "quoted_reserved_bytes": s.quoted_reserved_bytes,
            "available_sellable_bytes": s.available_sellable_bytes,
        })).collect::<Vec<_>>(),
        "buckets": bucket_list,
        "grants": grants,
    })
}

/// Least-privilege `BlobRoute` wrapper enforcing bucket read-audience policy
/// before reading or quoting any local blob on an external endpoint.
pub struct BucketScopedRoute {
    inner: Arc<dyn BlobRoute>,
    buckets: Arc<BucketManager>,
    endpoint: ReadEndpoint,
    caller_pubkey: Option<[u8; 32]>,
}

impl BucketScopedRoute {
    pub fn new(
        inner: Arc<dyn BlobRoute>,
        buckets: Arc<BucketManager>,
        endpoint: ReadEndpoint,
        caller_pubkey: Option<[u8; 32]>,
    ) -> Self {
        Self {
            inner,
            buckets,
            endpoint,
            caller_pubkey,
        }
    }

    pub fn allows(&self, hash: &Hash) -> bool {
        self.buckets
            .allows_read(hash, self.caller_pubkey, self.endpoint)
    }
}

#[async_trait]
impl BlobRoute for BucketScopedRoute {
    async fn route(&self, request: BlobRequest) -> std::result::Result<BlobReply, StoreError> {
        if !self.allows(&request.hash) {
            return Ok(BlobReply::NoResult);
        }
        self.inner.route(request).await
    }
}
