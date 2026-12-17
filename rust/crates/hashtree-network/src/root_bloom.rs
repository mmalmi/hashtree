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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use hashtree_core::Hash;

/// FIPS TCP/datagram service port for `hashtree.bloom/1` neighbor root-hint exchange.
pub const ROOT_BLOOM_SERVICE_PORT: u16 = 39_022;
/// FIPS capability name for `hashtree.bloom/1`.
pub const ROOT_BLOOM_CAPABILITY: &str = "hashtree.bloom/1";

/// Wire magic for single-layer [`RootBloomFilter`] messages (`HTB1`).
pub const ROOT_BLOOM_MAGIC: &[u8; 4] = b"HTB1";
/// Wire magic for multi-layer attenuated [`RootBloomFilter`] messages (`HTB2`).
pub const ROOT_BLOOM_MULTI_MAGIC: &[u8; 4] = b"HTB2";
/// Wire header length: magic(4) + hop_depth/layer_count(1) + k(1) + flags(2) + bit_len(4).
pub const ROOT_BLOOM_HEADER_BYTES: usize = 12;

/// Default bit width: 131,072 bits = 16 KiB (~15,000 roots at ~1.5% FPR).
pub const DEFAULT_ROOT_BLOOM_BITS: usize = 131_072;
pub const MIN_ROOT_BLOOM_BITS: usize = 1_024;
pub const MAX_ROOT_BLOOM_BITS: usize = 524_288;
pub const DEFAULT_ROOT_BLOOM_K: u8 = 4;
pub const MAX_ROOT_BLOOM_K: u8 = 8;
/// Default attenuated Bloom horizon: layers `0..=3` (reaches 4 hops from every
/// seedbox without depth-poisoning or count-to-infinity cycles).
pub const DEFAULT_MAX_MERGE_HOPS: u8 = 3;
pub const MAX_ATTENUATED_LAYERS: usize = 8;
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

