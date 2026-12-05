use serde::{Deserialize, Serialize};

pub const DEFAULT_STORE_ID: &str = "default";
pub const DEFAULT_BUCKET_CACHE: &str = "cache";
pub const DEFAULT_BUCKET_OWN: &str = "own";
pub const DEFAULT_BUCKET_HOSTED: &str = "hosted";

/// Backing physical store identity and capacity ceiling.
///
/// Multiple logical buckets may reference the same `store_id` and share one
/// physical CAS (including `PoolStore`, `LmdbBlobStore`, or `FsBlobStore`),
/// deduplicating identical verified ciphertext on disk while keeping logical
/// quotas, retention claims, and read audiences distinct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalStoreConfig {
    pub store_id: String,
    /// Total physical byte budget for this store. Zero means unbounded.
    #[serde(default)]
    pub capacity_bytes: u64,
    /// Headroom reserved for non-hosted buckets (`own` / `cache`) so hosted
    /// quota sales never starve local data.
    #[serde(default)]
    pub reserved_non_hosted_bytes: u64,
}

impl PhysicalStoreConfig {
    pub fn new(store_id: impl Into<String>, capacity_bytes: u64) -> Self {
        Self {
            store_id: store_id.into(),
            capacity_bytes,
            reserved_non_hosted_bytes: 0,
        }
    }

    pub fn with_reserved_non_hosted(mut self, bytes: u64) -> Self {
        self.reserved_non_hosted_bytes = bytes;
        self
    }

    /// Sellable/grantable logical capacity on this physical store.
    /// `None` indicates unbounded capacity (`capacity_bytes == 0`).
    pub fn max_hosted_capacity_bytes(&self) -> Option<u64> {
        if self.capacity_bytes == 0 {
            None
        } else {
            Some(
                self.capacity_bytes
                    .saturating_sub(self.reserved_non_hosted_bytes),
            )
        }
    }
}

/// Core v1 bucket roles. Broad general-purpose policy DSLs remain explicitly
/// deferred beyond v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BucketRole {
    /// Disposable cache; evictable under storage pressure.
    Cache,
    /// Local owner durable storage (pins / local trees / operator data).
    Own,
    /// Operator-issued or paid fixed-term quota grants for uploaders.
    Hosted,
}

/// Endpoint read policy, kept strictly separate from retention claims and
/// ingest authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReadAudience {
    /// Readable by anyone knowing the content hash.
    Public,
    /// Readable by authenticated callers holding an active or grace grant claim.
    AuthenticatedOwners,
    /// Readable only by the authenticated owner whose active/grace grant holds the hash.
    OwnerOnly,
    /// Local owner only; never served over public HTTP/Blossom, FIPS mesh, or paid-blob.
    Private,
}

/// Serving surface making a read decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadEndpoint {
    PublicHttp,
    Blossom,
    PaidRetrieval,
    FipsMesh,
    LocalOwner,
}

/// Compatible independent mirror/backup destination. Each mirror keeps its own
/// physical copy independent of the local physical store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum MirrorTarget {
    Fs {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Blossom {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

/// Named logical storage allocation pointing at a physical store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketConfig {
    pub name: String,
    #[serde(default = "default_store_id")]
    pub store_id: String,
    pub role: BucketRole,
    /// Optional logical byte ceiling for this bucket within its physical store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size_bytes: Option<u64>,
    pub read_audience: ReadAudience,
    #[serde(default)]
    pub require_encrypted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirror_targets: Vec<MirrorTarget>,
}

fn default_store_id() -> String {
    DEFAULT_STORE_ID.to_string()
}

impl BucketConfig {
    pub fn default_buckets() -> Vec<Self> {
        vec![
            Self {
                name: DEFAULT_BUCKET_CACHE.to_string(),
                store_id: DEFAULT_STORE_ID.to_string(),
                role: BucketRole::Cache,
                max_size_bytes: None,
                read_audience: ReadAudience::Public,
                require_encrypted: true,
                mirror_targets: Vec::new(),
            },
            Self {
                name: DEFAULT_BUCKET_OWN.to_string(),
                store_id: DEFAULT_STORE_ID.to_string(),
                role: BucketRole::Own,
                max_size_bytes: None,
                read_audience: ReadAudience::Private,
                require_encrypted: false,
                mirror_targets: Vec::new(),
            },
            Self {
                name: DEFAULT_BUCKET_HOSTED.to_string(),
                store_id: DEFAULT_STORE_ID.to_string(),
                role: BucketRole::Hosted,
                max_size_bytes: None,
                read_audience: ReadAudience::Public,
                require_encrypted: true,
                mirror_targets: Vec::new(),
            },
        ]
    }
}

/// Explicit restore and expiry terms disclosed before purchase and bound into a grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreTerms {
    /// Included restore bytes covered by the grant. `None` means unlimited within term + grace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub included_restore_bytes: Option<u64>,
    /// Additional egress rate in msat per MiB beyond included restore bytes (0 = free).
    #[serde(default)]
    pub egress_msat_per_mib: u64,
    /// Restore grace window in seconds after `expires_at` before claims are released.
    #[serde(default)]
    pub grace_secs: u64,
}

