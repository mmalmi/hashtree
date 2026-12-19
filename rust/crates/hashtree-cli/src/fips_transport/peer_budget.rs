//! Bounded per-peer resource allocation for inbound FIPS blob serving.
//!
//! Keeps background resource usage for unknown peers tightly capped while
//! granting higher bandwidth, concurrency, and multihop forwarding budgets to:
//! 1. **Mutually helpful peers** that have delivered SHA-256-verified bytes to us.
//! 2. **Paying or credited peers** with an active Cashu or peer-credit account.
//!
//! All token buckets refill lazily on demand with a bounded peer table, adding
//! zero background tasks or idle CPU wakeups.

use super::sharing::{PeerSharing, SharingLimits};
use crate::config::PeerResourcePolicyConfig;
use hashtree_fips_transport::PeerIdentity;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const MAX_TRACKED_PEERS: usize = 256;
const MAX_UPLOAD_PACE_DELAY: Duration = Duration::from_millis(500);

pub type PayingPeerChecker = Arc<dyn Fn(&PeerIdentity) -> bool + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PeerTier {
    Baseline,
    Helpful,
    Paying,
}

impl PeerTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Helpful => "helpful",
            Self::Paying => "paying",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadAdmission {
    Allow,
    Delay(Duration),
    DropOverBudget,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerBudgetSnapshot {
    pub enabled: bool,
    pub tracked_peers: usize,
    pub helpful_peers: usize,
    pub paying_peers: usize,
    pub total_verified_received_bytes: u64,
    pub total_served_bytes: u64,
    pub baseline_throttled: u64,
    pub concurrency_rejected: u64,
    pub forwarding_clamped: u64,
}

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(burst: u64, now: Instant) -> Self {
        Self {
            tokens: burst as f64,
            last_refill: now,
        }
    }

    fn refill(&mut self, rate_bytes_per_sec: u64, burst_bytes: u64, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            let cap = burst_bytes.max(rate_bytes_per_sec).max(1) as f64;
            self.tokens = (self.tokens + elapsed * (rate_bytes_per_sec as f64)).min(cap);
            self.last_refill = now;
        }
    }

    fn consume(
        &mut self,
        rate_bytes_per_sec: u64,
        burst_bytes: u64,
        bytes: usize,
        now: Instant,
    ) -> UploadAdmission {
        if rate_bytes_per_sec == 0 {
            return UploadAdmission::Allow;
        }
        let burst = burst_bytes.max(rate_bytes_per_sec).max(1);
        self.refill(rate_bytes_per_sec, burst, now);
        let cost = bytes as f64;
        if self.tokens >= cost {
            self.tokens -= cost;
            return UploadAdmission::Allow;
        }
        let deficit = cost - self.tokens;
        let wait_secs = deficit / (rate_bytes_per_sec as f64);
        if wait_secs <= MAX_UPLOAD_PACE_DELAY.as_secs_f64() {
            self.tokens -= cost;
            UploadAdmission::Delay(Duration::from_secs_f64(wait_secs))
        } else {
            UploadAdmission::DropOverBudget
        }
    }
}

#[derive(Debug, Clone)]
struct PeerLedgerEntry {
    peer: PeerIdentity,
    received_bytes: u64,
    served_bytes: u64,
    in_flight: usize,
    last_seen: Instant,
    last_tier: PeerTier,
    bucket: TokenBucket,
}

struct BudgetState {
    peers: HashMap<[u8; 32], PeerLedgerEntry>,
    total_verified_received_bytes: u64,
    total_served_bytes: u64,
    baseline_throttled: u64,
    concurrency_rejected: u64,
    forwarding_clamped: u64,
}

pub struct InboundPeerPermit {
    budget: Arc<PeerResourceBudget>,
    peer_key: [u8; 32],
    tier: PeerTier,
    allow_forwarding: bool,
}

impl InboundPeerPermit {
    pub const fn tier(&self) -> PeerTier {
        self.tier
    }

    pub const fn allow_forwarding(&self) -> bool {
        self.allow_forwarding
    }
}

