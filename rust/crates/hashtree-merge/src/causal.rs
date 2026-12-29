//! Causal multi-writer path merge for hashtree snapshots.
//!
//! Each authorized writer publishes a snapshot carrying its causal root
//! metadata (`seq`, `parents`, `observed`) plus its file entries and explicit
//! tombstones. Merging computes the maximal causal frontier per path so the
//! result is deterministic, idempotent, and independent of snapshot arrival
//! order:
//!
//! - Unauthorized writers (not in `authorized_writers`) are ignored.
//! - Causal descendants supersede ancestors regardless of wall-clock skew.
//! - Identical content written concurrently converges without conflict.
//! - Concurrent divergent writes produce a `CausalConflictKind::WriteWrite`
//!   record with all non-dominated versions in canonical order.
//! - Causal tombstones suppress observed writes; concurrent write + delete
//!   produces a `CausalConflictKind::WriteDelete` record and preserves any
//!   suppressed write in `suppressed_entries` for recovery.
//! - `local_only` bookkeeping roots fill in paths absent from source roots
//!   without competing against source writes or tombstones.

use std::collections::{BTreeMap, BTreeSet};

/// Reserved top-level directory for hashtree structural metadata.
pub const META_DIR: &str = ".hashtree";
/// Reserved entry path for per-writer causal root metadata.
pub const ROOT_META_PATH: &str = ".hashtree/root.json";
/// Reserved path prefix for explicit deletion tombstones.
pub const TOMBSTONE_PREFIX: &str = ".hashtree/tombstones";
/// Reserved path prefix for durable conflict provenance records.
pub const CONFLICTS_PREFIX: &str = ".hashtree/conflicts";

/// Direct parent root referenced by a causal snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CausalParent {
    pub writer_id: String,
    pub seq: u64,
    pub root_cid: String,
}

/// Latest root a writer had observed from another writer when publishing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CausalObservation {
    pub seq: u64,
    pub root_cid: String,
}

/// Causal identity and ancestry metadata for one writer snapshot root.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CausalRootRef {
    pub root_cid: String,
    /// Unix-seconds publication time; used for display and legacy fallback
    /// ordering when causal ancestry is unknown or concurrent.
    pub published_at: i64,
    /// Monotonic per-writer sequence number (`0` means legacy / non-causal).
    pub seq: u64,
    pub parents: Vec<CausalParent>,
    pub observed: BTreeMap<String, CausalObservation>,
    /// Bookkeeping snapshot that only fills paths absent from normal roots.
    pub local_only: bool,
}

impl CausalRootRef {
    #[must_use]
    pub fn legacy(root_cid: impl Into<String>, published_at: i64) -> Self {
        Self {
            root_cid: root_cid.into(),
            published_at,
            seq: 0,
            parents: Vec::new(),
            observed: BTreeMap::new(),
            local_only: false,
        }
    }

    #[must_use]
    pub fn is_causal(&self) -> bool {
        self.seq > 0 || !self.parents.is_empty() || !self.observed.is_empty()
    }
}

/// One file/entry contribution inside a writer's snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CausalEntry {
    pub path: String,
    /// Content-addressed blob or chunk-tree hash.
    pub hash: [u8; 32],
    pub size: u64,
    /// Optional plaintext/canonical whole-content SHA-256 hash used to detect
    /// identical content across distinct encrypted CIDs.
    pub content_hash: Option<[u8; 32]>,
    pub modified_at: Option<i64>,
}

impl CausalEntry {
    #[must_use]
    pub fn identity_hash(&self) -> [u8; 32] {
        self.content_hash.unwrap_or(self.hash)
    }
}

/// Explicit deletion marker inside a writer's snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CausalTombstone {
    pub path: String,
    pub tombstoned_at: i64,
}

/// Snapshot contributed by one writer to a causal multi-writer merge.
#[derive(Debug, Clone)]
pub struct CausalSnapshot<'a> {
    pub writer_id: &'a str,
    pub root: &'a CausalRootRef,
    pub entries: &'a [CausalEntry],
    pub tombstones: &'a [CausalTombstone],
}