impl Default for RestoreTerms {
    fn default() -> Self {
        Self {
            included_restore_bytes: None,
            egress_msat_per_mib: 0,
            grace_secs: 24 * 60 * 60,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum GrantSource {
    Operator {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Paid {
        purchase_id: String,
        quote_id: String,
        price_sat: u64,
        mint_url: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GrantState {
    Active,
    Grace,
    Expired,
    Revoked,
    Purged,
}

/// Logical quota grant authorizing an uploader to retain verified blobs in a hosted bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub grant_id: String,
    pub bucket: String,
    pub store_id: String,
    #[serde(with = "hex_bytes_32")]
    pub owner_pubkey: [u8; 32],
    pub quota_bytes: u64,
    pub issued_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_until: Option<u64>,
    #[serde(default)]
    pub restore_terms: RestoreTerms,
    pub source: GrantSource,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purged_at: Option<u64>,
    /// Derived on replay from live claims; persisted in snapshots for inspection.
    #[serde(default)]
    pub used_bytes: u64,
    #[serde(default)]
    pub claim_count: u64,
}

impl Grant {
    pub fn state_at(&self, now: u64) -> GrantState {
        if self.purged_at.is_some() {
            return GrantState::Purged;
        }
        if self.revoked {
            return GrantState::Revoked;
        }
        if let Some(exp) = self.expires_at {
            if now >= exp {
                let grace_end = self
                    .grace_until
                    .unwrap_or_else(|| exp.saturating_add(self.restore_terms.grace_secs));
                if now < grace_end {
                    return GrantState::Grace;
                }
                return GrantState::Expired;
            }
        }
        GrantState::Active
    }

    pub fn effective_grace_until(&self) -> Option<u64> {
        self.expires_at.map(|exp| {
            self.grace_until
                .unwrap_or_else(|| exp.saturating_add(self.restore_terms.grace_secs))
        })
    }

    /// Whether this grant still occupies sellable capacity on its physical store.
    /// Capacity is released only after explicit revocation/purge completes.
    pub fn holds_capacity(&self) -> bool {
        self.purged_at.is_none() && !self.revoked
    }
}

/// Durable retention claim binding one hash to one grant (or local bucket).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub grant_id: String,
    #[serde(with = "hex_bytes_32")]
    pub owner_pubkey: [u8; 32],
    #[serde(with = "hex_bytes_32")]
    pub hash: [u8; 32],
    pub size_bytes: u64,
    pub claimed_at: u64,
}

/// Bound fixed-term storage quota quote reserving capacity until `valid_until`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageQuote {
    pub quote_id: String,
    pub provider_id: String,
    #[serde(with = "hex_bytes_32")]
    pub owner_pubkey: [u8; 32],
    pub bucket: String,
    pub store_id: String,
    pub quota_bytes: u64,
    pub term_secs: u64,
    pub grace_secs: u64,
    pub price_sat: u64,
    pub created_at: u64,
    pub valid_until: u64,
    pub restore_terms: RestoreTerms,
    pub accepted_mints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renew_grant_id: Option<String>,
    /// Incremental physical bytes reserved by this quote on `store_id`.
    pub reserved_capacity_bytes: u64,
}

/// Crash-safe settlement record keyed by caller `purchase_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum PurchaseState {
    PendingSettlement {
        #[serde(with = "hex_bytes_32")]
        token_hash: [u8; 32],
        mint_url: String,
        created_at: u64,
    },
    Redeemed {
        #[serde(with = "hex_bytes_32")]
        token_hash: [u8; 32],
        mint_url: String,
        received_sat: u64,
        redeemed_at: u64,
    },
    Activated {
        #[serde(with = "hex_bytes_32")]
        token_hash: [u8; 32],
        mint_url: String,
        grant_id: String,
        expires_at: u64,
        grace_until: u64,
        paid_sat: u64,
        activated_at: u64,
    },
    Failed {
        reason: String,
        failed_at: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseRecord {
    pub purchase_id: String,
    pub quote_id: String,
    #[serde(with = "hex_bytes_32")]
    pub owner_pubkey: [u8; 32],
    pub status: PurchaseState,
}

/// Public/operator status view for one bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketStatus {
    pub name: String,
    pub store_id: String,
    pub role: BucketRole,
    pub read_audience: ReadAudience,
    pub require_encrypted: bool,
    pub max_size_bytes: Option<u64>,
    pub active_grants: usize,
    pub grace_grants: usize,
    pub logical_used_bytes: u64,
    pub logical_reserved_bytes: u64,
    pub allocated_quota_bytes: u64,
    pub mirror_targets: Vec<MirrorTarget>,
}

/// Status view for one grant, including current live reservation & state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantStatus {
    pub grant_id: String,
    pub bucket: String,
    pub store_id: String,
    pub owner_pubkey: String,
    pub state: GrantState,
    pub quota_bytes: u64,
    pub used_bytes: u64,
    pub reserved_bytes: u64,
    pub claim_count: u64,
    pub issued_at: u64,
    pub expires_at: Option<u64>,
    pub grace_until: Option<u64>,
    pub restore_terms: RestoreTerms,
    pub source: GrantSource,
}

pub(crate) mod hex_bytes_32 {
    use serde::{de, Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(bytes: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&hex::encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<[u8; 32], D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        let decoded = hex::decode(text.trim()).map_err(de::Error::custom)?;
        decoded
            .try_into()
            .map_err(|_| de::Error::custom("expected 32-byte hex string"))
    }
}
