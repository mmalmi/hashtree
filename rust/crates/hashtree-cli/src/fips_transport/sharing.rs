//! Local, bounded sharing across native transit and application uploads.
//! No payment or delivery claims travel on the wire. See docs/design/sharing.md.

use fips_core::NodeAddr;
use fips_core::node::{
    ForwardingAdmission, ForwardingClass, ForwardingOutcome, ForwardingPolicy, ForwardingRequest,
};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_BANK: u64 = 64 << 20;
const WINDOW: u64 = 250;
const HOUR: u64 = 3_600_000;

#[derive(Debug, Clone, Copy)]
pub struct SharingLimits {
    pub bytes_per_second: u64,
    pub packets_per_second: u64,
    pub free_peer_rate: u64,
    pub free_peer_burst: u64,
    pub free_total_rate: u64,
    pub free_total_burst: u64,
    pub free_daily_bytes: u64,
}

impl Default for SharingLimits {
    fn default() -> Self {
        Self {
            bytes_per_second: 16 << 20,
            packets_per_second: 16_384,
            free_peer_rate: 8192,
            free_peer_burst: 16_384,
            free_total_rate: 32_768,
            free_total_burst: 65_536,
            free_daily_bytes: 100 << 20,
        }
    }
}

#[derive(Debug)]
struct Bucket {
    // Millibytes retain fractional refill across frequent requests.
    tokens: u64,
    updated: u64,
}

impl Bucket {
    fn new(capacity: u64, now: u64) -> Self {
        Self {
            tokens: capacity.saturating_mul(1000),
            updated: now,
        }
    }

    fn delay(&mut self, now: u64, rate: u64, cap: u64, amount: u64) -> u64 {
        let elapsed = now.saturating_sub(self.updated);
        self.updated = now;
        self.tokens = self
            .tokens
            .saturating_add(elapsed.saturating_mul(rate))
            .min(cap.saturating_mul(1000));
        let missing = amount.saturating_mul(1000).saturating_sub(self.tokens);
        if missing == 0 {
            0
        } else if rate == 0 || amount > cap {
            u64::MAX
        } else {
            missing.div_ceil(rate)
        }
    }
}

#[derive(Debug)]
struct Account {
    free: Bucket,
    seen: u64,
    earned: u64,
    credit: u64,
    weight: u64,
    used: u64,
    share: u64,
    limited: bool,
}

#[derive(Debug)]
struct Ledger {
    peers: HashMap<NodeAddr, Account>,
    epoch: Option<u64>,
    hour: u64,
    hours: [u64; 25],
    pool: Bucket,
    daily: u64,
    bytes: u64,
    packets: u64,
    paused: bool,
}

impl Ledger {
    fn advance(&mut self, now: u64, limits: &SharingLimits) {
        let epoch = now / WINDOW;
        if self.epoch == Some(epoch) {
            return;
        }
        let hour = now / HOUR;
        self.hour = self.hour.max(hour.saturating_sub(25));
        while self.hour < hour {
            self.hour += 1;
            self.daily -= std::mem::take(&mut self.hours[(self.hour % 25) as usize]);
        }
        let capacity = limits.bytes_per_second / 4;
        let (mut total, mut competing, mut slack) = (0, 0, capacity);
        if self.epoch.is_some_and(|last| last + 1 == epoch) {
            for a in self.peers.values() {
                total += a.weight;
                if a.limited {
                    competing += a.weight;
                } else {
                    slack = slack.saturating_sub(a.used);
                }
            }
        }
        self.peers.retain(|_, a| {
            let ttl = if a.earned + a.credit > 0 {
                24 * HOUR
            } else {
                60_000
            };
            if now.saturating_sub(a.seen) >= ttl {
                return false;
            }
            a.share = if total > 0 && a.weight > 0 {
                (capacity.saturating_mul(a.weight) / total).max(1500)
            } else {
                u64::MAX
            };
            if a.limited && competing > 0 {
                a.share = a.share.max(slack.saturating_mul(a.weight) / competing);
            }
            a.limited = false;
            a.used = 0;
            a.weight = 0;
            true
        });
        self.epoch = Some(epoch);
        self.bytes = capacity;
        self.packets = limits.packets_per_second / 4;
    }

    fn account(&mut self, id: NodeAddr, now: u64, limits: &SharingLimits) -> Option<&mut Account> {
        self.advance(now, limits);
        let full = self.peers.len() >= 256;
        let a = match self.peers.entry(id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(_) if full => return None,
            std::collections::hash_map::Entry::Vacant(e) => e.insert(Account {
                free: Bucket::new(limits.free_peer_burst, now),
                seen: now,
                earned: 0,
                credit: 0,
                weight: 0,
                used: 0,
                share: u64::MAX,
                limited: false,
            }),
        };
        a.seen = now;
        Some(a)
    }

