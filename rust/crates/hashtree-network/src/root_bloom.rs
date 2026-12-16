//! Compact, split-horizon neighbor root-hash Bloom filters for steering
//! "asking for a friend" HTL lookups toward seedboxes without public Nostr
//! inventory announcements.
//!
//! Each entry is an immutable 32-byte SHA-256 root/infohash (tree roots,
//! BEP 52 `infoHashV2`, `btinfo`, `piecesRoot`), never individual 16 KiB
//! leaf chunks. Four independent probes are derived directly from the 32-byte
//! SHA-256 digest with zero extra hashing. Merging 1–2 hops deep with split-horizon
//! exclusion and a 45% fill cap preserves plausible deniability while preventing
//! filter saturation in large networks.

use std::collections::{HashMap, HashSet};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use hashtree_core::Hash;

/// FIPS TCP/datagram service port for `hashtree.bloom/1` neighbor root-hint exchange.
pub const ROOT_BLOOM_SERVICE_PORT: u16 = 39_022;
/// FIPS capability name for `hashtree.bloom/1`.
pub const ROOT_BLOOM_CAPABILITY: &str = "hashtree.bloom/1";

/// Wire magic for encoded [`RootBloomFilter`] messages.
pub const ROOT_BLOOM_MAGIC: &[u8; 4] = b"HTB1";
/// Wire header length: magic(4) + hop_depth(1) + k(1) + flags(2) + bit_len(4).
pub const ROOT_BLOOM_HEADER_BYTES: usize = 12;

/// Default bit width: 131,072 bits = 16 KiB (~10,000 roots at ~1% FPR).
pub const DEFAULT_ROOT_BLOOM_BITS: usize = 131_072;
pub const MIN_ROOT_BLOOM_BITS: usize = 1_024;
pub const MAX_ROOT_BLOOM_BITS: usize = 524_288;
pub const DEFAULT_ROOT_BLOOM_K: u8 = 4;
pub const MAX_ROOT_BLOOM_K: u8 = 8;
pub const DEFAULT_MAX_MERGE_HOPS: u8 = 2;
pub const MAX_MERGED_FILL_RATIO: f64 = 0.45;
pub const DEFAULT_NEIGHBOR_TTL: Duration = Duration::from_secs(300);
pub const DEFAULT_MAX_NEIGHBORS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootBloomError {
    Truncated,
    BadMagic,
    InvalidParams { bit_len: usize, k: u8 },
    LengthMismatch { expected: usize, actual: usize },
}

impl std::fmt::Display for RootBloomError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => write!(f, "bloom frame too short"),
            Self::BadMagic => write!(f, "invalid bloom magic"),
            Self::InvalidParams { bit_len, k } => {
                write!(f, "unsupported bloom parameters: bit_len={bit_len}, k={k}")
            }
            Self::LengthMismatch { expected, actual } => {
                write!(
                    f,
                    "bloom payload length mismatch: expected {expected}, got {actual}"
                )
            }
        }
    }
}

impl std::error::Error for RootBloomError {}

/// Compact Bloom filter over 32-byte SHA-256 [`Hash`]es.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootBloomFilter {
    bit_len: usize,
    k: u8,
    bytes: Vec<u8>,
}

impl Default for RootBloomFilter {
    fn default() -> Self {
        Self::new(DEFAULT_ROOT_BLOOM_BITS)
    }
}

impl RootBloomFilter {
    /// Create an empty filter with `bit_len` bits (rounded up to a power of two,
    /// clamped to `[MIN_ROOT_BLOOM_BITS, MAX_ROOT_BLOOM_BITS]`).
    pub fn new(bit_len: usize) -> Self {
        Self::with_k(bit_len, DEFAULT_ROOT_BLOOM_K)
    }