impl Drop for InboundPeerPermit {
    fn drop(&mut self) {
        if let Ok(mut state) = self.budget.state.lock() {
            if let Some(entry) = state.peers.get_mut(&self.peer_key) {
                entry.in_flight = entry.in_flight.saturating_sub(1);
            }
        }
    }
}

pub struct PeerResourceBudget {
    pub sharing: Arc<PeerSharing>,
    policy: PeerResourcePolicyConfig,
    state: Mutex<BudgetState>,
    paying_peer_checker: RwLock<Option<PayingPeerChecker>>,
}

impl PeerResourceBudget {
    pub fn new(policy: PeerResourcePolicyConfig) -> Self {
        let global_burst = policy
            .global_baseline_upload_bytes_per_sec
            .saturating_mul(2)
            .max(policy.baseline_burst_bytes);
        let rate = |value| {
            if value == 0 {
                policy.shared_bytes_per_sec
            } else {
                value
            }
        };
        let sharing = Arc::new(PeerSharing::new(SharingLimits {
            bytes_per_second: policy.shared_bytes_per_sec,
            packets_per_second: policy.shared_admissions_per_sec,
            free_daily_bytes: policy.free_daily_bytes,
            free_peer_rate: rate(policy.baseline_upload_bytes_per_sec),
            free_peer_burst: policy
                .baseline_burst_bytes
                .max(rate(policy.baseline_upload_bytes_per_sec)),
            free_total_rate: rate(policy.global_baseline_upload_bytes_per_sec),
            free_total_burst: global_burst.max(rate(policy.global_baseline_upload_bytes_per_sec)),
        }));
        Self {
            sharing,
            policy,
            state: Mutex::new(BudgetState {
                peers: HashMap::new(),
                total_verified_received_bytes: 0,
                total_served_bytes: 0,
                baseline_throttled: 0,
                concurrency_rejected: 0,
                forwarding_clamped: 0,
            }),
            paying_peer_checker: RwLock::new(None),
        }
    }

    pub fn policy(&self) -> &PeerResourcePolicyConfig {
        &self.policy
    }

    pub const fn is_enabled(&self) -> bool {
        self.policy.enabled
    }

    pub fn set_paying_peer_checker(&self, checker: Option<PayingPeerChecker>) {
        if let Ok(mut slot) = self.paying_peer_checker.write() {
            *slot = checker;
        }
    }

    pub fn record_verified_download(&self, peer: PeerIdentity, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let now = Instant::now();
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.total_verified_received_bytes = state
            .total_verified_received_bytes
            .saturating_add(bytes as u64);
        let Some(entry) = self.entry_mut(&mut state.peers, peer, PeerTier::Baseline, now) else {
            return;
        };
        let grace = if entry.received_bytes == 0 {
            self.policy.helpful_grace_bytes
        } else {
            0
        };
        self.sharing.record_contribution(
            *peer.node_addr(),
            (bytes as u64)
                .saturating_mul(self.policy.reciprocity_multiplier)
                .saturating_add(grace),
        );
        entry.received_bytes = entry.received_bytes.saturating_add(bytes as u64);
        entry.last_seen = now;
        if self.is_helpful_entry(entry) && entry.last_tier < PeerTier::Helpful {
            let (_, burst) = self.rate_and_burst_for(PeerTier::Helpful);
            entry.bucket.tokens = entry.bucket.tokens.max(burst as f64);
            entry.bucket.last_refill = now;
            entry.last_tier = PeerTier::Helpful;
        }
    }

    pub fn classify_peer(&self, peer: &PeerIdentity) -> PeerTier {
        if self.is_paying_peer(peer) {
            return PeerTier::Paying;
        }
        let Ok(state) = self.state.lock() else {
            return PeerTier::Baseline;
        };
        let Some(entry) = state.peers.get(&peer.pubkey_bytes()) else {
            return PeerTier::Baseline;
        };
        if self.is_helpful_entry(entry) {
            PeerTier::Helpful
        } else {
            PeerTier::Baseline
        }
    }