/// Compact Bloom filter over 32-byte SHA-256 [`Hash`]es backed by native `u64` words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootBloomFilter {
    bit_len: usize,
    k: u8,
    words: Vec<u64>,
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
            words: vec![0u64; clamped / 64],
        }
    }

    fn from_le_bytes(bit_len: usize, k: u8, payload: &[u8]) -> Self {
        let mut words = Vec::with_capacity(bit_len / 64);
        for chunk in payload.chunks_exact(8) {
            words.push(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        Self { bit_len, k, words }
    }

    fn write_le_bytes(&self, out: &mut Vec<u8>) {
        for &w in &self.words {
            out.extend_from_slice(&w.to_le_bytes());
        }
    }

    pub fn bit_len(&self) -> usize {
        self.bit_len
    }

    pub fn k(&self) -> u8 {
        self.k
    }

    pub fn byte_len(&self) -> usize {
        self.words.len() * 8
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.byte_len());
        self.write_le_bytes(&mut out);
        out
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|&w| w == 0)
    }

    pub fn ones(&self) -> usize {
        let mut total = 0usize;
        for &w in &self.words {
            total += w.count_ones() as usize;
        }
        total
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
            self.words[bit >> 6] |= 1u64 << (bit & 63);
        }
    }

    pub fn contains(&self, hash: &Hash) -> bool {
        let pos = self.bit_positions(hash);
        pos[..self.k as usize]
            .iter()
            .all(|&bit| (self.words[bit >> 6] & (1u64 << (bit & 63))) != 0)
    }

    /// Bitwise-OR `other` into `self` if dimensions match. Returns `true` if
    /// any bit changed.
    pub fn merge_from(&mut self, other: &Self) -> bool {
        if self.bit_len != other.bit_len || self.k != other.k {
            return false;
        }
        let mut changed = false;
        for (dst, &src) in self.words.iter_mut().zip(other.words.iter()) {
            let next = *dst | src;
            if next != *dst {
                *dst = next;
                changed = true;
            }
        }
        changed
    }

    /// Bitwise-OR `other` into `self` and return `(changed, new_ones)` in one pass.
    fn merge_from_counted(&mut self, other: &Self) -> (bool, usize) {
        if self.bit_len != other.bit_len || self.k != other.k {
            return (false, self.ones());
        }
        let mut changed = false;
        let mut ones = 0usize;
        for (dst, &src) in self.words.iter_mut().zip(other.words.iter()) {
            let next = *dst | src;
            if next != *dst {
                *dst = next;
                changed = true;
            }
            ones += next.count_ones() as usize;
        }
        (changed, ones)
    }

    /// Compute the fill ratio that would result from merging `other` into `self`
    /// without mutating `self`.
    pub fn merged_fill_ratio(&self, other: &Self) -> Option<f64> {
        if self.bit_len != other.bit_len || self.k != other.k {
            return None;
        }
        let mut ones = 0usize;
        for (&a, &b) in self.words.iter().zip(other.words.iter()) {
            ones += (a | b).count_ones() as usize;
        }
        Some(ones as f64 / self.bit_len as f64)
    }

    pub fn encode(&self, hop_depth: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(ROOT_BLOOM_HEADER_BYTES + self.byte_len());
        out.extend_from_slice(ROOT_BLOOM_MAGIC);
        out.push(hop_depth);
        out.push(self.k);
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&(self.bit_len as u32).to_be_bytes());
        self.write_le_bytes(&mut out);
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
        Ok((Self::from_le_bytes(bit_len, k, payload), hop_depth))
    }

    /// Encode multiple attenuated hop layers into a single `HTB2` frame.
    /// Empty layers are omitted; an empty slice encodes a compact 12-byte frame.
    pub fn encode_layers(
        bit_len: usize,
        k: u8,
        layers: &[(u8, RootBloomFilter)],
    ) -> Vec<u8> {
        let non_empty: Vec<&(u8, RootBloomFilter)> = layers
            .iter()
            .filter(|(_, f)| f.bit_len == bit_len && f.k == k && !f.is_empty())
            .take(MAX_ATTENUATED_LAYERS)
            .collect();
        let entry_bytes = 1 + (bit_len / 8);
        let mut out = Vec::with_capacity(ROOT_BLOOM_HEADER_BYTES + non_empty.len() * entry_bytes);
        out.extend_from_slice(ROOT_BLOOM_MULTI_MAGIC);
        out.push(non_empty.len() as u8);
        out.push(k);
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&(bit_len as u32).to_be_bytes());
        for (depth, filter) in non_empty {
            out.push(*depth);
            filter.write_le_bytes(&mut out);
        }
        out
    }

    /// Decode either an `HTB2` multi-layer attenuated frame or a legacy `HTB1` single-layer frame.
    pub fn decode_layers(raw: &[u8]) -> Result<Vec<(u8, Self)>, RootBloomError> {
        if raw.len() < ROOT_BLOOM_HEADER_BYTES {
            return Err(RootBloomError::Truncated);
        }
        if &raw[0..4] == ROOT_BLOOM_MAGIC {
            let (filter, depth) = Self::decode(raw)?;
            return Ok(if filter.is_empty() {
                Vec::new()
            } else {
                vec![(depth, filter)]
            });
        }
        if &raw[0..4] != ROOT_BLOOM_MULTI_MAGIC {
            return Err(RootBloomError::BadMagic);
        }
        let layer_count = raw[4] as usize;
        let k = raw[5];
        let bit_len = u32::from_be_bytes(raw[8..12].try_into().unwrap()) as usize;
        if !(MIN_ROOT_BLOOM_BITS..=MAX_ROOT_BLOOM_BITS).contains(&bit_len)
            || !bit_len.is_power_of_two()
            || k == 0
            || k > MAX_ROOT_BLOOM_K
            || layer_count > MAX_ATTENUATED_LAYERS
        {
            return Err(RootBloomError::InvalidParams { bit_len, k });
        }
        let byte_len = bit_len / 8;
        let expected = layer_count * (1 + byte_len);
        let payload = &raw[ROOT_BLOOM_HEADER_BYTES..];
        if payload.len() != expected {
            return Err(RootBloomError::LengthMismatch {
                expected,
                actual: payload.len(),
            });
        }
        let mut out = Vec::with_capacity(layer_count);
        let mut offset = 0usize;
        for _ in 0..layer_count {
            let depth = payload[offset];
            offset += 1;
            let filter = Self::from_le_bytes(bit_len, k, &payload[offset..offset + byte_len]);
            offset += byte_len;
            out.push((depth, filter));
        }
        Ok(out)
    }
}

#[derive(Clone, Debug)]
struct NeighborLayer {
    depth: u8,
    filter: RootBloomFilter,
    ones: usize,
}

#[derive(Clone, Debug)]
struct NeighborBloomEntry {
    layers: Vec<NeighborLayer>,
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
    generation: AtomicU64,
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
            generation: AtomicU64::new(1),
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