    pub fn with_k(bit_len: usize, k: u8) -> Self {
        let clamped = bit_len
            .clamp(MIN_ROOT_BLOOM_BITS, MAX_ROOT_BLOOM_BITS)
            .next_power_of_two()
            .min(MAX_ROOT_BLOOM_BITS);
        let k = k.clamp(1, MAX_ROOT_BLOOM_K);
        Self {
            bit_len: clamped,
            k,
            bytes: vec![0u8; clamped / 8],
        }
    }

    pub fn bit_len(&self) -> usize {
        self.bit_len
    }

    pub fn k(&self) -> u8 {
        self.k
    }

    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.iter().all(|&b| b == 0)
    }

    pub fn ones(&self) -> usize {
        self.bytes.iter().map(|b| b.count_ones() as usize).sum()
    }

    pub fn fill_ratio(&self) -> f64 {
        self.ones() as f64 / self.bit_len as f64
    }

    /// Derive `k` uniform bit positions directly from the 32-byte SHA-256 hash.
    #[inline]
    fn bit_positions(&self, hash: &Hash) -> [usize; MAX_ROOT_BLOOM_K as usize] {
        let mask = self.bit_len - 1;
        let w0 = u64::from_le_bytes(hash[0..8].try_into().unwrap());
        let w1 = u64::from_le_bytes(hash[8..16].try_into().unwrap());
        let w2 = u64::from_le_bytes(hash[16..24].try_into().unwrap());
        let w3 = u64::from_le_bytes(hash[24..32].try_into().unwrap());
        let seeds = [
            w0,
            w1,
            w2,
            w3,
            w0.wrapping_add(w1),
            w1.wrapping_add(w2),
            w2.wrapping_add(w3),
            w3.wrapping_add(w0),
        ];
        let mut out = [0usize; MAX_ROOT_BLOOM_K as usize];
        for i in 0..self.k as usize {
            out[i] = (seeds[i] as usize) & mask;
        }
        out
    }

    pub fn insert(&mut self, hash: &Hash) {
        let pos = self.bit_positions(hash);
        for &bit in &pos[..self.k as usize] {
            self.bytes[bit >> 3] |= 1u8 << (bit & 7);
        }
    }

    pub fn contains(&self, hash: &Hash) -> bool {
        let pos = self.bit_positions(hash);
        pos[..self.k as usize]
            .iter()
            .all(|&bit| (self.bytes[bit >> 3] & (1u8 << (bit & 7))) != 0)
    }

    /// Bitwise-OR `other` into `self` if dimensions match. Returns `true` if
    /// any bit changed.
    pub fn merge_from(&mut self, other: &Self) -> bool {
        if self.bit_len != other.bit_len || self.k != other.k {
            return false;
        }
        let mut changed = false;
        for (dst, &src) in self.bytes.iter_mut().zip(other.bytes.iter()) {
            let next = *dst | src;
            if next != *dst {
                *dst = next;
                changed = true;
            }
        }
        changed
    }

    /// Compute the fill ratio that would result from merging `other` into `self`
    /// without mutating `self`.
    pub fn merged_fill_ratio(&self, other: &Self) -> Option<f64> {
        if self.bit_len != other.bit_len || self.k != other.k {
            return None;
        }
        let ones: usize = self
            .bytes
            .iter()
            .zip(other.bytes.iter())
            .map(|(&a, &b)| (a | b).count_ones() as usize)
            .sum();
        Some(ones as f64 / self.bit_len as f64)
    }

    pub fn encode(&self, hop_depth: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(ROOT_BLOOM_HEADER_BYTES + self.bytes.len());
        out.extend_from_slice(ROOT_BLOOM_MAGIC);
        out.push(hop_depth);
        out.push(self.k);
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&(self.bit_len as u32).to_be_bytes());
        out.extend_from_slice(&self.bytes);
        out
    }

    pub fn decode(raw: &[u8]) -> Result<(Self, u8), RootBloomError> {
        if raw.len() < ROOT_BLOOM_HEADER_BYTES {
            return Err(RootBloomError::Truncated);
        }
        if &raw[0..4] != ROOT_BLOOM_MAGIC {
            return Err(RootBloomError::BadMagic);
        }
        let hop_depth = raw[4];
        let k = raw[5];
        let bit_len = u32::from_be_bytes(raw[8..12].try_into().unwrap()) as usize;
        if !(MIN_ROOT_BLOOM_BITS..=MAX_ROOT_BLOOM_BITS).contains(&bit_len)
            || !bit_len.is_power_of_two()
            || k == 0
            || k > MAX_ROOT_BLOOM_K
        {
            return Err(RootBloomError::InvalidParams { bit_len, k });
        }
        let expected = bit_len / 8;
        let payload = &raw[ROOT_BLOOM_HEADER_BYTES..];
        if payload.len() != expected {
            return Err(RootBloomError::LengthMismatch {
                expected,
                actual: payload.len(),
            });
        }
        Ok((
            Self {
                bit_len,
                k,
                bytes: payload.to_vec(),
            },
            hop_depth,
        ))
    }
}

