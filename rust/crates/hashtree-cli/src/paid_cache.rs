//! Content-blind, paid-demand-driven blob retention cache (`paid-cache.json`).
//!
//! Tracks ONLY opaque 32-byte SHA-256 hashes that peers have actually **paid**
//! to retrieve (via Cashu `hashtree.paid-blob/1` or Peer-Credit `peer-payments/v1`).
//! Unpaid requests never admit or credit entries, preventing cache pollution.
//!
//! Works identically for torrents (BEP 52 Merkle nodes, 16 KiB leaves, info dicts)
//! and general Hashtree content (videos, sites, files) without ever scraping Nostr
//! catalogs, parsing titles, or inspecting blob payloads. When storage approaches
//! `max_disk_gb`, lowest-earning hashes per MB-day are evicted first (removing them
//! from the Neighbor Root Bloom filter and deleting unpinned/unowned local bytes),
//! so the node naturally converges on holding whatever hashes earn the most sats.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use hashtree_core::{from_hex, to_hex, Hash};
use hashtree_network::RootBloomTable;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::storage::HashtreeStore;

const PAID_CACHE_FILE: &str = "paid-cache.json";
const MAX_PAID_CACHE_ENTRIES: usize = 500_000;
/// Cap relay-cached Bloom entries at 35% local fill so high-volume streams never
/// saturate the 16 KiB neighbor root Bloom filter.
pub const MAX_PAID_CACHE_BLOOM_FILL: f64 = 0.35;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaidCachedBlob {
    pub size_bytes: u64,
    pub paid_hits: u64,
    pub earned_msat: u64,
    pub first_paid_at: u64,
    pub last_paid_at: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaidCacheStats {
    pub entries: usize,
    pub total_bytes: u64,
    pub total_paid_hits: u64,
    pub total_earned_msat: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedPaidCache {
    version: u32,
    #[serde(default)]
    entries: HashMap<String, PaidCachedBlob>,
}

pub struct PaidDemandCache {
    path: PathBuf,
    enabled: AtomicBool,
    dirty: AtomicBool,
    entries: RwLock<HashMap<Hash, PaidCachedBlob>>,
    bloom: RwLock<Option<(Arc<RootBloomTable>, Option<Arc<Notify>>)>>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Economic retention score: millisats earned weighted by repeat paid hits,
/// normalized by size (MB) and recency since last paid hit (days).
pub fn retention_score(entry: &PaidCachedBlob, now: u64) -> f64 {
    let age_days = (now.saturating_sub(entry.last_paid_at) as f64 / 86_400.0).max(0.05);
    let size_mb = (entry.size_bytes.max(1_024) as f64) / 1_048_576.0;
    let repeat_factor = 1.0 + (entry.paid_hits as f64).ln_1p();
    (entry.earned_msat as f64 * repeat_factor) / (size_mb * age_days)
}

impl PaidDemandCache {
    pub fn open(data_dir: &Path, enabled: bool) -> Result<Self> {
        fs::create_dir_all(data_dir).context("create data dir for paid demand cache")?;
        let path = data_dir.join(PAID_CACHE_FILE);
        let mut entries = HashMap::new();
        if path.exists() {
            if let Ok(raw) = fs::read(&path) {
                if let Ok(saved) = serde_json::from_slice::<PersistedPaidCache>(&raw) {
                    for (hex, rec) in saved.entries {
                        if entries.len() >= MAX_PAID_CACHE_ENTRIES {
                            break;
                        }
                        if let Ok(hash) = from_hex(&hex) {
                            if rec.earned_msat > 0 && rec.paid_hits > 0 {
                                entries.insert(hash, rec);
                            }
                        }
                    }
                }
            }
        }
        Ok(Self {
            path,
            enabled: AtomicBool::new(enabled),
            dirty: AtomicBool::new(false),
            entries: RwLock::new(entries),
            bloom: RwLock::new(None),
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn attach_bloom(&self, table: Arc<RootBloomTable>, notifier: Option<Arc<Notify>>) {
        *self.bloom.write().unwrap_or_else(|p| p.into_inner()) = Some((table, notifier));
    }

    /// Prune entries no longer present in `store` and advertise top-earning cached
    /// hashes in `bloom` up to [`MAX_PAID_CACHE_BLOOM_FILL`].
    pub fn restore_bloom(&self, store: &HashtreeStore) {
        let now = now_secs();
        let ranked: Vec<(Hash, f64)> = {
            let mut map = self.entries.write().unwrap_or_else(|p| p.into_inner());
            let before = map.len();
            map.retain(|h, _| store.store_arc().exists(h).unwrap_or(false));
            if map.len() != before {
                self.dirty.store(true, Ordering::Relaxed);
            }
            if !self.is_enabled() {
                return;
            }
            let mut items: Vec<(Hash, f64)> = map
                .iter()
                .map(|(h, rec)| (*h, retention_score(rec, now)))
                .collect();
            items.sort_by(|a, b| b.1.total_cmp(&a.1));
            items
        };
        let bloom_opt = self.bloom.read().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some((table, notifier)) = bloom_opt {
            let mut inserted_any = false;
            for (hash, _) in ranked {
                if table.insert_local_if_below_fill(hash, MAX_PAID_CACHE_BLOOM_FILL) {
                    inserted_any = true;
                } else {
                    break;
                }
            }
            if inserted_any {
                if let Some(n) = notifier {
                    n.notify_one();
                }
            }
        }
    }

    /// Admit or credit an opaque hash **strictly after verified payment (`msat > 0`)**.
    /// Zero disk I/O on the hot path; persisted periodically by `flush_if_dirty` / `evict_to_budget`.
    pub fn record_paid_sale(&self, hash: &Hash, size_bytes: u64, msat: u64) -> bool {
        if msat == 0 || !self.is_enabled() {
            return false;
        }
        let now = now_secs();
        let inserted_new = {
            let mut map = self.entries.write().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = map.get_mut(hash) {
                entry.paid_hits = entry.paid_hits.saturating_add(1);
                entry.earned_msat = entry.earned_msat.saturating_add(msat);
                entry.last_paid_at = now;
                if entry.size_bytes == 0 && size_bytes > 0 {
                    entry.size_bytes = size_bytes;
                }
                false
            } else {
                if map.len() >= MAX_PAID_CACHE_ENTRIES {
                    return false;
                }
                map.insert(
                    *hash,
                    PaidCachedBlob {
                        size_bytes,
                        paid_hits: 1,
                        earned_msat: msat,
                        first_paid_at: now,
                        last_paid_at: now,
                    },
                );
                true
            }
        };
        self.dirty.store(true, Ordering::Relaxed);

        if inserted_new {
            let bloom_opt = self.bloom.read().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some((table, notifier)) = bloom_opt {
                if table.insert_local_if_below_fill(*hash, MAX_PAID_CACHE_BLOOM_FILL) {
                    if let Some(n) = notifier {
                        n.notify_one();
                    }
                }
            }
        }
        true
    }

    pub fn stats(&self) -> PaidCacheStats {
        let map = self.entries.read().unwrap_or_else(|p| p.into_inner());
        let mut stats = PaidCacheStats {
            entries: map.len(),
            ..Default::default()
        };
        for rec in map.values() {
            stats.total_bytes = stats.total_bytes.saturating_add(rec.size_bytes);
            stats.total_paid_hits = stats.total_paid_hits.saturating_add(rec.paid_hits);
            stats.total_earned_msat = stats.total_earned_msat.saturating_add(rec.earned_msat);
        }
        stats
    }

    pub fn get(&self, hash: &Hash) -> Option<PaidCachedBlob> {
        self.entries
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(hash)
            .cloned()
    }

    /// Persist `paid-cache.json` atomically if modified since last flush.
    pub fn flush_if_dirty(&self) -> Result<()> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let persisted = {
            let map = self.entries.read().unwrap_or_else(|p| p.into_inner());
            let mut entries = HashMap::with_capacity(map.len());
            for (h, rec) in map.iter() {
                entries.insert(to_hex(h), rec.clone());
            }
            PersistedPaidCache {
                version: 1,
                entries,
            }
        };
        let encoded = serde_json::to_vec(&persisted).context("serialize paid demand cache")?;
        let tmp = self.path.with_extension("json.tmp");
        if let Err(err) = fs::write(&tmp, encoded).and_then(|_| fs::rename(&tmp, &self.path)) {
            self.dirty.store(true, Ordering::Release);
            return Err(err).context("write paid demand cache");
        }
        Ok(())
    }

    /// Evict lowest-earning opaque hashes per MB-day until cached paid bytes <= `max_bytes`
    /// (using a 90% low-watermark when over budget to avoid thrashing).
    /// Removes evicted hashes from `RootBloomTable` and safely deletes unpinned/unowned
    /// bytes from `HashtreeStore`. Never deletes pinned, pubkey-owned, or watch-dir files.
    pub fn evict_to_budget(&self, max_bytes: u64, store: &HashtreeStore) -> Result<usize> {
        let effective_max = if self.is_enabled() { max_bytes } else { 0 };
        let now = now_secs();
        let evicted: Vec<Hash> = {
            let mut map = self.entries.write().unwrap_or_else(|p| p.into_inner());
            let mut total_bytes: u64 = map.values().map(|e| e.size_bytes).sum();
            if total_bytes <= effective_max {
                Vec::new()
            } else {
                let target_bytes = if effective_max == 0 {
                    0
                } else {
                    (effective_max / 10).saturating_mul(9)
                };
                let mut candidates: Vec<(Hash, f64, u64)> = map
                    .iter()
                    .map(|(h, rec)| (*h, retention_score(rec, now), rec.size_bytes))
                    .collect();
                // Lowest msat earned per MB-day evicted first.
                candidates.sort_by(|a, b| a.1.total_cmp(&b.1));
                let mut removed = Vec::new();
                for (hash, _score, size) in candidates {
                    if total_bytes <= target_bytes {
                        break;
                    }
                    map.remove(&hash);
                    total_bytes = total_bytes.saturating_sub(size);
                    removed.push(hash);
                }
                removed
            }
        };

        if evicted.is_empty() {
            let _ = self.flush_if_dirty();
            return Ok(0);
        }

        self.dirty.store(true, Ordering::Relaxed);
        let bloom_opt = self.bloom.read().unwrap_or_else(|p| p.into_inner()).clone();
        for hash in &evicted {
            if let Some((table, _)) = &bloom_opt {
                table.remove_local(hash);
            }
            let _ = store.delete_unowned_cached_blob(hash);
        }

        // Top up Bloom with any high-earning survivors that couldn't fit before eviction.
        if self.is_enabled() {
            if let Some((table, notifier)) = &bloom_opt {
                let survivors: Vec<(Hash, f64)> = {
                    let map = self.entries.read().unwrap_or_else(|p| p.into_inner());
                    let mut list: Vec<(Hash, f64)> = map
                        .iter()
                        .map(|(h, rec)| (*h, retention_score(rec, now)))
                        .collect();
                    list.sort_by(|a, b| b.1.total_cmp(&a.1));
                    list
                };
                for (hash, _) in survivors {
                    if !table.insert_local_if_below_fill(hash, MAX_PAID_CACHE_BLOOM_FILL) {
                        // Already present or at cap; keep scanning only if already present.
                        if table.local_root_count() > 0
                            && table.advertised_for(None, 0).0.fill_ratio()
                                >= MAX_PAID_CACHE_BLOOM_FILL
                        {
                            break;
                        }
                    }
                }
                if let Some(n) = notifier {
                    n.notify_one();
                }
            }
        } else if let Some((_, Some(n))) = &bloom_opt {
            n.notify_one();
        }

        self.flush_if_dirty()?;
        Ok(evicted.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::sha256;

    #[test]
    fn paid_only_cache_keeps_high_earners_evicts_cold_and_never_deletes_pinned_blobs() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(HashtreeStore::new(tmp.path()).unwrap());
        let bloom = Arc::new(RootBloomTable::new(4_096));
        let cache = PaidDemandCache::open(tmp.path(), true).unwrap();
        cache.attach_bloom(Arc::clone(&bloom), None);

        // 1. Unpaid / zero-msat sale is NEVER admitted.
        let free_blob = vec![0x01u8; 4096];
        let free_h = sha256(&free_blob);
        store.store_arc().put_sync(free_h, &free_blob).unwrap();
        assert!(!cache.record_paid_sale(&free_h, 4096, 0));
        assert!(cache.get(&free_h).is_none());

        // 2. Large one-off paid blob (attacker trying to pollute cache with 1 cheap request).
        let junk_blob = vec![0x02u8; 64 * 1024];
        let junk_h = sha256(&junk_blob);
        store.store_arc().put_sync(junk_h, &junk_blob).unwrap();
        assert!(cache.record_paid_sale(&junk_h, junk_blob.len() as u64, 10));

        // 3. Popular paid hash (paid 15 times -> high msat/MB-day).
        let hot_blob = vec![0x03u8; 32 * 1024];
        let hot_h = sha256(&hot_blob);
        store.store_arc().put_sync(hot_h, &hot_blob).unwrap();
        for _ in 0..15 {
            assert!(cache.record_paid_sale(&hot_h, hot_blob.len() as u64, 250));
        }

        // 4. Pinned user blob that also happened to receive 1 small paid hit.
        let pinned_blob = vec![0x04u8; 64 * 1024];
        let pinned_h = sha256(&pinned_blob);
        store.store_arc().put_sync(pinned_h, &pinned_blob).unwrap();
        store.pin(&pinned_h).unwrap();
        assert!(cache.record_paid_sale(&pinned_h, pinned_blob.len() as u64, 5));

        assert_eq!(cache.stats().entries, 3);
        assert!(bloom.advertised_for(None, 0).0.contains(&hot_h));
        assert!(bloom.advertised_for(None, 0).0.contains(&junk_h));

        // Cap budget to 40 KiB -> junk_h & pinned_h evicted from cache ledger, hot_h kept!
        let evicted = cache.evict_to_budget(40 * 1024, &store).unwrap();
        assert_eq!(evicted, 2);

        // Hot paid hash stays in cache, Bloom, and store.
        assert!(cache.get(&hot_h).is_some());
        assert_eq!(cache.get(&hot_h).unwrap().paid_hits, 15);
        assert_eq!(cache.get(&hot_h).unwrap().earned_msat, 3_750);
        assert!(store.store_arc().exists(&hot_h).unwrap());
        assert!(bloom.advertised_for(None, 0).0.contains(&hot_h));

        // Unpinned low-earning junk blob is deleted from store AND removed from Bloom!
        assert!(cache.get(&junk_h).is_none());
        assert!(!store.store_arc().exists(&junk_h).unwrap());
        assert!(!bloom.advertised_for(None, 0).0.contains(&junk_h));

        // Pinned user blob's bytes MUST remain intact in store even after cache eviction!
        assert!(store.store_arc().exists(&pinned_h).unwrap());

        // Reload from disk and verify persistence + Bloom restoration.
        let reloaded = PaidDemandCache::open(tmp.path(), true).unwrap();
        let fresh_bloom = Arc::new(RootBloomTable::new(4_096));
        reloaded.attach_bloom(Arc::clone(&fresh_bloom), None);
        reloaded.restore_bloom(&store);
        assert_eq!(reloaded.stats().entries, 1);
        assert_eq!(reloaded.get(&hot_h).unwrap().earned_msat, 3_750);
        assert!(fresh_bloom.advertised_for(None, 0).0.contains(&hot_h));
    }
}