/// Causal ordering between two writer snapshot roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootRelation {
    Same,
    LeftDescends,
    RightDescends,
    Concurrent,
}

/// Winning live entry in a causal merge result.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MergedCausalEntry {
    pub path: String,
    pub hash: [u8; 32],
    pub size: u64,
    pub content_hash: Option<[u8; 32]>,
    pub modified_at: Option<i64>,
    pub source_writer_id: String,
    pub published_at: i64,
}

/// Winning entry suppressed by a tombstone, retained with tombstone provenance
/// so callers can surface recovery copies or resolve path-kind replacements.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SuppressedCausalEntry {
    pub entry: MergedCausalEntry,
    pub tombstone_writer_id: String,
    pub tombstone_root: CausalRootRef,
    pub tombstoned_at: i64,
}

/// Winning tombstone for a path with source-root provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MergedCausalTombstone {
    pub path: String,
    pub tombstoned_at: i64,
    pub source_writer_id: String,
    pub source_root: CausalRootRef,
}

/// Classification of a concurrent causal conflict on a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum CausalConflictKind {
    WriteWrite,
    WriteDelete,
}

/// Entry-producing side of a conflicted path.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CausalConflictEntry {
    pub writer_id: String,
    pub seq: u64,
    pub root_cid: String,
    pub published_at: i64,
    pub content_hash: String,
    pub content_cid_hash: String,
    pub size: u64,
    pub modified_at: Option<i64>,
}

/// Tombstone-producing side of a conflicted path.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CausalConflictTombstone {
    pub writer_id: String,
    pub seq: u64,
    pub root_cid: String,
    pub tombstoned_at: i64,
}

/// Provenance for a conflicted path.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CausalConflict {
    pub path: String,
    pub kind: CausalConflictKind,
    pub entries: Vec<CausalConflictEntry>,
    pub tombstone: Option<CausalConflictTombstone>,
}

/// Complete deterministic output of a causal multi-writer merge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CausalMergeResult {
    pub entries: Vec<MergedCausalEntry>,
    pub suppressed_entries: Vec<SuppressedCausalEntry>,
    pub tombstones: Vec<MergedCausalTombstone>,
    pub suppressed_paths: Vec<String>,
    pub conflicts: Vec<String>,
    pub conflict_details: Vec<CausalConflict>,
}

/// Encode a logical path into its `.hashtree/tombstones/<path>` location.
#[must_use]
pub fn tombstone_path(path: &str) -> String {
    let trimmed = path.trim_matches('/');
    format!("{TOMBSTONE_PREFIX}/{trimmed}")
}

/// Decode a `.hashtree/tombstones/<path>` location back into its logical path.
#[must_use]
pub fn original_path_from_tombstone(path: &str) -> Option<&str> {
    path.strip_prefix(TOMBSTONE_PREFIX)
        .and_then(|rest| rest.strip_prefix('/'))
}

/// Compare causal root references by their block identity.
///
/// A full encrypted CID (`<64-hex-hash>:<64-hex-key>`) matches its public
/// hash-only form (`<64-hex-hash>`) so ancestry metadata does not need to
/// disclose decryption keys.
#[must_use]
pub fn cid_identity_matches(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    match (parse_cid_hash_hex(left), parse_cid_hash_hex(right)) {
        (Some(lh), Some(rh)) => lh.eq_ignore_ascii_case(rh),
        _ => false,
    }
}

fn parse_cid_hash_hex(cid: &str) -> Option<&str> {
    let (hash, key) = match cid.split_once(':') {
        Some((h, k)) => (h, Some(k)),
        None => (cid, None),
    };
    if !is_hex_64(hash) {
        return None;
    }
    if let Some(k) = key {
        if !is_hex_64(k) {
            return None;
        }
    }
    Some(hash)
}