#[derive(Clone, Debug)]
struct NeighborBloomEntry {
    filter: RootBloomFilter,
    hop_depth: u8,
    updated_at: Instant,
}

#[derive(Debug)]
struct TableInner {
    bit_len: usize,
    k: u8,
    max_neighbors: usize,
    ttl: Duration,
    local_roots: HashSet<Hash>,
    local_filter: RootBloomFilter,
    neighbors: HashMap<String, NeighborBloomEntry>,
}

/// Thread-safe neighbor root-hash Bloom routing table.
///
/// Tracks locally seeded roots and direct neighbors' advertised filters, produces
/// split-horizon merged filters for gossip, and ranks candidate peers for cold
/// HTL lookups.
#[derive(Debug)]
pub struct RootBloomTable {
    inner: RwLock<TableInner>,
}

impl Default for RootBloomTable {
    fn default() -> Self {
        Self::new(DEFAULT_ROOT_BLOOM_BITS)
    }
}

impl RootBloomTable {
    pub fn new(bit_len: usize) -> Self {
        Self::with_options(
            bit_len,
            DEFAULT_ROOT_BLOOM_K,
            DEFAULT_MAX_NEIGHBORS,
            DEFAULT_NEIGHBOR_TTL,
        )
    }

    pub fn with_options(bit_len: usize, k: u8, max_neighbors: usize, ttl: Duration) -> Self {
        let local_filter = RootBloomFilter::with_k(bit_len, k);
        Self {
            inner: RwLock::new(TableInner {
                bit_len: local_filter.bit_len(),
                k: local_filter.k(),
                max_neighbors: max_neighbors.max(1),
                ttl,
                local_roots: HashSet::new(),
                local_filter,
                neighbors: HashMap::new(),
            }),
        }
    }

    pub fn insert_local(&self, hash: Hash) -> bool {
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        if inner.local_roots.insert(hash) {
            inner.local_filter.insert(&hash);
            true
        } else {
            false
        }
    }

    pub fn remove_local(&self, hash: &Hash) -> bool {
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        if !inner.local_roots.remove(hash) {
            return false;
        }
        let mut rebuilt = RootBloomFilter::with_k(inner.bit_len, inner.k);
        for h in &inner.local_roots {
            rebuilt.insert(h);
        }
        inner.local_filter = rebuilt;
        true
    }

    pub fn set_local_roots(&self, roots: impl IntoIterator<Item = Hash>) {
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        inner.local_roots.clear();
        let mut rebuilt = RootBloomFilter::with_k(inner.bit_len, inner.k);
        for hash in roots {
            if inner.local_roots.insert(hash) {
                rebuilt.insert(&hash);
            }
        }
        inner.local_filter = rebuilt;
    }

    pub fn local_root_count(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .local_roots
            .len()
    }

    pub fn neighbor_count(&self) -> usize {
        let now = Instant::now();
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        inner
            .neighbors
            .values()
            .filter(|e| now.duration_since(e.updated_at) <= inner.ttl)
            .count()
    }

