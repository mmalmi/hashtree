//! Reusable named logical storage allocations ("buckets"), retention claims,
//! logical quota reservations, read audience policy, and fixed-term prepaid
//! storage leases above Hashtree storage adapters.

pub mod journal;
pub mod lease;
pub mod manager;
pub mod model;
pub mod reservation;

#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub use journal::{FileBucketJournal, JournalEntry};
pub use lease::{
    LeaseOfferConfig, LeasePaymentReceiver, LeasePlan, LeaseReceiveError, PurchaseOutcome,
    PurchaseRequest, QuoteRequest,
};
pub use manager::{
    BucketManager, ClaimCommitReport, ExpirySweepReport, PhysicalStoreCapacity, ReleaseOutcome,
};
pub use model::{
    BucketConfig, BucketRole, BucketStatus, Claim, Grant, GrantSource, GrantState, GrantStatus,
    MirrorTarget, PhysicalStoreConfig, PurchaseRecord, PurchaseState, ReadAudience, ReadEndpoint,
    RestoreTerms, StorageQuote, DEFAULT_BUCKET_CACHE, DEFAULT_BUCKET_HOSTED, DEFAULT_BUCKET_OWN,
    DEFAULT_STORE_ID,
};
pub use reservation::UploadReservation;

/// Controllable Unix-second clock for deterministic expiry and grace testing.
pub trait Clock: Send + Sync {
    fn now_unix_secs(&self) -> u64;
}

/// Real wall-clock backed by [`SystemTime`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
}

/// Deterministic manually controlled clock for tests and simulations.
#[derive(Debug)]
pub struct ManualClock {
    now: AtomicU64,
}

impl ManualClock {
    pub fn new(unix_secs: u64) -> Self {
        Self {
            now: AtomicU64::new(unix_secs),
        }
    }

    pub fn set(&self, unix_secs: u64) {
        self.now.store(unix_secs, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_secs: u64) -> u64 {
        self.now.fetch_add(delta_secs, Ordering::SeqCst) + delta_secs
    }
}

impl Clock for ManualClock {
    fn now_unix_secs(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BucketError {
    #[error("invalid bucket configuration: {0}")]
    InvalidConfig(String),
    #[error("bucket not found: {0}")]
    BucketNotFound(String),
    #[error("physical store not found: {0}")]
    StoreNotFound(String),
    #[error("grant not found: {0}")]
    GrantNotFound(String),
    #[error("no active storage grant for uploader")]
    NoActiveGrant,
    #[error("storage grant is in restore grace period; new uploads are closed")]
    GrantInGrace,
    #[error("storage grant has expired")]
    GrantExpired,
    #[error("storage grant quota exceeded: needs {required} bytes, limit is {quota} bytes")]
    QuotaExceeded { required: u64, quota: u64 },
    #[error(
        "physical store capacity exceeded: needs {required} bytes, available is {available} bytes"
    )]
    PhysicalCapacityExceeded { required: u64, available: u64 },
    #[error("bucket requires encrypted/high-entropy blobs")]
    EncryptionRequired,
    #[error("quote not found or expired: {0}")]
    InvalidQuote(String),
    #[error("purchase conflict: {0}")]
    PurchaseConflict(String),
    #[error("payment token replay rejected")]
    TokenReplay,
    #[error("payment rejected: {0}")]
    PaymentRejected(String),
    #[error("payment settlement temporarily unavailable: {0}")]
    PaymentUnavailable(String),
    #[error("storage journal error: {0}")]
    Journal(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, BucketError>;