fn is_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Return whether a causal reference `(seq, cid)` covers `(candidate_seq, candidate_cid)`.
///
/// An observation of an earlier publication cannot cover a later one that
/// reused the same tree while advancing causal observations.
#[must_use]
pub fn root_reference_covers(seq: u64, cid: &str, candidate_seq: u64, candidate_cid: &str) -> bool {
    if seq == 0 || candidate_seq == 0 || seq == candidate_seq {
        cid_identity_matches(cid, candidate_cid)
    } else {
        seq > candidate_seq
    }
}

/// Compute the causal relationship between two snapshot roots.
#[must_use]
pub fn causal_relation(
    left_writer: &str,
    left: &CausalRootRef,
    right_writer: &str,
    right: &CausalRootRef,
) -> RootRelation {
    if left_writer == right_writer && left.seq > 0 && right.seq > 0 && left.seq != right.seq {
        return if left.seq > right.seq {
            RootRelation::LeftDescends
        } else {
            RootRelation::RightDescends
        };
    }
    if cid_identity_matches(&left.root_cid, &right.root_cid) {
        return RootRelation::Same;
    }
    let left_descends = root_observes(left_writer, left, right_writer, right);
    let right_descends = root_observes(right_writer, right, left_writer, left);
    match (left_descends, right_descends) {
        (true, false) => RootRelation::LeftDescends,
        (false, true) => RootRelation::RightDescends,
        _ => RootRelation::Concurrent,
    }
}

fn root_observes(
    newer_writer: &str,
    newer_root: &CausalRootRef,
    candidate_writer: &str,
    candidate_root: &CausalRootRef,
) -> bool {
    if cid_identity_matches(&newer_root.root_cid, &candidate_root.root_cid) {
        return true;
    }
    if newer_writer == candidate_writer
        && newer_root.seq > 0
        && candidate_root.seq > 0
        && newer_root.seq > candidate_root.seq
    {
        return true;
    }
    if newer_root.parents.iter().any(|parent| {
        parent.writer_id == candidate_writer
            && root_reference_covers(
                parent.seq,
                &parent.root_cid,
                candidate_root.seq,
                &candidate_root.root_cid,
            )
    }) {
        return true;
    }
    newer_root
        .observed
        .get(candidate_writer)
        .is_some_and(|obs| {
            root_reference_covers(
                obs.seq,
                &obs.root_cid,
                candidate_root.seq,
                &candidate_root.root_cid,
            )
        })
}

#[derive(Debug, Clone, Copy)]
struct WriteCandidate<'a> {
    entry: &'a CausalEntry,
    writer_id: &'a str,
    root: &'a CausalRootRef,
}

impl WriteCandidate<'_> {
    fn merged_entry(&self) -> MergedCausalEntry {
        MergedCausalEntry {
            path: self.entry.path.clone(),
            hash: self.entry.hash,
            size: self.entry.size,
            content_hash: self.entry.content_hash,
            modified_at: self.entry.modified_at,
            source_writer_id: self.writer_id.to_string(),
            published_at: self.root.published_at,
        }
    }

    fn conflict_side(&self) -> CausalConflictEntry {
        CausalConflictEntry {
            writer_id: self.writer_id.to_string(),
            seq: self.root.seq,
            root_cid: self.root.root_cid.clone(),
            published_at: self.root.published_at,
            content_hash: hex_encode(&self.entry.identity_hash()),
            content_cid_hash: hex_encode(&self.entry.hash),
            size: self.entry.size,
            modified_at: self.entry.modified_at,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TombstoneCandidate<'a> {
    tombstoned_at: i64,
    writer_id: &'a str,
    root: &'a CausalRootRef,
}

fn hex_encode(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn entry_identity_matches(left: &CausalEntry, right: &CausalEntry) -> bool {
    left.size == right.size && left.identity_hash() == right.identity_hash()
}

fn cmp_write_fallback(left: &WriteCandidate<'_>, right: &WriteCandidate<'_>) -> std::cmp::Ordering {
    left.root
        .published_at
        .cmp(&right.root.published_at)
        .then_with(|| left.writer_id.cmp(right.writer_id))
        .then_with(|| left.root.seq.cmp(&right.root.seq))
        .then_with(|| left.root.root_cid.cmp(&right.root.root_cid))
        .then_with(|| left.entry.identity_hash().cmp(&right.entry.identity_hash()))
}

fn cmp_tombstone_fallback(
    left: &TombstoneCandidate<'_>,
    right: &TombstoneCandidate<'_>,
) -> std::cmp::Ordering {
    left.tombstoned_at
        .cmp(&right.tombstoned_at)
        .then_with(|| left.writer_id.cmp(right.writer_id))
        .then_with(|| left.root.seq.cmp(&right.root.seq))
        .then_with(|| left.root.root_cid.cmp(&right.root.root_cid))
}

fn write_maximal_frontier<'a>(candidates: &[WriteCandidate<'a>]) -> Vec<WriteCandidate<'a>> {
    let mut frontier = Vec::with_capacity(candidates.len());
    for (i, cand) in candidates.iter().enumerate() {
        let dominated = candidates.iter().enumerate().any(|(j, other)| {
            i != j
                && matches!(
                    causal_relation(other.writer_id, other.root, cand.writer_id, cand.root),
                    RootRelation::LeftDescends
                )
        });
        if !dominated {
            frontier.push(*cand);
        }
    }
    frontier
}