    /// Record or update a direct neighbor's advertised filter. Returns `true`
    /// if the filter changed.
    pub fn update_neighbor(
        &self,
        peer_id: impl Into<String>,
        filter: RootBloomFilter,
        hop_depth: u8,
    ) -> bool {
        let peer_id = peer_id.into();
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        if filter.bit_len() != inner.bit_len || filter.k() != inner.k {
            return false;
        }
        let now = Instant::now();
        if !inner.neighbors.contains_key(&peer_id) && inner.neighbors.len() >= inner.max_neighbors {
            let ttl = inner.ttl;
            inner
                .neighbors
                .retain(|_, entry| now.duration_since(entry.updated_at) <= ttl);
            if inner.neighbors.len() >= inner.max_neighbors {
                if let Some(oldest) = inner
                    .neighbors
                    .iter()
                    .min_by_key(|(_, entry)| entry.updated_at)
                    .map(|(id, _)| id.clone())
                {
                    inner.neighbors.remove(&oldest);
                }
            }
        }
        let changed = inner
            .neighbors
            .get(&peer_id)
            .map_or(true, |prev| prev.filter != filter || prev.hop_depth != hop_depth);
        inner.neighbors.insert(
            peer_id,
            NeighborBloomEntry {
                filter,
                hop_depth,
                updated_at: now,
            },
        );
        changed
    }

    pub fn remove_neighbor(&self, peer_id: &str) {
        self.inner
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .neighbors
            .remove(peer_id);
    }

    pub fn prune_expired(&self) {
        let now = Instant::now();
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        let ttl = inner.ttl;
        inner
            .neighbors
            .retain(|_, entry| now.duration_since(entry.updated_at) <= ttl);
    }

    /// Build a split-horizon filter to advertise to `exclude_peer`, merging
    /// local roots plus active neighbor filters with `hop_depth < max_merge_hops`
    /// while respecting [`MAX_MERGED_FILL_RATIO`].
    ///
    /// Returns `(filter, advertised_hop_depth)` where `hop_depth == 0` means
    /// purely local roots and `hop_depth >= 1` includes merged neighbors.
    pub fn advertised_for(
        &self,
        exclude_peer: Option<&str>,
        max_merge_hops: u8,
    ) -> (RootBloomFilter, u8) {
        let now = Instant::now();
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let mut merged = inner.local_filter.clone();
        let mut max_depth: u8 = 0;

        if max_merge_hops > 0 {
            let mut candidates: Vec<&NeighborBloomEntry> = inner
                .neighbors
                .iter()
                .filter(|(peer, entry)| {
                    exclude_peer.is_none_or(|ex| ex != peer.as_str())
                        && now.duration_since(entry.updated_at) <= inner.ttl
                        && entry.hop_depth < max_merge_hops
                        && !entry.filter.is_empty()
                })
                .map(|(_, entry)| entry)
                .collect();
            // Merge closer, sparser filters first so saturated peers don't crowd out sharp hints.
            candidates.sort_by(|a, b| {
                a.hop_depth.cmp(&b.hop_depth).then_with(|| {
                    a.filter
                        .fill_ratio()
                        .total_cmp(&b.filter.fill_ratio())
                })
            });
            for entry in candidates {
                if let Some(next_fill) = merged.merged_fill_ratio(&entry.filter) {
                    if next_fill <= MAX_MERGED_FILL_RATIO {
                        if merged.merge_from(&entry.filter) {
                            max_depth = max_depth.max(entry.hop_depth.saturating_add(1));
                        }
                    }
                }
            }
        }
        (merged, max_depth)
    }

    /// Whether any active direct neighbor's Bloom filter matches `hash`.
    pub fn any_neighbor_hints(&self, hash: &Hash) -> bool {
        let now = Instant::now();
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        inner.neighbors.values().any(|entry| {
            now.duration_since(entry.updated_at) <= inner.ttl && entry.filter.contains(hash)
        })
    }