    /// Monotonic generation bumped strictly when local roots or active neighbor
    /// layers actually change (used to suppress redundant idle Bloom gossip).
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Whether `peer_id` currently contributes any active non-empty neighbor layers
    /// (when `false`, split-horizon exclusion for `peer_id` is a no-op).
    pub fn has_neighbor_layers(&self, peer_id: &str) -> bool {
        let now = Instant::now();
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        inner.neighbors.get(peer_id).is_some_and(|entry| {
            now.duration_since(entry.updated_at) <= inner.ttl && !entry.layers.is_empty()
        })
    }

    pub fn insert_local(&self, hash: Hash) -> bool {
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        if inner.local_roots.insert(hash) {
            inner.local_filter.insert(&hash);
            self.generation.fetch_add(1, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Insert `hash` into the local Bloom filter only if it is not already present
    /// and the current local filter fill ratio is strictly below `max_fill_ratio`.
    /// Prevents relay-cached leaf chunks from saturating the root Bloom filter.
    pub fn insert_local_if_below_fill(&self, hash: Hash, max_fill_ratio: f64) -> bool {
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        if inner.local_roots.contains(&hash) {
            return false;
        }
        if inner.local_filter.fill_ratio() >= max_fill_ratio {
            return false;
        }
        inner.local_roots.insert(hash);
        inner.local_filter.insert(&hash);
        self.generation.fetch_add(1, Ordering::Release);
        true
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
        self.generation.fetch_add(1, Ordering::Release);
        true
    }

    pub fn set_local_roots(&self, roots: impl IntoIterator<Item = Hash>) {
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        let next_set: HashSet<Hash> = roots.into_iter().collect();
        if next_set == inner.local_roots {
            return;
        }
        let mut rebuilt = RootBloomFilter::with_k(inner.bit_len, inner.k);
        for hash in &next_set {
            rebuilt.insert(hash);
        }
        inner.local_roots = next_set;
        inner.local_filter = rebuilt;
        self.generation.fetch_add(1, Ordering::Release);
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

    /// Record or update a direct neighbor's single-layer advertised filter.
    /// Returns `true` if the stored layers changed.
    pub fn update_neighbor(
        &self,
        peer_id: impl Into<String>,
        filter: RootBloomFilter,
        hop_depth: u8,
    ) -> bool {
        if filter.is_empty() {
            self.update_neighbor_layers(peer_id, Vec::new())
        } else {
            self.update_neighbor_layers(peer_id, vec![(hop_depth, filter)])
        }
    }

    /// Record or replace a direct neighbor's attenuated hop layers (`depth -> filter`).
    /// Returns `true` if the neighbor's layer set changed.
    pub fn update_neighbor_layers(
        &self,
        peer_id: impl Into<String>,
        layers: Vec<(u8, RootBloomFilter)>,
    ) -> bool {
        let peer_id = peer_id.into();
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        let mut normalized: Vec<NeighborLayer> = Vec::with_capacity(layers.len());
        for (depth, filter) in layers.into_iter().take(MAX_ATTENUATED_LAYERS) {
            if filter.bit_len() != inner.bit_len || filter.k() != inner.k {
                continue;
            }
            let ones = filter.ones();
            if ones == 0 {
                continue;
            }
            if let Some(existing) = normalized.iter_mut().find(|l| l.depth == depth) {
                existing.filter.merge_from(&filter);
                existing.ones = existing.filter.ones();
            } else {
                normalized.push(NeighborLayer {
                    depth,
                    filter,
                    ones,
                });
            }
        }
        normalized.sort_by_key(|l| l.depth);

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

        let changed = match inner.neighbors.get(&peer_id) {
            None => !normalized.is_empty(),
            Some(prev) => {
                prev.layers.len() != normalized.len()
                    || prev
                        .layers
                        .iter()
                        .zip(normalized.iter())
                        .any(|(a, b)| a.depth != b.depth || a.ones != b.ones || a.filter != b.filter)
            }
        };
        inner.neighbors.insert(
            peer_id,
            NeighborBloomEntry {
                layers: normalized,
                updated_at: now,
            },
        );
        if changed {
            self.generation.fetch_add(1, Ordering::Release);
        }
        changed
    }

    pub fn remove_neighbor(&self, peer_id: &str) {
        if self
            .inner
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .neighbors
            .remove(peer_id)
            .is_some()
        {
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

    pub fn prune_expired(&self) {
        let now = Instant::now();
        let mut inner = self.inner.write().unwrap_or_else(|p| p.into_inner());
        let before = inner.neighbors.len();
        let ttl = inner.ttl;
        inner
            .neighbors
            .retain(|_, entry| now.duration_since(entry.updated_at) <= ttl);
        if inner.neighbors.len() != before {
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

    /// Build attenuated split-horizon hop layers (`depth = 0..=max_merge_hops`)
    /// to advertise to `exclude_peer`.
    ///
    /// Layer `0` is strictly local roots. Each layer `d >= 1` merges ONLY
    /// active neighbors' `d - 1` layers (excluding `exclude_peer`) up to
    /// [`MAX_MERGED_FILL_RATIO`]. Because layer `d` depends exclusively on
    /// layer `d - 1`, cycles can never poison shallower hop depths or trigger
    /// count-to-infinity collapse.
    pub fn advertised_layers_for(
        &self,
        exclude_peer: Option<&str>,
        max_merge_hops: u8,
    ) -> Vec<(u8, RootBloomFilter)> {
        let now = Instant::now();
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let max_depth = (max_merge_hops as usize).min(MAX_ATTENUATED_LAYERS - 1);
        let max_ones = ((inner.bit_len as f64) * MAX_MERGED_FILL_RATIO).floor() as usize;
        let mut out: Vec<(u8, RootBloomFilter)> = Vec::with_capacity(max_depth + 1);

        if !inner.local_filter.is_empty() {
            out.push((0, inner.local_filter.clone()));
        }
        for target_depth in 1..=max_depth {
            let src_depth = (target_depth - 1) as u8;
            let mut candidates: Vec<&NeighborLayer> = inner
                .neighbors
                .iter()
                .filter(|(peer, entry)| {
                    exclude_peer.is_none_or(|ex| ex != peer.as_str())
                        && now.duration_since(entry.updated_at) <= inner.ttl
                })
                .filter_map(|(_, entry)| entry.layers.iter().find(|l| l.depth == src_depth))
                .collect();
            if candidates.is_empty() {
                continue;
            }
            // Merge sparsest neighbor filters first so dense peers never crowd out sharp hints.
            candidates.sort_by_key(|l| l.ones);
            let mut merged = RootBloomFilter::with_k(inner.bit_len, inner.k);
            let mut merged_ones = 0usize;
            for layer in candidates {
                if merged_ones.saturating_add(layer.ones) <= max_ones {
                    let (_, next_ones) = merged.merge_from_counted(&layer.filter);
                    merged_ones = next_ones;
                } else if let Some(next_fill) = merged.merged_fill_ratio(&layer.filter) {
                    if next_fill <= MAX_MERGED_FILL_RATIO && merged.merge_from(&layer.filter) {
                        merged_ones = (next_fill * (inner.bit_len as f64)).round() as usize;
                    }
                }
            }
            if merged_ones > 0 {
                out.push((target_depth as u8, merged));
            }
        }
        out
    }

    /// Encode split-horizon attenuated layers into a single `HTB2` wire frame.
    pub fn encode_advertised_for(&self, exclude_peer: Option<&str>, max_merge_hops: u8) -> Vec<u8> {
        let (bit_len, k) = {
            let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
            (inner.bit_len, inner.k)
        };
        let layers = self.advertised_layers_for(exclude_peer, max_merge_hops);
        RootBloomFilter::encode_layers(bit_len, k, &layers)
    }

    /// Build a single collapsed split-horizon filter (union of attenuated layers
    /// `0..=max_merge_hops` bounded by [`MAX_MERGED_FILL_RATIO`]). Prefer
    /// [`Self::advertised_layers_for`] for multihop gossip so each hop preserves
    /// exact shortest-path gradient without count-to-infinity.
    pub fn advertised_for(
        &self,
        exclude_peer: Option<&str>,
        max_merge_hops: u8,
    ) -> (RootBloomFilter, u8) {
        let (bit_len, k) = {
            let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
            (inner.bit_len, inner.k)
        };
        let layers = self.advertised_layers_for(exclude_peer, max_merge_hops);
        let max_ones = ((bit_len as f64) * MAX_MERGED_FILL_RATIO).floor() as usize;
        let mut merged = RootBloomFilter::with_k(bit_len, k);
        let mut merged_ones = 0usize;
        let mut max_depth = 0u8;
        for (depth, filter) in layers {
            let ones = filter.ones();
            if depth == 0 {
                merged = filter;
                merged_ones = ones;
                continue;
            }
            if merged_ones.saturating_add(ones) <= max_ones {
                if merged.merge_from(&filter) {
                    merged_ones = merged.ones();
                    max_depth = max_depth.max(depth);
                }
            } else if let Some(next_fill) = merged.merged_fill_ratio(&filter) {
                if next_fill <= MAX_MERGED_FILL_RATIO && merged.merge_from(&filter) {
                    merged_ones = (next_fill * (bit_len as f64)).round() as usize;
                    max_depth = max_depth.max(depth);
                }
            }
        }
        (merged, max_depth)
    }

    /// Whether any active direct neighbor's Bloom layers match `hash`.
    pub fn any_neighbor_hints(&self, hash: &Hash) -> bool {
        let now = Instant::now();
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        inner.neighbors.values().any(|entry| {
            now.duration_since(entry.updated_at) <= inner.ttl
                && entry.layers.iter().any(|l| l.filter.contains(hash))
        })
    }

    /// Return indices into `peer_ids` ordered with Bloom-hinted peers first
    /// (shallowest matching hop layer first, then sparsest layer), followed by
    /// unhinted peers in their original order.
    pub fn rank_indices(&self, hash: &Hash, peer_ids: &[String]) -> Vec<usize> {
        let now = Instant::now();
        let inner = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let mut hinted: Vec<(usize, u8, usize)> = Vec::new();
        let mut rest: Vec<usize> = Vec::with_capacity(peer_ids.len());
        for (idx, peer_id) in peer_ids.iter().enumerate() {
            if let Some(entry) = inner.neighbors.get(peer_id) {
                if now.duration_since(entry.updated_at) <= inner.ttl {
                    // Layers are sorted by ascending depth: first match is strictly shortest hop!
                    if let Some(hit) = entry.layers.iter().find(|l| l.filter.contains(hash)) {
                        hinted.push((idx, hit.depth, hit.ones));
                        continue;
                    }
                }
            }
            rest.push(idx);
        }
        hinted.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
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

    #[test]
    fn attenuated_layers_round_trip_and_resist_cycle_depth_poisoning() {
        let a = RootBloomTable::new(4_096);
        let b = RootBloomTable::new(4_096);
        let c = RootBloomTable::new(4_096);
        let h_a = sha256(b"seed-at-a");
        let h_c = sha256(b"seed-at-c");
        a.insert_local(h_a);
        c.insert_local(h_c);

        // Ring A <-> B <-> C <-> A: run 6 gossip rounds with max_merge_hops = 3.
        let nodes = [&a, &b, &c];
        let names = ["a", "b", "c"];
        let adj = [[1usize, 2], [0, 2], [0, 1]];
        for _ in 0..6 {
            let mut inbox: Vec<Vec<(usize, Vec<(u8, RootBloomFilter)>)>> = vec![Vec::new(); 3];
            for u in 0..3 {
                for &v in &adj[u] {
                    let wire = nodes[u].encode_advertised_for(Some(names[v]), 3);
                    let decoded = RootBloomFilter::decode_layers(&wire).unwrap();
                    inbox[v].push((u, decoded));
                }
            }
            for (v, updates) in inbox.into_iter().enumerate() {
                for (u, layers) in updates {
                    nodes[v].update_neighbor_layers(names[u], layers);
                }
            }
        }

        // B is directly adjacent to A (depth 0) AND C (depth 0), while distant cycles
        // advertise deeper layers: B must STILL rank A first for h_a and C first for h_c!
        let ranked_a = b.rank_peers(&h_a, &["c".into(), "a".into()]);
        assert_eq!(ranked_a[0], "a");
        let ranked_c = b.rank_peers(&h_c, &["a".into(), "c".into()]);
        assert_eq!(ranked_c[0], "c");
    }

    #[test]
    fn insert_local_if_below_fill_caps_relay_cache_fill() {
        let t = RootBloomTable::new(1_024);
        let mut inserted = 0usize;
        for i in 0..1_000u32 {
            let h = sha256(&i.to_le_bytes());
            if t.insert_local_if_below_fill(h, 0.35) {
                inserted += 1;
            }
        }
        assert!(inserted > 0 && inserted < 300, "inserted={inserted}");
        // Re-inserting an existing root is a no-op returning false.
        assert!(!t.insert_local_if_below_fill(sha256(&0u32.to_le_bytes()), 0.35));
        let (adv, _) = t.advertised_for(None, 0);
        assert!(
            adv.fill_ratio() <= 0.36,
            "fill ratio exceeded cap: {}",
            adv.fill_ratio()
        );
    }
}
