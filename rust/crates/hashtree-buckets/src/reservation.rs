use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Tracks concurrent in-flight upload reservations per `(grant_id, hash)` so:
/// 1. Parallel uploads of distinct hashes by the same grant each reserve their
///    full logical size and cannot race past `quota_bytes`.
/// 2. Concurrent uploads of the exact same `(grant_id, hash)` share one logical
///    byte charge and release cleanly only when the last waiter drops or commits.
#[derive(Debug, Default)]
pub(crate) struct InFlightReservations {
    /// `(grant_id, hash) -> (reserved_bytes, active_count)`
    entries: HashMap<(String, [u8; 32]), (u64, usize)>,
    /// `grant_id -> sum of reserved_bytes`
    per_grant: HashMap<String, u64>,
}

impl InFlightReservations {
    pub(crate) fn reserved_for_grant(&self, grant_id: &str) -> u64 {
        self.per_grant.get(grant_id).copied().unwrap_or(0)
    }

    pub(crate) fn is_reserved(&self, grant_id: &str, hash: &[u8; 32]) -> bool {
        self.entries.contains_key(&(grant_id.to_string(), *hash))
    }

    /// Reserve `size_bytes` for `(grant_id, hash)`. Returns the incremental
    /// bytes actually added to `per_grant` (0 if `(grant_id, hash)` was already
    /// in flight).
    pub(crate) fn add(&mut self, grant_id: &str, hash: [u8; 32], size_bytes: u64) -> u64 {
        let key = (grant_id.to_string(), hash);
        if let Some((_, count)) = self.entries.get_mut(&key) {
            *count += 1;
            return 0;
        }
        self.entries.insert(key, (size_bytes, 1));
        let total = self.per_grant.entry(grant_id.to_string()).or_insert(0);
        *total = total.saturating_add(size_bytes);
        size_bytes
    }

    pub(crate) fn release(&mut self, grant_id: &str, hash: [u8; 32]) {
        let key = (grant_id.to_string(), hash);
        let Some((bytes, count)) = self.entries.get_mut(&key) else {
            return;
        };
        if *count > 1 {
            *count -= 1;
            return;
        }
        let bytes = *bytes;
        self.entries.remove(&key);
        if let Some(total) = self.per_grant.get_mut(grant_id) {
            *total = total.saturating_sub(bytes);
            if *total == 0 {
                self.per_grant.remove(grant_id);
            }
        }
    }
}

/// RAII quota reservation held across an in-flight upload into a hosted grant.
///
/// Automatically releases reserved logical bytes on drop if the upload fails
/// or is cancelled before [`crate::BucketManager::commit_upload`].
pub struct UploadReservation {
    pub(crate) grant_id: String,
    pub(crate) bucket: String,
    pub(crate) store_id: String,
    pub(crate) owner_pubkey: [u8; 32],
    pub(crate) hash: [u8; 32],
    pub(crate) size_bytes: u64,
    pub(crate) already_claimed: bool,
    pub(crate) holds_inflight: bool,
    pub(crate) inflight: Arc<Mutex<InFlightReservations>>,
}

impl UploadReservation {
    pub fn grant_id(&self) -> &str {
        &self.grant_id
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn store_id(&self) -> &str {
        &self.store_id
    }

    pub fn owner_pubkey(&self) -> [u8; 32] {
        self.owner_pubkey
    }

    pub fn hash(&self) -> [u8; 32] {
        self.hash
    }

    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    /// True if this grant already held a claim on `hash` before this upload
    /// (meaning this retry costs zero additional logical quota bytes).
    pub fn already_claimed(&self) -> bool {
        self.already_claimed
    }

    pub(crate) fn disarm(&mut self) {
        if self.holds_inflight {
            self.holds_inflight = false;
            self.inflight
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .release(&self.grant_id, self.hash);
        }
    }
}

impl Drop for UploadReservation {
    fn drop(&mut self) {
        self.disarm();
    }
}