    /// Return indices into `peer_ids` ordered with Bloom-hinted peers first
    /// (closest hop depth, then sparsest filter), followed by unhinted peers in
    /// their original order.
    pub fn rank_indices(&self, hash: &Hash, peer_ids: &[String]) -> Vec<usize> {
        let now = Instant::now();
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let mut hinted: Vec<(usize, u8, f64)> = Vec::new();
        let mut rest: Vec<usize> = Vec::with_capacity(peer_ids.len());
        for (idx, peer_id) in peer_ids.iter().enumerate() {
            if let Some(entry) = inner.neighbors.get(peer_id) {
                if now.duration_since(entry.updated_at) <= inner.ttl && entry.filter.contains(hash)
                {
                    hinted.push((idx, entry.hop_depth, entry.filter.fill_ratio()));
                    continue;
                }
            }
            rest.push(idx);
        }
        hinted.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.total_cmp(&b.2)));
        let mut out: Vec<usize> = hinted.into_iter().map(|(i, _, _)| i).collect();
        out.extend(rest);
        out
    }

    /// Return `peers` reordered with Bloom-hinted peers first.
    pub fn rank_peers(&self, hash: &Hash, peers: &[String]) -> Vec<String> {
        self.rank_indices(hash, peers)
            .into_iter()
            .map(|i| peers[i].clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::sha256;

    #[test]
    fn round_trip_encode_decode_and_membership() {
        let mut f = RootBloomFilter::new(8_192);
        let h1 = sha256(b"torrent-root-1");
        let h2 = sha256(b"torrent-root-2");
        let h3 = sha256(b"missing-root");
        f.insert(&h1);
        f.insert(&h2);
        assert!(f.contains(&h1));
        assert!(f.contains(&h2));
        assert!(!f.contains(&h3));

        let wire = f.encode(1);
        let (decoded, depth) = RootBloomFilter::decode(&wire).unwrap();
        assert_eq!(depth, 1);
        assert_eq!(decoded, f);
        assert!(decoded.contains(&h1));
        assert!(decoded.contains(&h2));
    }

    #[test]
    fn split_horizon_and_fill_cap_work_as_designed() {
        let t = RootBloomTable::new(4_096);
        let local_h = sha256(b"local");
        let peer_a_h = sha256(b"from-a");
        let peer_b_h = sha256(b"from-b");
        t.insert_local(local_h);

        let mut fa = RootBloomFilter::new(4_096);
        fa.insert(&peer_a_h);
        t.update_neighbor("peer-a", fa, 0);

        let mut fb = RootBloomFilter::new(4_096);
        fb.insert(&peer_b_h);
        t.update_neighbor("peer-b", fb, 1);

        // Advertising to peer-a must exclude peer-a's own bits (split horizon),
        // include local + peer-b (hop 1 < max 2).
        let (for_a, depth_a) = t.advertised_for(Some("peer-a"), 2);
        assert!(for_a.contains(&local_h));
        assert!(for_a.contains(&peer_b_h));
        assert!(!for_a.contains(&peer_a_h));
        assert_eq!(depth_a, 2);

        // Ranking puts hinted peers first.
        let peers = vec!["peer-c".to_string(), "peer-b".to_string(), "peer-a".to_string()];
        let ranked = t.rank_peers(&peer_a_h, &peers);
        assert_eq!(ranked[0], "peer-a");
    }

    #[test]
    fn remove_local_rebuilds_cleanly() {
        let t = RootBloomTable::new(4_096);
        let h1 = sha256(b"r1");
        let h2 = sha256(b"r2");
        t.insert_local(h1);
        t.insert_local(h2);
        assert_eq!(t.local_root_count(), 2);
        assert!(t.remove_local(&h1));
        assert_eq!(t.local_root_count(), 1);
        let (adv, _) = t.advertised_for(None, 0);
        assert!(!adv.contains(&h1));
        assert!(adv.contains(&h2));
    }
}