    fn reserve(
        &mut self,
        id: NodeAddr,
        bytes: u64,
        paid: bool,
        now: u64,
        l: &SharingLimits,
    ) -> Result<ForwardingClass, Duration> {
        if self.paused || bytes == 0 || bytes > l.bytes_per_second / 4 {
            return Err(Duration::MAX);
        }
        self.account(id, now, l).ok_or(Duration::MAX)?;
        let a = self.peers.get_mut(&id).ok_or(Duration::MAX)?;
        let balance = a.earned + a.credit;
        let priority = if paid { bytes } else { bytes.min(balance) };
        let free = bytes - priority;
        let weight = if paid { 1 << 20 } else { balance.min(1 << 20) };
        a.weight = a
            .weight
            .max(weight)
            .max(if priority > 0 { 65_536 } else { 4096 });
        if self.packets == 0 || self.bytes < bytes || bytes > a.share.saturating_sub(a.used) {
            a.limited = true;
            return Err(Duration::from_millis(WINDOW - now % WINDOW));
        }
        if free > 0 {
            if free > l.free_daily_bytes.saturating_sub(self.daily) {
                return Err(Duration::MAX);
            }
            let delay = a
                .free
                .delay(now, l.free_peer_rate, l.free_peer_burst, free)
                .max(
                    self.pool
                        .delay(now, l.free_total_rate, l.free_total_burst, free),
                );
            if delay > 0 {
                return Err(Duration::from_millis(delay));
            }
            a.free.tokens -= free * 1000;
            self.pool.tokens -= free * 1000;
            self.daily += free;
            self.hours[(self.hour % 25) as usize] += free;
        }
        if !paid {
            let earned = a.earned.min(priority);
            a.earned -= earned;
            a.credit -= priority - earned;
        }
        a.used += bytes;
        self.bytes -= bytes;
        self.packets -= 1;
        Ok(if priority > 0 {
            ForwardingClass::Normal
        } else {
            ForwardingClass::Background
        })
    }
}

/// Share one instance between the router and its application upload services.
/// A rejected attempt never debits the sender. Admitted attempts are final.
#[derive(Debug)]
pub struct PeerSharing {
    start: Instant,
    limits: SharingLimits,
    ledger: Mutex<Ledger>,
}

impl PeerSharing {
    pub fn new(limits: SharingLimits) -> Self {
        Self {
            start: Instant::now(),
            limits,
            ledger: Mutex::new(Ledger {
                peers: HashMap::new(),
                epoch: None,
                hour: 0,
                hours: [0; 25],
                pool: Bucket::new(limits.free_total_burst, 0),
                daily: 0,
                bytes: 0,
                packets: 0,
                paused: false,
            }),
        }
    }

    pub fn set_paused(&self, paused: bool) {
        if let Ok(mut ledger) = self.ledger.lock() {
            ledger.paused = paused;
        }
    }

    /// The host verifies requested work before granting service. Transit never earns credit.
    pub fn record_contribution(&self, id: NodeAddr, bytes: u64) {
        self.grant(id, bytes, false);
    }

    /// Replace the remaining local allowance. Zero revokes it without affecting earned bytes.
    pub fn set_credit(&self, id: NodeAddr, bytes: u64) {
        self.grant(id, bytes, true);
    }

    fn grant(&self, id: NodeAddr, bytes: u64, credit: bool) {
        if let Ok(mut ledger) = self.ledger.lock() {
            if bytes == 0 && !ledger.peers.contains_key(&id) {
                return;
            }
            if let Some(a) =
                ledger.account(id, self.start.elapsed().as_millis() as u64, &self.limits)
            {
                if credit {
                    a.credit = bytes.min(MAX_BANK);
                } else {
                    a.earned = a.earned.saturating_add(bytes).min(MAX_BANK);
                }
            }
        }
    }

    pub fn balance(&self, id: NodeAddr) -> u64 {
        self.ledger
            .lock()
            .ok()
            .and_then(|ledger| ledger.peers.get(&id).map(|a| a.earned + a.credit))
            .unwrap_or(0)
    }

    /// A locally authorized paid service can bypass free limits, never the global ceiling.
    pub fn reserve(
        &self,
        id: NodeAddr,
        bytes: usize,
        paid: bool,
    ) -> Result<ForwardingClass, Duration> {
        let mut ledger = self.ledger.lock().map_err(|_| Duration::MAX)?;
        ledger.reserve(
            id,
            bytes as u64,
            paid,
            self.start.elapsed().as_millis() as u64,
            &self.limits,
        )
    }
}

impl ForwardingPolicy for PeerSharing {
    fn admit(&self, req: &ForwardingRequest<'_>) -> Option<u64> {
        self.admit_classified(req).map(|a| a.token)
    }
    fn admit_classified(&self, req: &ForwardingRequest<'_>) -> Option<ForwardingAdmission> {
        let class = self
            .reserve(*req.ingress.node_addr(), req.session_payload.len(), false)
            .ok()?;
        Some(ForwardingAdmission { token: 0, class })
    }
    fn complete(&self, _: u64, _: ForwardingOutcome) {}
}

#[cfg(test)]
mod tests;