    pub fn try_acquire_inbound(self: &Arc<Self>, peer: PeerIdentity) -> Option<InboundPeerPermit> {
        let now = Instant::now();
        let is_paying = self.is_paying_peer(&peer);
        let key = peer.pubkey_bytes();
        let mut state = self.state.lock().ok()?;
        let initial_tier = if is_paying {
            PeerTier::Paying
        } else {
            PeerTier::Baseline
        };
        let entry = self.entry_mut(&mut state.peers, peer, initial_tier, now)?;
        entry.last_seen = now;
        let tier = if is_paying {
            PeerTier::Paying
        } else if self.is_helpful_entry(entry) {
            PeerTier::Helpful
        } else {
            PeerTier::Baseline
        };
        if tier > entry.last_tier {
            let (_, burst) = self.rate_and_burst_for(tier);
            entry.bucket.tokens = entry.bucket.tokens.max(burst as f64);
            entry.bucket.last_refill = now;
        }
        entry.last_tier = tier;
        let max_concurrent = self.max_concurrent_for(tier);
        if max_concurrent == 0 || entry.in_flight >= max_concurrent {
            state.concurrency_rejected = state.concurrency_rejected.saturating_add(1);
            return None;
        }
        entry.in_flight += 1;
        let allow_forwarding = self.allow_forwarding_for(tier);
        Some(InboundPeerPermit {
            budget: Arc::clone(self),
            peer_key: key,
            tier,
            allow_forwarding,
        })
    }