fn tombstone_maximal_frontier<'a>(
    candidates: &[TombstoneCandidate<'a>],
) -> Vec<TombstoneCandidate<'a>> {
    let mut frontier = Vec::with_capacity(candidates.len());
    for (i, cand) in candidates.iter().enumerate() {
        let dominated = candidates.iter().enumerate().any(|(j, other)| {
            i != j
                && matches!(
                    causal_relation(other.writer_id, other.root, cand.writer_id, cand.root),
                    RootRelation::LeftDescends
                )
        });
        if !dominated {
            frontier.push(*cand);
        }
    }
    frontier
}

fn tombstone_suppresses_write(
    tombstone: &TombstoneCandidate<'_>,
    write: &WriteCandidate<'_>,
) -> bool {
    // A path-kind barrier coexists with its own replacement entry in the exact
    // root that authored it; it suppresses older roots, never its own entry.
    if tombstone.writer_id == write.writer_id
        && cid_identity_matches(&tombstone.root.root_cid, &write.root.root_cid)
    {
        return false;
    }
    match causal_relation(
        tombstone.writer_id,
        tombstone.root,
        write.writer_id,
        write.root,
    ) {
        RootRelation::Same | RootRelation::LeftDescends => true,
        RootRelation::RightDescends => false,
        RootRelation::Concurrent => tombstone.tombstoned_at >= write.root.published_at,
    }
}

fn insert_conflict_entry(entries: &mut Vec<CausalConflictEntry>, entry: CausalConflictEntry) {
    if !entries.iter().any(|e| {
        e.writer_id == entry.writer_id
            && e.seq == entry.seq
            && e.root_cid == entry.root_cid
            && e.content_hash == entry.content_hash
    }) {
        entries.push(entry);
        entries.sort_by(|a, b| {
            a.writer_id
                .cmp(&b.writer_id)
                .then(a.seq.cmp(&b.seq))
                .then(a.root_cid.cmp(&b.root_cid))
                .then(a.content_hash.cmp(&b.content_hash))
        });
    }
}