    pub fn note_forwarding_clamped(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.forwarding_clamped = state.forwarding_clamped.saturating_add(1);
        }
    }

    pub fn consume_upload_budget(
        &self,
        peer: PeerIdentity,
        tier: PeerTier,
        bytes: usize,
    ) -> UploadAdmission {
        if bytes == 0 {
            return UploadAdmission::Allow;
        }
        let now = Instant::now();
        // Recheck local authorization after the asynchronous store read.
        let paid = tier == PeerTier::Paying && self.is_paying_peer(&peer);
        let Ok(mut state) = self.state.lock() else {
            return UploadAdmission::DropOverBudget;
        };
        let (rate, burst) = self.rate_and_burst_for(tier);
        let Some(entry) = self.entry_mut(&mut state.peers, peer, tier, now) else {
            return UploadAdmission::DropOverBudget;
        };
        entry.last_seen = now;
        let mut bucket = entry.bucket.clone();
        let combined = if tier != PeerTier::Baseline && rate > 0 {
            bucket.consume(rate, burst, bytes, now)
        } else {
            UploadAdmission::Allow
        };
        if combined == UploadAdmission::DropOverBudget
            || self
                .sharing
                .reserve(*peer.node_addr(), bytes, paid)
                .is_err()
        {
            if tier == PeerTier::Baseline {
                state.baseline_throttled = state.baseline_throttled.saturating_add(1);
            }
            return UploadAdmission::DropOverBudget;
        }
        entry.bucket = bucket;
        entry.served_bytes = entry.served_bytes.saturating_add(bytes as u64);
        state.total_served_bytes = state.total_served_bytes.saturating_add(bytes as u64);
        combined
    }

    pub fn snapshot(&self) -> PeerBudgetSnapshot {
        let Ok(state) = self.state.lock() else {
            return PeerBudgetSnapshot {
                enabled: self.policy.enabled,
                ..Default::default()
            };
        };
        let mut helpful_peers = 0usize;
        let mut paying_peers = 0usize;
        for entry in state.peers.values() {
            if self.is_paying_peer(&entry.peer) {
                paying_peers += 1;
                continue;
            }
            if self.is_helpful_entry(entry) {
                helpful_peers += 1;
            }
        }
        PeerBudgetSnapshot {
            enabled: self.policy.enabled,
            tracked_peers: state.peers.len(),
            helpful_peers,
            paying_peers,
            total_verified_received_bytes: state.total_verified_received_bytes,
            total_served_bytes: state.total_served_bytes,
            baseline_throttled: state.baseline_throttled,
            concurrency_rejected: state.concurrency_rejected,
            forwarding_clamped: state.forwarding_clamped,
        }
    }

    fn is_paying_peer(&self, peer: &PeerIdentity) -> bool {
        self.paying_peer_checker
            .read()
            .ok()
            .and_then(|slot| slot.as_ref().map(|checker| checker(peer)))
            .unwrap_or(false)
    }

    fn is_helpful_entry(&self, entry: &PeerLedgerEntry) -> bool {
        let min_received = self.policy.helpful_min_received_bytes.max(1);
        if entry.received_bytes < min_received {
            return false;
        }
        self.sharing.balance(*entry.peer.node_addr()) > 0
    }

    fn max_concurrent_for(&self, tier: PeerTier) -> usize {
        match tier {
            PeerTier::Baseline => self.policy.baseline_max_concurrent,
            PeerTier::Helpful => self.policy.helpful_max_concurrent,
            PeerTier::Paying => self.policy.paying_max_concurrent,
        }
    }

    fn allow_forwarding_for(&self, tier: PeerTier) -> bool {
        match tier {
            PeerTier::Baseline => self.policy.baseline_allow_forwarding,
            PeerTier::Helpful => self.policy.helpful_allow_forwarding,
            PeerTier::Paying => self.policy.paying_allow_forwarding,
        }
    }

    fn rate_and_burst_for(&self, tier: PeerTier) -> (u64, u64) {
        match tier {
            PeerTier::Baseline => (
                self.policy.baseline_upload_bytes_per_sec,
                self.policy.baseline_burst_bytes,
            ),
            PeerTier::Helpful => (
                self.policy.helpful_upload_bytes_per_sec,
                self.policy.helpful_burst_bytes,
            ),
            PeerTier::Paying => (
                self.policy.paying_upload_bytes_per_sec,
                self.policy.paying_burst_bytes,
            ),
        }
    }

    fn entry_mut<'a>(
        &self,
        peers: &'a mut HashMap<[u8; 32], PeerLedgerEntry>,
        peer: PeerIdentity,
        initial_tier: PeerTier,
        now: Instant,
    ) -> Option<&'a mut PeerLedgerEntry> {
        let key = peer.pubkey_bytes();
        if !peers.contains_key(&key) && peers.len() >= MAX_TRACKED_PEERS {
            let victim = peers
                .iter()
                .filter(|(_, entry)| entry.in_flight == 0)
                .min_by_key(|(_, entry)| entry.last_seen)
                .map(|(k, _)| *k)?;
            peers.remove(&victim);
        }
        let (_, initial_burst) = self.rate_and_burst_for(initial_tier);
        Some(peers.entry(key).or_insert_with(|| PeerLedgerEntry {
            peer,
            received_bytes: 0,
            served_bytes: 0,
            in_flight: 0,
            last_seen: now,
            last_tier: initial_tier,
            bucket: TokenBucket::new(initial_burst, now),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::nips::nip19::ToBech32;
    use nostr::Keys;

    #[test]
    fn busy_ledger_rejects_new_identities_without_invalidating_permits() {
        let budget = Arc::new(PeerResourceBudget::new(Default::default()));
        let mut permits: Vec<_> = (0..MAX_TRACKED_PEERS)
            .map(|_| budget.try_acquire_inbound(random_peer()).unwrap())
            .collect();
        let other = random_peer();
        assert!(budget.try_acquire_inbound(other).is_none());
        budget.record_verified_download(other, 8192);
        assert_eq!(budget.state.lock().unwrap().peers.len(), MAX_TRACKED_PEERS);
        permits.pop();
        assert!(budget.try_acquire_inbound(other).is_some());
    }

    fn random_peer() -> PeerIdentity {
        let keys = Keys::generate();
        let npub = keys.public_key().to_bech32().expect("npub");
        PeerIdentity::from_npub(&npub).expect("peer identity")
    }

    fn enabled_policy() -> PeerResourcePolicyConfig {
        PeerResourcePolicyConfig {
            enabled: true,
            baseline_upload_bytes_per_sec: 16 * 1024,
            baseline_burst_bytes: 32 * 1024,
            baseline_max_concurrent: 1,
            baseline_allow_forwarding: false,
            global_baseline_upload_bytes_per_sec: 32 * 1024,
            helpful_upload_bytes_per_sec: 1024 * 1024,
            helpful_burst_bytes: 2 * 1024 * 1024,
            helpful_max_concurrent: 4,
            helpful_allow_forwarding: true,
            helpful_min_received_bytes: 64 * 1024,
            reciprocity_multiplier: 2,
            helpful_grace_bytes: 64 * 1024,
            paying_upload_bytes_per_sec: 8 * 1024 * 1024,
            paying_burst_bytes: 16 * 1024 * 1024,
            paying_max_concurrent: 8,
            paying_allow_forwarding: true,
            ..Default::default()
        }
    }

    #[test]
    fn stranger_is_capped_and_cannot_forward_while_helpful_peer_gets_elevated_budget() {
        let budget = Arc::new(PeerResourceBudget::new(enabled_policy()));
        let stranger = random_peer();

        // Baseline peer: 1 concurrent slot, no forwarding, throttled past burst.
        let p1 = budget.try_acquire_inbound(stranger).expect("first slot");
        assert_eq!(p1.tier(), PeerTier::Baseline);
        assert!(!p1.allow_forwarding());
        assert!(budget.try_acquire_inbound(stranger).is_none());

        assert_eq!(
            budget.consume_upload_budget(stranger, p1.tier(), 32 * 1024),
            UploadAdmission::Allow
        );
        // Immediate oversized follow-up exceeds 500ms pace budget -> dropped.
        assert_eq!(
            budget.consume_upload_budget(stranger, p1.tier(), 64 * 1024),
            UploadAdmission::DropOverBudget
        );
        drop(p1);

        // Once the same peer delivers verified bytes to us, it promotes to Helpful.
        budget.record_verified_download(stranger, 128 * 1024);
        assert_eq!(budget.classify_peer(&stranger), PeerTier::Helpful);

        let h1 = budget
            .try_acquire_inbound(stranger)
            .expect("helpful slot 1");
        let h2 = budget
            .try_acquire_inbound(stranger)
            .expect("helpful slot 2");
        assert_eq!(h1.tier(), PeerTier::Helpful);
        assert!(h1.allow_forwarding());
        assert_eq!(
            budget.consume_upload_budget(stranger, h1.tier(), 128 * 1024),
            UploadAdmission::Allow
        );
        drop((h1, h2));

        // If peer keeps leaching past reciprocity_multiplier * received + grace, it demotes.
        assert_eq!(
            budget.consume_upload_budget(stranger, PeerTier::Helpful, 256 * 1024),
            UploadAdmission::DropOverBudget
        );
        assert_eq!(
            budget.consume_upload_budget(stranger, PeerTier::Helpful, 192 * 1024),
            UploadAdmission::Allow
        );
        assert_eq!(budget.classify_peer(&stranger), PeerTier::Baseline);
    }

    #[test]
    fn paying_peer_gets_highest_tier_and_bypasses_stranger_global_cap() {
        let budget = Arc::new(PeerResourceBudget::new(enabled_policy()));
        let stranger = random_peer();
        let payer = random_peer();

        budget.set_paying_peer_checker(Some(Arc::new(move |candidate| *candidate == payer)));
        assert_eq!(budget.classify_peer(&payer), PeerTier::Paying);
        assert_eq!(budget.classify_peer(&stranger), PeerTier::Baseline);

        // Exhaust the global stranger bucket.
        let _ = budget.consume_upload_budget(stranger, PeerTier::Baseline, 64 * 1024);
        assert_eq!(
            budget.consume_upload_budget(stranger, PeerTier::Baseline, 64 * 1024),
            UploadAdmission::DropOverBudget
        );

        // Paying peer still gets elevated concurrency, forwarding, and full upload admission.
        let mut permits = Vec::new();
        for _ in 0..8 {
            let permit = budget.try_acquire_inbound(payer).expect("paying slot");
            assert_eq!(permit.tier(), PeerTier::Paying);
            assert!(permit.allow_forwarding());
            permits.push(permit);
        }
        assert!(budget.try_acquire_inbound(payer).is_none());
        assert_eq!(
            budget.consume_upload_budget(payer, PeerTier::Paying, 1024 * 1024),
            UploadAdmission::Allow
        );
        drop(permits);

        let snap = budget.snapshot();
        assert!(snap.enabled);
        assert_eq!(snap.paying_peers, 1);
        assert!(snap.baseline_throttled >= 1);
    }
}