/// Merge causal multi-writer snapshots restricted to `authorized_writers`.
///
/// The merge computes the maximal causal frontier per path, making the output
/// commutative, associative, and idempotent across snapshot arrival orders.
#[must_use]
pub fn merge_causal_snapshots(
    authorized_writers: &[&str],
    snapshots: &[CausalSnapshot<'_>],
) -> CausalMergeResult {
    let allow: BTreeSet<&str> = authorized_writers.iter().copied().collect();

    let mut normal_writes: BTreeMap<&str, Vec<WriteCandidate<'_>>> = BTreeMap::new();
    let mut normal_tombstones: BTreeMap<&str, Vec<TombstoneCandidate<'_>>> = BTreeMap::new();
    let mut local_writes: BTreeMap<&str, Vec<WriteCandidate<'_>>> = BTreeMap::new();
    let mut local_tombstones: BTreeMap<&str, Vec<TombstoneCandidate<'_>>> = BTreeMap::new();

    for snap in snapshots {
        if !allow.contains(snap.writer_id) {
            continue;
        }
        let target_writes = if snap.root.local_only {
            &mut local_writes
        } else {
            &mut normal_writes
        };
        for entry in snap.entries {
            target_writes
                .entry(entry.path.as_str())
                .or_default()
                .push(WriteCandidate {
                    entry,
                    writer_id: snap.writer_id,
                    root: snap.root,
                });
        }
        let target_tombstones = if snap.root.local_only {
            &mut local_tombstones
        } else {
            &mut normal_tombstones
        };
        for tomb in snap.tombstones {
            target_tombstones
                .entry(tomb.path.as_str())
                .or_default()
                .push(TombstoneCandidate {
                    tombstoned_at: tomb.tombstoned_at,
                    writer_id: snap.writer_id,
                    root: snap.root,
                });
        }
    }

    // Resolve maximal causal frontier for normal writes and tombstones.
    let mut winning_writes: BTreeMap<&str, WriteCandidate<'_>> = BTreeMap::new();
    let mut conflicts: BTreeSet<String> = BTreeSet::new();
    let mut conflict_details: BTreeMap<String, CausalConflict> = BTreeMap::new();

    for (&path, candidates) in &normal_writes {
        let frontier = write_maximal_frontier(candidates);
        let Some(&winner) = frontier.iter().max_by(|a, b| cmp_write_fallback(a, b)) else {
            continue;
        };
        winning_writes.insert(path, winner);

        // Record WriteWrite conflict iff >=2 causal frontier members disagree on content.
        let causal_frontier: Vec<&WriteCandidate<'_>> =
            frontier.iter().filter(|c| c.root.is_causal()).collect();
        let has_divergent_causal = causal_frontier.len() >= 2
            && causal_frontier
                .iter()
                .skip(1)
                .any(|c| !entry_identity_matches(c.entry, causal_frontier[0].entry));
        if has_divergent_causal {
            let mut entries = Vec::new();
            for c in &causal_frontier {
                insert_conflict_entry(&mut entries, c.conflict_side());
            }
            conflicts.insert(path.to_string());
            conflict_details.insert(
                path.to_string(),
                CausalConflict {
                    path: path.to_string(),
                    kind: CausalConflictKind::WriteWrite,
                    entries,
                    tombstone: None,
                },
            );
        }
    }

    let mut winning_tombstones: BTreeMap<&str, TombstoneCandidate<'_>> = BTreeMap::new();
    for (&path, candidates) in &normal_tombstones {
        let frontier = tombstone_maximal_frontier(candidates);
        if let Some(&winner) = frontier.iter().max_by(|a, b| cmp_tombstone_fallback(a, b)) {
            winning_tombstones.insert(path, winner);
        }
    }

    // Local-only roots fill only paths absent from normal source roots.
    for (&path, candidates) in &local_writes {
        if !winning_writes.contains_key(path) && !winning_tombstones.contains_key(path) {
            let frontier = write_maximal_frontier(candidates);
            if let Some(&winner) = frontier.iter().max_by(|a, b| cmp_write_fallback(a, b)) {
                winning_writes.insert(path, winner);
            }
        }
    }
    for (&path, candidates) in &local_tombstones {
        if !winning_writes.contains_key(path) && !winning_tombstones.contains_key(path) {
            let frontier = tombstone_maximal_frontier(candidates);
            if let Some(&winner) = frontier.iter().max_by(|a, b| cmp_tombstone_fallback(a, b)) {
                winning_tombstones.insert(path, winner);
            }
        }
    }

    let mut result = CausalMergeResult::default();
    for (&path, write) in &winning_writes {
        let tombstone = winning_tombstones.get(path);
        if let Some(tomb) = tombstone {
            let is_write_delete_conflict = write.root.is_causal()
                && tomb.root.is_causal()
                && !write.root.local_only
                && !tomb.root.local_only
                && matches!(
                    causal_relation(write.writer_id, write.root, tomb.writer_id, tomb.root),
                    RootRelation::Concurrent
                );
            if is_write_delete_conflict {
                let tombstone_belongs_to_conflicting_write =
                    conflict_details.get(path).is_some_and(|detail| {
                        detail.entries.iter().any(|e| {
                            e.writer_id == tomb.writer_id
                                && cid_identity_matches(&e.root_cid, &tomb.root.root_cid)
                        })
                    });
                if !tombstone_belongs_to_conflicting_write {
                    conflicts.insert(path.to_string());
                    let detail = conflict_details.entry(path.to_string()).or_insert_with(|| {
                        CausalConflict {
                            path: path.to_string(),
                            kind: CausalConflictKind::WriteDelete,
                            entries: Vec::new(),
                            tombstone: None,
                        }
                    });
                    detail.kind = CausalConflictKind::WriteDelete;
                    insert_conflict_entry(&mut detail.entries, write.conflict_side());
                    detail.tombstone = Some(CausalConflictTombstone {
                        writer_id: tomb.writer_id.to_string(),
                        seq: tomb.root.seq,
                        root_cid: tomb.root.root_cid.clone(),
                        tombstoned_at: tomb.tombstoned_at,
                    });
                }
            }
        }

        if let Some(tomb) = tombstone.filter(|t| tombstone_suppresses_write(t, write)) {
            result.suppressed_entries.push(SuppressedCausalEntry {
                entry: write.merged_entry(),
                tombstone_writer_id: tomb.writer_id.to_string(),
                tombstone_root: tomb.root.clone(),
                tombstoned_at: tomb.tombstoned_at,
            });
            result.suppressed_paths.push(path.to_string());
        } else {
            result.entries.push(write.merged_entry());
        }
    }

    for (&path, tomb) in &winning_tombstones {
        result.tombstones.push(MergedCausalTombstone {
            path: path.to_string(),
            tombstoned_at: tomb.tombstoned_at,
            source_writer_id: tomb.writer_id.to_string(),
            source_root: tomb.root.clone(),
        });
        if !winning_writes.contains_key(path) {
            result.suppressed_paths.push(path.to_string());
        }
    }

    result.suppressed_paths.sort();
    result.suppressed_paths.dedup();
    result.conflicts = conflicts.into_iter().collect();
    result.conflict_details = conflict_details.into_values().collect();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn causal_root(
        root_cid: &str,
        published_at: i64,
        seq: u64,
        observed: &[(&str, u64, &str)],
    ) -> CausalRootRef {
        CausalRootRef {
            root_cid: root_cid.into(),
            published_at,
            seq,
            parents: Vec::new(),
            observed: observed
                .iter()
                .map(|(w, s, c)| {
                    (
                        (*w).to_string(),
                        CausalObservation {
                            seq: *s,
                            root_cid: (*c).to_string(),
                        },
                    )
                })
                .collect(),
            local_only: false,
        }
    }

    fn entry(path: &str, hash_byte: u8, size: u64) -> CausalEntry {
        CausalEntry {
            path: path.into(),
            hash: [hash_byte; 32],
            size,
            content_hash: None,
            modified_at: None,
        }
    }

    fn entry_with_content_hash(
        path: &str,
        cid_hash_byte: u8,
        content_hash_byte: u8,
        size: u64,
    ) -> CausalEntry {
        CausalEntry {
            path: path.into(),
            hash: [cid_hash_byte; 32],
            size,
            content_hash: Some([content_hash_byte; 32]),
            modified_at: None,
        }
    }

    fn tomb(path: &str, tombstoned_at: i64) -> CausalTombstone {
        CausalTombstone {
            path: path.into(),
            tombstoned_at,
        }
    }

    #[test]
    fn encrypted_cid_matches_hash_only_reference() {
        let hash = "31".repeat(32);
        let key = "77".repeat(32);
        let full = format!("{hash}:{key}");
        assert!(cid_identity_matches(&full, &hash));
        assert!(cid_identity_matches(&full, &hash.to_uppercase()));
        assert!(!cid_identity_matches(&full, &"32".repeat(32)));
    }

    #[test]
    fn causal_descendant_beats_older_clock_without_conflict() {
        let ra = causal_root("cid-a", 300, 1, &[]);
        let rb = causal_root("cid-b", 100, 1, &[("dev-a", 1, "cid-a")]);
        let ea = [entry("x", 1, 1)];
        let eb = [entry("x", 2, 1)];
        let merged = merge_causal_snapshots(
            &["dev-a", "dev-b"],
            &[
                CausalSnapshot {
                    writer_id: "dev-a",
                    root: &ra,
                    entries: &ea,
                    tombstones: &[],
                },
                CausalSnapshot {
                    writer_id: "dev-b",
                    root: &rb,
                    entries: &eb,
                    tombstones: &[],
                },
            ],
        );
        assert_eq!(merged.entries.len(), 1);
        assert_eq!(merged.entries[0].source_writer_id, "dev-b");
        assert_eq!(merged.entries[0].hash, [2; 32]);
        assert!(merged.conflicts.is_empty());
    }

    #[test]
    fn three_way_resolution_is_order_independent_and_clears_conflict() {
        let r1 = causal_root("cid-1", 100, 1, &[]);
        let r2 = causal_root("cid-2", 200, 1, &[]);
        let r3 = causal_root("cid-3", 300, 1, &[("w1", 1, "cid-1"), ("w2", 1, "cid-2")]);
        let e1 = [entry("plan/1", 1, 10)];
        let e2 = [entry("plan/1", 2, 12)];
        let e3 = [entry("plan/1", 3, 14)];

        let s1 = CausalSnapshot {
            writer_id: "w1",
            root: &r1,
            entries: &e1,
            tombstones: &[],
        };
        let s2 = CausalSnapshot {
            writer_id: "w2",
            root: &r2,
            entries: &e2,
            tombstones: &[],
        };
        let s3 = CausalSnapshot {
            writer_id: "w3",
            root: &r3,
            entries: &e3,
            tombstones: &[],
        };

        let a = merge_causal_snapshots(&["w1", "w2", "w3"], &[s1.clone(), s2.clone(), s3.clone()]);
        let b = merge_causal_snapshots(&["w1", "w2", "w3"], &[s3, s2, s1]);
        assert_eq!(a, b);
        assert_eq!(a.entries.len(), 1);
        assert_eq!(a.entries[0].source_writer_id, "w3");
        assert!(a.conflicts.is_empty());
        assert!(a.conflict_details.is_empty());
    }

    #[test]
    fn concurrent_same_content_hash_converges_without_conflict() {
        let ra = causal_root("cid-a", 100, 1, &[]);
        let rb = causal_root("cid-b", 200, 1, &[]);
        let ea = [entry_with_content_hash("x", 1, 9, 1024)];
        let eb = [entry_with_content_hash("x", 2, 9, 1024)];
        let merged = merge_causal_snapshots(
            &["dev-a", "dev-b"],
            &[
                CausalSnapshot {
                    writer_id: "dev-a",
                    root: &ra,
                    entries: &ea,
                    tombstones: &[],
                },
                CausalSnapshot {
                    writer_id: "dev-b",
                    root: &rb,
                    entries: &eb,
                    tombstones: &[],
                },
            ],
        );
        assert_eq!(merged.entries.len(), 1);
        assert!(merged.conflicts.is_empty());
    }

    #[test]
    fn concurrent_divergent_writes_record_canonical_conflict_in_any_order() {
        let ra = causal_root("cid-a", 100, 1, &[]);
        let rb = causal_root("cid-b", 200, 1, &[]);
        let ea = [entry("x", 1, 1)];
        let eb = [entry("x", 2, 1)];
        let sa = CausalSnapshot {
            writer_id: "dev-a",
            root: &ra,
            entries: &ea,
            tombstones: &[],
        };
        let sb = CausalSnapshot {
            writer_id: "dev-b",
            root: &rb,
            entries: &eb,
            tombstones: &[],
        };
        let forward = merge_causal_snapshots(&["dev-a", "dev-b"], &[sa.clone(), sb.clone()]);
        let reverse = merge_causal_snapshots(&["dev-a", "dev-b"], &[sb, sa]);
        assert_eq!(forward, reverse);
        assert_eq!(forward.conflicts, vec!["x"]);
        assert_eq!(
            forward.conflict_details[0].kind,
            CausalConflictKind::WriteWrite
        );
        assert_eq!(forward.conflict_details[0].entries.len(), 2);
        assert_eq!(forward.conflict_details[0].entries[0].writer_id, "dev-a");
        assert_eq!(forward.conflict_details[0].entries[1].writer_id, "dev-b");
    }

    #[test]
    fn concurrent_write_delete_records_conflict_and_preserves_suppressed_entry() {
        let ra = causal_root("cid-a", 100, 1, &[]);
        let rb = causal_root("cid-b", 200, 1, &[]);
        let ea = [entry("x", 1, 1)];
        let tb = [tomb("x", 200)];
        let merged = merge_causal_snapshots(
            &["dev-a", "dev-b"],
            &[
                CausalSnapshot {
                    writer_id: "dev-a",
                    root: &ra,
                    entries: &ea,
                    tombstones: &[],
                },
                CausalSnapshot {
                    writer_id: "dev-b",
                    root: &rb,
                    entries: &[],
                    tombstones: &tb,
                },
            ],
        );
        assert!(merged.entries.is_empty());
        assert_eq!(merged.suppressed_entries.len(), 1);
        assert_eq!(merged.suppressed_entries[0].entry.source_writer_id, "dev-a");
        assert_eq!(merged.suppressed_paths, vec!["x"]);
        assert_eq!(merged.conflicts, vec!["x"]);
        assert_eq!(
            merged.conflict_details[0].kind,
            CausalConflictKind::WriteDelete
        );
        assert_eq!(
            merged.conflict_details[0]
                .tombstone
                .as_ref()
                .unwrap()
                .writer_id,
            "dev-b"
        );
    }

    #[test]
    fn unauthorized_writer_and_local_only_semantics() {
        let ra = causal_root("cid-a", 100, 1, &[]);
        let revil = causal_root("cid-evil", 999, 9, &[]);
        let mut rlocal = causal_root("cid-local", 500, 1, &[]);
        rlocal.local_only = true;
        let ea = [entry("shared", 1, 1)];
        let eevil = [entry("shared", 9, 1)];
        let elocal = [entry("shared", 5, 1), entry("only-local", 6, 2)];

        let merged = merge_causal_snapshots(
            &["dev-a", "dev-local"],
            &[
                CausalSnapshot {
                    writer_id: "dev-a",
                    root: &ra,
                    entries: &ea,
                    tombstones: &[],
                },
                CausalSnapshot {
                    writer_id: "dev-evil",
                    root: &revil,
                    entries: &eevil,
                    tombstones: &[],
                },
                CausalSnapshot {
                    writer_id: "dev-local",
                    root: &rlocal,
                    entries: &elocal,
                    tombstones: &[],
                },
            ],
        );
        assert_eq!(merged.entries.len(), 2);
        assert_eq!(merged.entries[0].path, "only-local");
        assert_eq!(merged.entries[0].source_writer_id, "dev-local");
        assert_eq!(merged.entries[1].path, "shared");
        assert_eq!(merged.entries[1].source_writer_id, "dev-a");
        assert!(merged.conflicts.is_empty());
    }

    #[test]
    fn tombstone_path_round_trip() {
        assert_eq!(tombstone_path("a/b.txt"), ".hashtree/tombstones/a/b.txt");
        assert_eq!(
            original_path_from_tombstone(".hashtree/tombstones/a/b.txt"),
            Some("a/b.txt")
        );
        assert_eq!(original_path_from_tombstone("a/b.txt"), None);
    }
}
