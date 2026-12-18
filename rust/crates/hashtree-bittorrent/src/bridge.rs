//! Trustless BitTorrent <-> Hashtree / FIPS bridge for v2, hybrid, and v1 torrents.
//!
//! - **v2 & hybrid torrents (`btmh`)**: Zero-mapper deterministic SHA-256 raw-blob tree.
//!   - Raw bencoded `info` dict stored at `info_hash_v2 = SHA256(raw_info_bytes)`.
//!   - Each non-empty file's BEP 52 SHA-256 Merkle tree stored directly as raw blobs:
//!     16 KiB raw leaf blocks at `SHA256(block)` and 64-byte internal `left || right` nodes
//!     at `SHA256(left || right)`, rooted at `pieces_root`.
//!   - Supports partial piece/file sharing from piece 0 using authenticated uncle paths.
//! - **v1-only torrents (`btih`)**: WoT-ranked NIP-35 `kind: 2003` hints (`btinfo:<sha256>` +
//!   full `htree:<nhash>` or partial `htree-file` with optional boundary `edge_blob`), strictly
//!   verified via `SHA1(raw_info) == btih` (auto-upgrading to v2 if hybrid) and per-piece
//!   SHA-1 verification (rejecting & blacklisting lying mappers immediately).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::future::try_join_all;
use futures::stream::{self, TryStreamExt};
use hashtree_core::{
    from_hex, nhash_decode, to_hex, Cid, DirEntry, HashTree, HashTreeConfig, LinkType, Store,
};
use serde::{Deserialize, Serialize};
use sha1::{Digest as _, Sha1};

use crate::merkle::{
    compute_merkle_root_recording, merkle_pad_hash, sha256_bytes, FileMerkleVerifier,
    MERKLE_BLOCK_SIZE, ZERO_HASH,
};
use crate::metainfo::{parse_info_dict, PureMetadata};
use crate::{Error, Result, Snapshot, MAX_METADATA_BYTES, MAX_READ_BYTES};

/// Maximum size of a v1 boundary `edge_blob` (`4 + prefix + suffix`, at most two 16 MiB pieces).
pub const MAX_V1_EDGE_BLOB_BYTES: usize = 2 * MAX_READ_BYTES + 4;
/// Maximum number of NIP-35 `htree-file` tags accepted from a single event.
pub const MAX_FILE_HINTS_PER_EVENT: usize = 64;
/// Default cap on candidate v1 NIP-35 mirror hints probed before falling back to BitTorrent.
pub const DEFAULT_MAX_HINT_CANDIDATES: usize = 3;
/// Parallel raw-blob fetch window during BEP 52 Merkle range reads.
const V2_FETCH_CONCURRENCY: usize = 16;

fn next_pow2(n: usize) -> usize {
    if n <= 1 {
        1
    } else {
        n.next_power_of_two()
    }
}

fn log2_pow2(n: usize) -> u32 {
    debug_assert!(n.is_power_of_two());
    n.trailing_zeros()
}

fn verify_raw_blob(expected: &[u8; 32], bytes: &[u8]) -> Result<()> {
    if &sha256_bytes(bytes) != expected {
        return Err(Error::Content);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// BEP 52 v2 / Hybrid deterministic raw-blob Hashtree bridge
// ---------------------------------------------------------------------------

/// Store a v2 or hybrid torrent's raw bencoded `info` dict as a raw Hashtree blob at `info_hash_v2`.
pub async fn store_v2_info<S: Store>(store: &S, meta: &PureMetadata) -> Result<[u8; 32]> {
    let Some(v2) = meta.info_hash_v2 else {
        return Err(Error::Invalid(
            "torrent metadata does not have a BEP 52 v2 infohash".into(),
        ));
    };
    if meta.raw_info_bytes.is_empty() || meta.raw_info_bytes.len() > MAX_METADATA_BYTES {
        return Err(Error::Invalid("invalid raw info dict length".into()));
    }
    if sha256_bytes(&meta.raw_info_bytes) != v2 {
        return Err(Error::Invalid(
            "raw info dict SHA-256 does not match info_hash_v2".into(),
        ));
    }
    store.put(v2, meta.raw_info_bytes.clone()).await?;
    Ok(v2)
}

/// Fetch and cryptographically verify a v2 or hybrid torrent's raw `info` dict directly from
/// a Hashtree `Store` using only `info_hash_v2` (zero Nostr mapping events required).
pub async fn fetch_verified_v2_info<S: Store>(
    store: &S,
    info_hash_v2: [u8; 32],
) -> Result<Option<PureMetadata>> {
    let Some(raw) = store.get(&info_hash_v2).await? else {
        return Ok(None);
    };
    if raw.is_empty() || raw.len() > MAX_METADATA_BYTES {
        return Err(Error::Content);
    }
    verify_raw_blob(&info_hash_v2, &raw)?;
    let meta = parse_info_dict(&raw, None, Some(info_hash_v2))?;
    Ok(Some(meta))
}

/// Build and store all non-padding 64-byte BEP 52 internal Merkle nodes (`left || right`)
/// above `block_hashes`, returning `pieces_root`.
///
/// If `expected_pieces_root` is provided, verifies equality BEFORE writing any blobs to `store`.
pub async fn store_v2_merkle_nodes<S: Store>(
    store: &S,
    block_hashes: &[[u8; 32]],
    expected_pieces_root: Option<[u8; 32]>,
) -> Result<[u8; 32]> {
    if block_hashes.is_empty() {
        return Err(Error::Invalid(
            "cannot build v2 Merkle tree for empty file".into(),
        ));
    }
    let leaf_count = next_pow2(block_hashes.len());
    let mut nodes = HashMap::new();
    let root = compute_merkle_root_recording(block_hashes, leaf_count, ZERO_HASH, &mut nodes)?;
    if let Some(exp) = expected_pieces_root {
        if root != exp {
            return Err(Error::Invalid(
                "computed BEP 52 pieces_root does not match expected root".into(),
            ));
        }
    }
    for (parent, (left, right)) in nodes {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&left);
        buf.extend_from_slice(&right);
        store.put(parent, buf).await?;
    }
    Ok(root)
}

/// Store a complete non-empty file as deterministic BEP 52 raw Hashtree blobs:
/// 16 KiB raw leaf blocks at `SHA256(block)` + 64-byte internal Merkle nodes up to `pieces_root`.
pub async fn store_v2_file_blobs<S: Store>(
    store: &S,
    file_data: &[u8],
    expected_pieces_root: Option<[u8; 32]>,
) -> Result<[u8; 32]> {
    if file_data.is_empty() {
        return Err(Error::Invalid(
            "empty file has no BEP 52 pieces_root".into(),
        ));
    }
    let num_blocks = file_data.len().div_ceil(MERKLE_BLOCK_SIZE);
    let mut block_hashes = Vec::with_capacity(num_blocks);
    for chunk in file_data.chunks(MERKLE_BLOCK_SIZE) {
        block_hashes.push(sha256_bytes(chunk));
    }
    let root = store_v2_merkle_nodes(store, &block_hashes, expected_pieces_root).await?;
    for (chunk, hash) in file_data.chunks(MERKLE_BLOCK_SIZE).zip(block_hashes) {
        store.put(hash, chunk.to_vec()).await?;
    }
    Ok(root)
}

/// Store a single verified BEP 52 piece (its 16 KiB leaf blocks, its internal subtree nodes,
/// and any authenticated ancestor nodes cached on `verifier` up to `pieces_root`) so partial
/// downloaders immediately share verified pieces over FIPS from piece 0.
pub async fn store_v2_piece_blobs<S: Store>(
    store: &S,
    verifier: &FileMerkleVerifier,
    rel_piece: usize,
    piece_data: &[u8],
) -> Result<[u8; 32]> {
    if piece_data.is_empty() || piece_data.len() > verifier.piece_length {
        return Err(Error::Invalid("invalid v2 piece byte length".into()));
    }
    let mut block_hashes = Vec::with_capacity(piece_data.len().div_ceil(MERKLE_BLOCK_SIZE));
    for chunk in piece_data.chunks(MERKLE_BLOCK_SIZE) {
        block_hashes.push(sha256_bytes(chunk));
    }
    let leaf_count = if verifier.needs_piece_layer {
        verifier.blocks_per_piece
    } else {
        next_pow2(block_hashes.len())
    };
    let mut subtree_nodes = HashMap::new();
    let piece_hash =
        compute_merkle_root_recording(&block_hashes, leaf_count, ZERO_HASH, &mut subtree_nodes)?;
    if let Some(expected) = verifier.piece_hash(rel_piece) {
        if piece_hash != expected {
            return Err(Error::Content);
        }
    }
    for (chunk, hash) in piece_data.chunks(MERKLE_BLOCK_SIZE).zip(block_hashes) {
        store.put(hash, chunk.to_vec()).await?;
    }
    for (parent, (left, right)) in subtree_nodes {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&left);
        buf.extend_from_slice(&right);
        store.put(parent, buf).await?;
    }
    for (&parent, &(left, right)) in verifier.verified_internal_nodes() {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&left);
        buf.extend_from_slice(&right);
        store.put(parent, buf).await?;
    }
    Ok(piece_hash)
}

/// Stream a single file from a `Snapshot` into deterministic BEP 52 raw Hashtree blobs without
/// buffering the whole file in RAM.
pub async fn store_v2_file_from_snapshot<S: Store>(
    store: &S,
    snapshot: &Snapshot,
    file_index: usize,
    expected_pieces_root: Option<[u8; 32]>,
) -> Result<[u8; 32]> {
    let file = snapshot
        .files()
        .get(file_index)
        .ok_or_else(|| Error::Invalid(format!("unknown snapshot file index {file_index}")))?
        .clone();
    if file.size == 0 {
        return Err(Error::Invalid(
            "empty snapshot file has no pieces_root".into(),
        ));
    }
    let chunk_read = 64 * MERKLE_BLOCK_SIZE; // 1 MiB exact multiple of 16 KiB
    let mut block_hashes =
        Vec::with_capacity(file.size.div_ceil(MERKLE_BLOCK_SIZE as u64) as usize);
    let mut pos = 0u64;
    while pos < file.size {
        let len = (file.size - pos).min(chunk_read as u64) as usize;
        let bytes = snapshot.source.read(file.index, pos, len).await?;
        if bytes.len() != len {
            return Err(Error::Content);
        }
        for block in bytes.chunks(MERKLE_BLOCK_SIZE) {
            let h = sha256_bytes(block);
            store.put(h, block.to_vec()).await?;
            block_hashes.push(h);
        }
        pos += len as u64;
    }
    store_v2_merkle_nodes(store, &block_hashes, expected_pieces_root).await
}

/// Populate all deterministic BEP 52 raw blobs (`info_hash_v2` info dict + every non-empty file's
/// 16 KiB leaf blocks and 64-byte Merkle nodes) for a v2 or hybrid torrent from a local `Snapshot`.
pub async fn store_v2_torrent_from_snapshot<S: Store>(
    store: &S,
    snapshot: &Snapshot,
    meta: &PureMetadata,
) -> Result<[u8; 32]> {
    let v2 = store_v2_info(store, meta).await?;
    // A snapshot may be sorted by joined path while a hybrid uses path components.
    let by_path: HashMap<_, _> = meta.files.iter().map(|f| (f.path.as_str(), f)).collect();
    for snap_file in snapshot.files() {
        if snap_file.size == 0 {
            continue;
        }
        if snap_file.path.split('/').nth(1) == Some(".pad") {
            continue;
        }
        let file = by_path
            .get(snap_file.path.as_str())
            .copied()
            .or_else(|| {
                if snapshot.files().len() == 1 && meta.files.len() == 1 {
                    meta.files.first()
                } else {
                    None
                }
            })
            .filter(|f| f.length == snap_file.size)
            .ok_or_else(|| Error::Invalid("snapshot file does not match torrent".into()))?;
        let expected_root = file.pieces_root;
        store_v2_file_from_snapshot(store, snapshot, snap_file.index, expected_root).await?;
    }
    Ok(v2)
}

/// Populate BEP 52 raw blobs for an entire v2 or hybrid torrent from an existing Hashtree `Cid`
/// (either a single file or a directory matching `meta.files`).
pub async fn store_v2_torrent_from_cid<S: Store + 'static>(
    store: Arc<S>,
    cid: &Cid,
    meta: &PureMetadata,
    allow_plaintext: bool,
) -> Result<[u8; 32]> {
    let snap = Snapshot::new(store.clone(), cid.clone(), &meta.name, allow_plaintext).await?;
    store_v2_torrent_from_snapshot(store.as_ref(), &snap, meta).await
}

/// Read an authenticated byte range `[start, end_inclusive]` from a BEP 52 v2/hybrid file's
/// deterministic raw-blob Merkle tree stored in `store`.
///
/// Returns:
/// - `Ok(Some(bytes))` when all required Merkle nodes and 16 KiB leaf blocks exist and verify.
/// - `Ok(None)` on a clean cache/peer miss (caller should fall back to BitTorrent).
/// - `Err(Error::Content)` if any fetched blob fails SHA-256 or structural length verification.
pub async fn read_v2_file_range<S: Store>(
    store: &S,
    pieces_root: [u8; 32],
    file_length: u64,
    start: u64,
    end_inclusive: u64,
) -> Result<Option<Vec<u8>>> {
    if file_length == 0 {
        return Err(Error::Invalid(
            "cannot read range from empty v2 file".into(),
        ));
    }
    if start > end_inclusive || end_inclusive >= file_length {
        return Err(Error::Invalid("v2 read range out of bounds".into()));
    }
    let out_len_u64 = end_inclusive - start + 1;
    if out_len_u64 > MAX_READ_BYTES as u64 {
        return Err(Error::Invalid("v2 read range exceeds 16 MiB limit".into()));
    }
    let out_len = out_len_u64 as usize;

    let num_blocks = file_length.div_ceil(MERKLE_BLOCK_SIZE as u64) as usize;
    let tree_leaves = next_pow2(num_blocks);
    let num_layers = log2_pow2(tree_leaves);

    if num_layers == 0 {
        // Single-block file (<= 16 KiB): raw leaf blob lives directly at pieces_root.
        let Some(blob) = store.get(&pieces_root).await? else {
            return Ok(None);
        };
        if blob.len() as u64 != file_length {
            return Err(Error::Content);
        }
        verify_raw_blob(&pieces_root, &blob)?;
        return Ok(Some(
            blob[start as usize..=(end_inclusive as usize)].to_vec(),
        ));
    }

    let first_block = (start / MERKLE_BLOCK_SIZE as u64) as usize;
    let last_block = (end_inclusive / MERKLE_BLOCK_SIZE as u64) as usize;

    // Walk level-by-level from root (`layer = num_layers`) down to leaf hashes (`layer = 0`).
    let mut frontier: Vec<(usize, [u8; 32])> = vec![(0, pieces_root)];
    for layer in (1..=num_layers).rev() {
        let child_span = 1usize << (layer - 1);
        let child_pad = merkle_pad_hash(layer - 1);
        let mut next_frontier = Vec::new();

        for chunk in frontier.chunks(V2_FETCH_CONCURRENCY) {
            let futs = chunk.iter().map(|&(_, hash)| async move {
                let got = store.get(&hash).await?;
                Ok::<Option<Vec<u8>>, Error>(got)
            });
            let results = try_join_all(futs).await?;
            for (&(node_idx, expected_hash), maybe_bytes) in chunk.iter().zip(results) {
                let Some(bytes) = maybe_bytes else {
                    return Ok(None);
                };
                if bytes.len() != 64 {
                    return Err(Error::Content);
                }
                verify_raw_blob(&expected_hash, &bytes)?;
                let mut left = [0u8; 32];
                let mut right = [0u8; 32];
                left.copy_from_slice(&bytes[0..32]);
                right.copy_from_slice(&bytes[32..64]);

                for (child_idx, child_hash) in [(node_idx * 2, left), (node_idx * 2 + 1, right)] {
                    let c_start = child_idx * child_span;
                    let c_end = c_start + child_span - 1;
                    if c_end < first_block || c_start > last_block {
                        continue;
                    }
                    if c_start < num_blocks && child_hash == child_pad {
                        return Err(Error::Content);
                    }
                    next_frontier.push((child_idx, child_hash));
                }
            }
        }
        frontier = next_frontier;
    }

    if frontier.len() != last_block - first_block + 1 {
        return Err(Error::Content);
    }

    // Fetch required 16 KiB raw leaf blocks in parallel windows and verify each SHA-256 + length.
    let mut out = Vec::with_capacity(out_len);
    for chunk in frontier.chunks(V2_FETCH_CONCURRENCY) {
        let futs = chunk.iter().map(|&(_, hash)| async move {
            let got = store.get(&hash).await?;
            Ok::<Option<Vec<u8>>, Error>(got)
        });
        let results = try_join_all(futs).await?;
        for (&(block_idx, expected_hash), maybe_bytes) in chunk.iter().zip(results) {
            let Some(bytes) = maybe_bytes else {
                return Ok(None);
            };
            let block_start = (block_idx as u64) * (MERKLE_BLOCK_SIZE as u64);
            let expected_len = (file_length - block_start).min(MERKLE_BLOCK_SIZE as u64) as usize;
            if bytes.len() != expected_len {
                return Err(Error::Content);
            }
            verify_raw_blob(&expected_hash, &bytes)?;

            let slice_start = start.saturating_sub(block_start) as usize;
            let slice_end =
                ((end_inclusive + 1).saturating_sub(block_start) as usize).min(bytes.len());
            out.extend_from_slice(&bytes[slice_start..slice_end]);
        }
    }

    if out.len() != out_len {
        return Err(Error::Content);
    }
    Ok(Some(out))
}

/// Stream a verified BEP 52 v2/hybrid file directly from raw blobs in `read_store` into a
/// Hashtree `HashTree` (`write_config`). Returns `Ok(None)` if any raw blob is missing.
pub async fn materialize_v2_file_to_hashtree<R: Store + Send + Sync + 'static, W: Store>(
    read_store: Arc<R>,
    pieces_root: [u8; 32],
    file_length: u64,
    write_config: HashTreeConfig<W>,
) -> Result<Option<(Cid, u64)>> {
    let tree = HashTree::new(write_config);
    materialize_v2_file_into(read_store, pieces_root, file_length, &tree).await
}

async fn materialize_v2_file_into<R: Store + Send + Sync + 'static, W: Store>(
    read_store: Arc<R>,
    pieces_root: [u8; 32],
    file_length: u64,
    tree: &HashTree<W>,
) -> Result<Option<(Cid, u64)>> {
    if file_length == 0 {
        let (cid, size) = tree.put_file(&[]).await?;
        return Ok(Some((cid, size)));
    }
    // Probe first range before streaming so a clean miss returns Ok(None) immediately.
    let first_end = (file_length - 1).min((MERKLE_BLOCK_SIZE as u64) - 1);
    if read_v2_file_range(read_store.as_ref(), pieces_root, file_length, 0, first_end)
        .await?
        .is_none()
    {
        return Ok(None);
    }

    let chunk_size: u64 = 1024 * 1024;
    let missing_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let missing_clone = missing_flag.clone();
    let s = stream::try_unfold(0u64, move |offset| {
        let store = read_store.clone();
        let missing = missing_clone.clone();
        async move {
            if offset >= file_length {
                return Ok::<_, std::io::Error>(None);
            }
            let end = (offset + chunk_size - 1).min(file_length - 1);
            match read_v2_file_range(store.as_ref(), pieces_root, file_length, offset, end).await {
                Ok(Some(bytes)) => Ok(Some((bytes, end + 1))),
                Ok(None) => {
                    missing.store(true, std::sync::atomic::Ordering::Relaxed);
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "missing v2 raw blob",
                    ))
                }
                Err(e) => Err(std::io::Error::other(e)),
            }
        }
    })
    .into_async_read();
    futures::pin_mut!(s);
    match tree.put_stream(s).await {
        Ok((cid, size)) => Ok(Some((cid, size))),
        Err(_) if missing_flag.load(std::sync::atomic::Ordering::Relaxed) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Materialize all files of a v2 or hybrid torrent from raw BEP 52 blobs into a Hashtree directory
/// (or single file), returning `Ok(None)` on any missing raw blob.
pub async fn materialize_v2_all_to_hashtree<R: Store + Send + Sync + 'static, W: Store>(
    read_store: Arc<R>,
    meta: &PureMetadata,
    write_config: HashTreeConfig<W>,
) -> Result<Option<(Cid, u64)>> {
    if !meta.is_v2_or_hybrid() {
        return Err(Error::Invalid(
            "metadata is not a v2 or hybrid torrent".into(),
        ));
    }
    let tree = HashTree::new(write_config);
    if !meta.is_multi_file && meta.files.len() == 1 {
        let f = &meta.files[0];
        if f.length == 0 {
            let (cid, size) = tree.put_file(&[]).await?;
            return Ok(Some((cid, size)));
        }
        let root = f
            .pieces_root
            .ok_or_else(|| Error::Invalid("v2 file missing pieces_root".into()))?;
        return materialize_v2_file_into(read_store, root, f.length, &tree).await;
    }

    let mut by_dir: HashMap<String, Vec<DirEntry>> = HashMap::new();
    let mut total_size = 0u64;
    let strip_prefix = format!("{}/", meta.name);
    for f in &meta.files {
        let (cid, size) = if f.length == 0 {
            tree.put_file(&[]).await?
        } else {
            let root = f
                .pieces_root
                .ok_or_else(|| Error::Invalid("v2 file missing pieces_root".into()))?;
            let Some(res) =
                materialize_v2_file_into(read_store.clone(), root, f.length, &tree).await?
            else {
                return Ok(None);
            };
            res
        };
        total_size += size;
        let rel = f.path.strip_prefix(&strip_prefix).unwrap_or(&f.path);
        let (dir_path, file_name) = match rel.rsplit_once('/') {
            Some((d, n)) => (d.to_string(), n.to_string()),
            None => (String::new(), rel.to_string()),
        };
        by_dir
            .entry(dir_path)
            .or_default()
            .push(DirEntry::from_cid(file_name, &cid).with_size(size));
    }

    let mut dirs: Vec<String> = by_dir.keys().cloned().collect();
    let mut ancestors = HashSet::new();
    for d in &dirs {
        let mut cur = d.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            ancestors.insert(parent.to_string());
            cur = parent;
        }
        if !d.is_empty() {
            ancestors.insert(String::new());
        }
    }
    for a in ancestors {
        by_dir.entry(a).or_default();
    }
    dirs = by_dir.keys().cloned().collect();
    dirs.sort_by(|a, b| {
        b.matches('/')
            .count()
            .cmp(&a.matches('/').count())
            .then_with(|| b.len().cmp(&a.len()))
    });

    let mut dir_cids: HashMap<String, (Cid, u64)> = HashMap::new();
    for d in dirs {
        let mut entries = by_dir.remove(&d).unwrap_or_default();
        let sub_keys: Vec<String> = dir_cids
            .keys()
            .filter(|k| {
                if d.is_empty() {
                    !k.is_empty() && !k.contains('/')
                } else {
                    k.strip_prefix(&format!("{d}/"))
                        .is_some_and(|rest| !rest.contains('/'))
                }
            })
            .cloned()
            .collect();
        for sk in sub_keys {
            if let Some((scid, ssize)) = dir_cids.get(&sk) {
                let name = sk.rsplit('/').next().unwrap_or(&sk).to_string();
                entries.push(
                    DirEntry::from_cid(name, scid)
                        .with_size(*ssize)
                        .with_link_type(LinkType::Dir),
                );
            }
        }
        let d_size: u64 = entries.iter().map(|e| e.size).sum();
        let cid = tree.put_directory(entries).await?;
        dir_cids.insert(d, (cid, d_size));
    }

    let (root_cid, _) = dir_cids
        .remove("")
        .ok_or_else(|| Error::Engine("failed to assemble v2 torrent root directory".into()))?;
    Ok(Some((root_cid, total_size)))
}

// ---------------------------------------------------------------------------
// v1-only (`btih`) trustless bridge + boundary `edge_blob` + anti-spam hints
// ---------------------------------------------------------------------------

/// Encode optional v1 boundary sibling bytes (`prefix` before file start in first piece,
/// `suffix` after file end in last piece) into the canonical cross-language `edge_blob` format:
/// `u32be(prefix.len()) || prefix || suffix`.
pub fn encode_v1_edge_blob(prefix: &[u8], suffix: &[u8]) -> Result<Vec<u8>> {
    let total = 4usize
        .checked_add(prefix.len())
        .and_then(|n| n.checked_add(suffix.len()))
        .ok_or_else(|| Error::Invalid("edge_blob size overflow".into()))?;
    if total > MAX_V1_EDGE_BLOB_BYTES {
        return Err(Error::Invalid("edge_blob exceeds maximum size".into()));
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(prefix.len() as u32).to_be_bytes());
    out.extend_from_slice(prefix);
    out.extend_from_slice(suffix);
    Ok(out)
}

/// Decode a canonical `edge_blob` (`u32be(prefix_len) || prefix || suffix`).
pub fn decode_v1_edge_blob(bytes: &[u8]) -> Result<(&[u8], &[u8])> {
    if bytes.len() < 4 || bytes.len() > MAX_V1_EDGE_BLOB_BYTES {
        return Err(Error::Content);
    }
    let prefix_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if 4 + prefix_len > bytes.len() {
        return Err(Error::Content);
    }
    Ok((&bytes[4..4 + prefix_len], &bytes[4 + prefix_len..]))
}

/// Store a torrent's raw bencoded `info` dict at `btinfo = SHA256(raw_info_bytes)`.
pub async fn store_v1_info<S: Store>(store: &S, meta: &PureMetadata) -> Result<[u8; 32]> {
    if meta.raw_info_bytes.is_empty() || meta.raw_info_bytes.len() > MAX_METADATA_BYTES {
        return Err(Error::Invalid("invalid raw info dict length".into()));
    }
    let h = sha256_bytes(&meta.raw_info_bytes);
    store.put(h, meta.raw_info_bytes.clone()).await?;
    Ok(h)
}

/// Fetch a v1 `btinfo` blob from `store` and strictly verify BOTH:
/// 1. `SHA256(raw) == btinfo_sha256`
/// 2. `SHA1(raw) == expected_btih`
///
/// If the parsed `info` dict turns out to be **hybrid** (`meta version: 2` + `file tree`),
/// `PureMetadata.version == TorrentVersion::Hybrid` and `info_hash_v2` is populated so callers
/// automatically upgrade to BEP 52 v2 verification!
pub async fn fetch_verified_v1_info<S: Store>(
    store: &S,
    expected_btih: [u8; 20],
    btinfo_sha256: [u8; 32],
) -> Result<Option<PureMetadata>> {
    let Some(raw) = store.get(&btinfo_sha256).await? else {
        return Ok(None);
    };
    if raw.is_empty() || raw.len() > MAX_METADATA_BYTES {
        return Err(Error::Content);
    }
    verify_raw_blob(&btinfo_sha256, &raw)?;
    let sha1: [u8; 20] = Sha1::digest(&raw).into();
    if sha1 != expected_btih {
        return Err(Error::Content);
    }
    let meta = parse_info_dict(&raw, Some(expected_btih), None)?;
    Ok(Some(meta))
}

/// Candidate Hashtree mirror source for a v1 torrent.
#[derive(Clone, Debug)]
pub enum V1MirrorSource {
    /// Complete torrent stored as a Hashtree file or directory tree (`htree:<nhash>`).
    FullTree { root_cid: Cid },
    /// Partial single-file mirror (`htree-file`) with optional boundary `edge_blob` SHA-256.
    SingleFile {
        file_cid: Cid,
        edge_blob_sha256: Option<[u8; 32]>,
    },
}

/// Resolve a file's `Cid` inside a Hashtree `root_cid` matching `meta` paths flexibly
/// (single-file root, direct relative path, or prefixed with `meta.name/`).
async fn resolve_file_cid_in_tree<S: Store>(
    tree: &HashTree<S>,
    root_cid: &Cid,
    meta: &PureMetadata,
    rel_path: &str,
) -> Result<Option<Cid>> {
    let is_dir = tree.is_dir(root_cid).await.unwrap_or(false);
    if !is_dir {
        if !meta.is_multi_file {
            return Ok(Some(root_cid.clone()));
        }
        return Ok(None);
    }
    let candidates = [
        rel_path.to_string(),
        format!("{}/{}", meta.name, rel_path),
        rel_path
            .strip_prefix(&format!("{}/", meta.name))
            .unwrap_or(rel_path)
            .to_string(),
    ];
    for cand in candidates {
        if cand.is_empty() {
            continue;
        }
        if let Ok(Some(cid)) = tree.resolve_path(root_cid, &cand).await {
            return Ok(Some(cid));
        }
    }
    // Flat single-directory fallback when files were flattened by basename
    if let Some(base) = rel_path.rsplit('/').next() {
        if let Ok(Some(cid)) = tree.resolve_path(root_cid, base).await {
            return Ok(Some(cid));
        }
    }
    Ok(None)
}

async fn assemble_and_verify_v1_piece<S: Store>(
    store: Arc<S>,
    tree: &HashTree<S>,
    meta: &PureMetadata,
    file_index: usize,
    source: &V1MirrorSource,
    piece_idx: usize,
    edge_cache: &mut Option<(Vec<u8>, Vec<u8>)>,
) -> Result<Option<Vec<u8>>> {
    let expected_sha1 = meta
        .piece_hashes_v1
        .as_ref()
        .and_then(|v| v.get(piece_idx))
        .ok_or_else(|| Error::Invalid("metadata missing v1 piece hashes".into()))?;
    let piece_len = meta.v1_piece_byte_length(piece_idx);
    if piece_len == 0 {
        return Err(Error::Invalid("invalid piece index".into()));
    }
    let piece_start = (piece_idx as u64) * (meta.piece_length as u64);
    let piece_end = piece_start + piece_len as u64;

    let mut piece_buf = vec![0u8; piece_len];

    match source {
        V1MirrorSource::FullTree { root_cid } => {
            for span in &meta.raw_span_files {
                let span_end = span.offset + span.length;
                if span_end <= piece_start || span.offset >= piece_end {
                    continue;
                }
                let ov_start = piece_start.max(span.offset);
                let ov_end = piece_end.min(span_end);
                let dst_start = (ov_start - piece_start) as usize;
                let dst_end = (ov_end - piece_start) as usize;
                if span.is_pad {
                    // BEP 47 pad files are always zero bytes (already zero-filled).
                    continue;
                }
                let Some(fcid) = resolve_file_cid_in_tree(tree, root_cid, meta, &span.path).await?
                else {
                    return Ok(None);
                };
                let f_start = ov_start - span.offset;
                let f_end = ov_end - span.offset;
                let Some(bytes) = tree
                    .read_file_range_cid(&fcid, f_start, Some(f_end))
                    .await?
                else {
                    return Ok(None);
                };
                if bytes.len() != dst_end - dst_start {
                    return Err(Error::Content);
                }
                piece_buf[dst_start..dst_end].copy_from_slice(&bytes);
            }
        }
        V1MirrorSource::SingleFile {
            file_cid,
            edge_blob_sha256,
        } => {
            let file = meta.file(file_index)?;
            let file_start = file.offset;
            let file_end = file.offset + file.length;
            if piece_end <= file_start || piece_start >= file_end {
                return Err(Error::Invalid("piece does not overlap target file".into()));
            }
            let needs_prefix = piece_start < file_start;
            let needs_suffix = piece_end > file_end;
            if (needs_prefix || needs_suffix) && edge_cache.is_none() {
                let Some(edge_hash) = edge_blob_sha256 else {
                    return Ok(None);
                };
                let Some(raw_edge) = store.get(edge_hash).await? else {
                    return Ok(None);
                };
                verify_raw_blob(edge_hash, &raw_edge)?;
                let (pre, suf) = decode_v1_edge_blob(&raw_edge)?;
                *edge_cache = Some((pre.to_vec(), suf.to_vec()));
            }
            if needs_prefix {
                let want_len = (file_start - piece_start) as usize;
                let (pre, _) = edge_cache.as_ref().unwrap();
                if pre.len() != want_len {
                    return Err(Error::Content);
                }
                piece_buf[..want_len].copy_from_slice(pre);
            }
            let ov_start = piece_start.max(file_start);
            let ov_end = piece_end.min(file_end);
            let dst_start = (ov_start - piece_start) as usize;
            let dst_end = (ov_end - piece_start) as usize;
            let f_start = ov_start - file_start;
            let f_end = ov_end - file_start;
            let Some(bytes) = tree
                .read_file_range_cid(file_cid, f_start, Some(f_end))
                .await?
            else {
                return Ok(None);
            };
            if bytes.len() != dst_end - dst_start {
                return Err(Error::Content);
            }
            piece_buf[dst_start..dst_end].copy_from_slice(&bytes);

            if needs_suffix {
                let want_len = (piece_end - file_end) as usize;
                let (_, suf) = edge_cache.as_ref().unwrap();
                if suf.len() != want_len {
                    return Err(Error::Content);
                }
                piece_buf[dst_end..dst_end + want_len].copy_from_slice(suf);
            }
        }
    }

    let actual: [u8; 20] = Sha1::digest(&piece_buf).into();
    if &actual != expected_sha1 {
        return Err(Error::Content);
    }
    Ok(Some(piece_buf))
}

/// Read an authenticated byte range `[start, end_inclusive]` of `file_index` from a v1
/// Hashtree mirror (`FullTree` or partial `SingleFile` + optional `edge_blob`), strictly
/// verifying **every** covering BitTorrent v1 piece against SHA-1 before returning bytes.
///
/// Returns `Ok(None)` on missing blobs/edge_blob, `Err(Error::Content)` on ANY SHA-1 mismatch!
pub async fn read_verified_v1_file_range<S: Store>(
    store: Arc<S>,
    meta: &PureMetadata,
    file_index: usize,
    source: &V1MirrorSource,
    start: u64,
    end_inclusive: u64,
) -> Result<Option<Vec<u8>>> {
    let file = meta.file(file_index)?;
    if file.length == 0 {
        return Ok(Some(Vec::new()));
    }
    if start > end_inclusive || end_inclusive >= file.length {
        return Err(Error::Invalid("v1 read range out of bounds".into()));
    }
    let out_len_u64 = end_inclusive - start + 1;
    if out_len_u64 > MAX_READ_BYTES as u64 {
        return Err(Error::Invalid("v1 read range exceeds 16 MiB limit".into()));
    }

    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let abs_start = file.offset + start;
    let abs_end_incl = file.offset + end_inclusive;
    let piece_len = meta.piece_length as u64;
    let first_piece = (abs_start / piece_len) as usize;
    let last_piece = (abs_end_incl / piece_len) as usize;

    let mut edge_cache = None;
    let mut out = Vec::with_capacity(out_len_u64 as usize);
    for p in first_piece..=last_piece {
        let Some(p_bytes) = assemble_and_verify_v1_piece(
            store.clone(),
            &tree,
            meta,
            file_index,
            source,
            p,
            &mut edge_cache,
        )
        .await?
        else {
            return Ok(None);
        };
        let p_start = (p as u64) * piece_len;
        let slice_start = abs_start.saturating_sub(p_start) as usize;
        let slice_end = ((abs_end_incl + 1).saturating_sub(p_start) as usize).min(p_bytes.len());
        out.extend_from_slice(&p_bytes[slice_start..slice_end]);
    }
    Ok(Some(out))
}

/// Spot-check the first piece covering `file_index` against its v1 SHA-1 hash before committing
/// to a candidate mirror. Returns `Ok(true)` if verified, `Ok(false)` if missing, `Err(Content)` if forged.
pub async fn verify_v1_first_piece<S: Store>(
    store: Arc<S>,
    meta: &PureMetadata,
    file_index: usize,
    source: &V1MirrorSource,
) -> Result<bool> {
    let file = meta.file(file_index)?;
    if file.length == 0 {
        return Ok(true);
    }
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let first_piece = (file.offset / meta.piece_length as u64) as usize;
    let mut edge_cache = None;
    Ok(assemble_and_verify_v1_piece(
        store,
        &tree,
        meta,
        file_index,
        source,
        first_piece,
        &mut edge_cache,
    )
    .await?
    .is_some())
}

// ---------------------------------------------------------------------------
// Interoperable NIP-35 `kind: 2003` hints + WoT anti-spam candidate ranking
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFileHint {
    pub path: String,
    pub nhash: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge_blob_sha256: Option<[u8; 32]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentHint {
    pub event_id: [u8; 32],
    pub pubkey: [u8; 32],
    pub created_at: u64,
    pub info_hash_v1: [u8; 20],
    pub info_hash_v2: Option<[u8; 32]>,
    pub btinfo_sha256: Option<[u8; 32]>,
    pub root_nhash: Option<String>,
    pub file_hints: Vec<TorrentFileHint>,
}

fn parse_hex_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    from_hex(s).ok()
}

fn parse_hex_20(s: &str) -> Option<[u8; 20]> {
    if s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 20];
    hex::decode_to_slice(s, &mut out).ok()?;
    Some(out)
}

fn is_valid_nhash(s: &str) -> bool {
    s.starts_with("nhash1") && nhash_decode(s).is_ok()
}

/// Parse interoperable Hashtree bridge tags (`x`, `btmh`, `btinfo`, `htree`, `htree-file`)
/// from a verified NIP-35 `kind: 2003` event's tags.
pub fn parse_nip35_hint_tags(
    event_id: [u8; 32],
    pubkey: [u8; 32],
    created_at: u64,
    tags: &[Vec<String>],
) -> Option<TorrentHint> {
    let mut info_hash_v1: Option<[u8; 20]> = None;
    let mut info_hash_v2: Option<[u8; 32]> = None;
    let mut btinfo_sha256: Option<[u8; 32]> = None;
    let mut root_nhash: Option<String> = None;
    let mut file_hints: Vec<TorrentFileHint> = Vec::new();

    for tag in tags.iter().take(2048) {
        if tag.len() < 2 {
            continue;
        }
        let key = tag[0].as_str();
        let val = tag[1].trim();
        match key {
            "x" if info_hash_v1.is_none() => {
                info_hash_v1 = parse_hex_20(&val.to_ascii_lowercase());
            }
            "i" => {
                let lower = val.to_ascii_lowercase();
                if let Some(rest) = lower.strip_prefix("btmh:1220") {
                    if info_hash_v2.is_none() {
                        info_hash_v2 = parse_hex_32(rest);
                    }
                } else if let Some(rest) = lower.strip_prefix("btinfo:") {
                    if btinfo_sha256.is_none() {
                        btinfo_sha256 = parse_hex_32(rest);
                    }
                } else if let Some(rest) = lower.strip_prefix("htree:") {
                    if root_nhash.is_none() && is_valid_nhash(rest) {
                        root_nhash = Some(rest.to_string());
                    }
                }
            }
            "nhash" if root_nhash.is_none() => {
                let lower = val.to_ascii_lowercase();
                if is_valid_nhash(&lower) {
                    root_nhash = Some(lower);
                }
            }
            "htree-file" if file_hints.len() < MAX_FILE_HINTS_PER_EVENT && tag.len() >= 4 => {
                let path = val.trim();
                let nh = tag[2].trim().to_ascii_lowercase();
                let size = tag[3].trim().parse::<u64>().ok();
                let edge = tag
                    .get(4)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .and_then(|s| parse_hex_32(&s));
                if !path.is_empty() && path.len() <= 260 && is_valid_nhash(&nh) && size.is_some() {
                    file_hints.push(TorrentFileHint {
                        path: path.to_string(),
                        nhash: nh,
                        size: size.unwrap(),
                        edge_blob_sha256: edge,
                    });
                }
            }
            _ => {}
        }
    }

    let v1 = info_hash_v1.or_else(|| {
        info_hash_v2.map(|v2| {
            let mut out = [0u8; 20];
            out.copy_from_slice(&v2[..20]);
            out
        })
    })?;

    if root_nhash.is_none() && file_hints.is_empty() && btinfo_sha256.is_none() {
        return None;
    }

    Some(TorrentHint {
        event_id,
        pubkey,
        created_at,
        info_hash_v1: v1,
        info_hash_v2,
        btinfo_sha256,
        root_nhash,
        file_hints,
    })
}

/// Build interoperable NIP-35 `kind: 2003` tags for announcing a torrent + Hashtree mirror.
pub fn build_nip35_hint_tags(
    meta: &PureMetadata,
    btinfo_sha256: Option<[u8; 32]>,
    root_nhash: Option<&str>,
    file_hints: &[TorrentFileHint],
) -> Vec<Vec<String>> {
    let mut tags = Vec::new();
    tags.push(vec!["title".into(), meta.name.clone()]);
    if let Some(v1) = meta.info_hash_v1 {
        tags.push(vec!["x".into(), hex::encode(v1)]);
    } else if let Some(v2) = meta.info_hash_v2 {
        tags.push(vec!["x".into(), hex::encode(&v2[..20])]);
    }
    if let Some(v2) = meta.info_hash_v2 {
        tags.push(vec!["i".into(), format!("btmh:1220{}", to_hex(&v2))]);
    }
    if let Some(btinfo) = btinfo_sha256 {
        tags.push(vec!["i".into(), format!("btinfo:{}", to_hex(&btinfo))]);
    }
    if let Some(nh) = root_nhash {
        let lower = nh.trim().to_ascii_lowercase();
        if is_valid_nhash(&lower) {
            tags.push(vec!["i".into(), format!("htree:{lower}")]);
        }
    }
    for fh in file_hints.iter().take(MAX_FILE_HINTS_PER_EVENT) {
        let mut t = vec![
            "htree-file".into(),
            fh.path.clone(),
            fh.nhash.to_ascii_lowercase(),
            fh.size.to_string(),
        ];
        if let Some(edge) = fh.edge_blob_sha256 {
            t.push(to_hex(&edge));
        }
        tags.push(t);
    }
    for f in &meta.files {
        let rel = f
            .path
            .strip_prefix(&format!("{}/", meta.name))
            .unwrap_or(&f.path);
        tags.push(vec!["file".into(), rel.to_string(), f.length.to_string()]);
    }
    if meta.total_length > 0 {
        tags.push(vec!["size".into(), meta.total_length.to_string()]);
    }
    tags
}

/// Trust/routing signal used to rank candidate v1 NIP-35 mirrors and defeat mapping spam.
#[derive(Clone, Copy, Debug, Default)]
pub struct HintTrustSignal {
    /// Positive for followed / WoT-trusted authors, 0 for neutral, negative for muted/spam.
    pub wot_score: i32,
    /// True if this publisher is currently a connected FIPS peer (prioritize direct mesh!).
    pub connected_fips_peer: bool,
}

/// Filter out muted/blacklisted candidates, deduplicate, and return the top `max_candidates`
/// ranked by `(connected_fips_peer, wot_score, has_btinfo, created_at)`.
pub fn rank_and_filter_hints<F>(
    hints: &[TorrentHint],
    trust_fn: F,
    blacklisted_pubkeys: &HashSet<[u8; 32]>,
    blacklisted_pairs: &HashSet<([u8; 32], String)>,
    max_candidates: usize,
) -> Vec<TorrentHint>
where
    F: Fn(&[u8; 32]) -> HintTrustSignal,
{
    let mut scored: Vec<(HintTrustSignal, TorrentHint)> = hints
        .iter()
        .filter_map(|h| {
            if blacklisted_pubkeys.contains(&h.pubkey) {
                return None;
            }
            if let Some(ref nh) = h.root_nhash {
                if blacklisted_pairs.contains(&(h.pubkey, nh.clone())) {
                    return None;
                }
            }
            let sig = trust_fn(&h.pubkey);
            if sig.wot_score < 0 {
                return None;
            }
            Some((sig, h.clone()))
        })
        .collect();

    scored.sort_by(|(sa, ha), (sb, hb)| {
        sb.connected_fips_peer
            .cmp(&sa.connected_fips_peer)
            .then_with(|| sb.wot_score.cmp(&sa.wot_score))
            .then_with(|| hb.btinfo_sha256.is_some().cmp(&ha.btinfo_sha256.is_some()))
            .then_with(|| hb.created_at.cmp(&ha.created_at))
    });

    let mut seen_key = HashSet::new();
    let mut out = Vec::new();
    for (_, h) in scored {
        let dedup = (
            h.root_nhash.clone(),
            h.btinfo_sha256,
            h.file_hints
                .first()
                .map(|f| (f.path.clone(), f.nhash.clone())),
        );
        if seen_key.insert(dedup) {
            out.push(h);
            if out.len() >= max_candidates {
                break;
            }
        }
    }
    out
}

/// Compute the deterministic BEP 52 Merkle node list for a file's raw bytes — useful for
/// cross-language Rust <-> TypeScript interop test vectors.
pub fn compute_v2_file_root_and_blocks(file_data: &[u8]) -> Result<([u8; 32], Vec<[u8; 32]>)> {
    if file_data.is_empty() {
        return Err(Error::Invalid("empty file".into()));
    }
    let blocks: Vec<[u8; 32]> = file_data
        .chunks(MERKLE_BLOCK_SIZE)
        .map(sha256_bytes)
        .collect();
    let mut nodes = HashMap::new();
    let root =
        compute_merkle_root_recording(&blocks, next_pow2(blocks.len()), ZERO_HASH, &mut nodes)?;
    Ok((root, blocks))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merkle::sha256_pair;
    use crate::metainfo::{create_torrent_from_snapshot, PureFormat, TorrentVersion};
    use hashtree_core::{nhash_encode, MemoryStore};

    #[tokio::test]
    async fn v2_hybrid_zero_mapper_roundtrip_single_and_multi_block_and_tamper() {
        let store = Arc::new(MemoryStore::new());
        let tree = HashTree::new(HashTreeConfig::new(store.clone()).public());

        // Test both <= 16 KiB (single leaf == pieces_root) and > 64 KiB (multi-piece + internal Merkle nodes)
        let small = b"hello bep52 tiny file".to_vec();
        let large: Vec<u8> = (0..100_000usize)
            .map(|i| ((i * 37 + 13) & 0xff) as u8)
            .collect();
        let (small_cid, _) = tree.put_file(&small).await.unwrap();
        let (large_cid, _) = tree.put_file(&large).await.unwrap();
        let root_dir = tree
            .put_directory(vec![
                DirEntry::from_cid("small.txt", &small_cid).with_size(small.len() as u64),
                DirEntry::from_cid("large.bin", &large_cid).with_size(large.len() as u64),
            ])
            .await
            .unwrap();

        let snap = Snapshot::new(store.clone(), root_dir, "pack", false)
            .await
            .unwrap();
        let meta = create_torrent_from_snapshot(&snap, PureFormat::Hybrid, 32 * 1024)
            .await
            .unwrap();
        assert_eq!(meta.version, TorrentVersion::Hybrid);
        // Cross-language bit-for-bit interop vector (pinned identically in iris-torrents/tests/torrent-bridge.test.ts):
        assert_eq!(
            hex::encode(meta.info_hash_v1.unwrap()),
            "477a3913d034c699f0468cc9212e1c8ca1c5f63a"
        );
        assert_eq!(
            to_hex(&meta.info_hash_v2.unwrap()),
            "4dd8ae0dfb80b1a10ec1a4f87d22bacbae5a424f62f411265dfd4f355bf98711"
        );
        let v2_hash = store_v2_torrent_from_snapshot(store.as_ref(), &snap, &meta)
            .await
            .unwrap();
        assert_eq!(Some(v2_hash), meta.info_hash_v2);

        // Fetch metadata solely from v2 infohash — zero Nostr event!
        let fetched = fetch_verified_v2_info(store.as_ref(), v2_hash)
            .await
            .unwrap()
            .expect("v2 info present");
        assert_eq!(fetched.version, TorrentVersion::Hybrid);
        assert_eq!(fetched.files.len(), 2);

        // Read small file range & large file cross-block range
        let f_small = fetched
            .files
            .iter()
            .find(|f| f.path.ends_with("small.txt"))
            .unwrap();
        let f_large = fetched
            .files
            .iter()
            .find(|f| f.path.ends_with("large.bin"))
            .unwrap();
        assert_eq!(
            to_hex(&f_large.pieces_root.unwrap()),
            "9a5666fb94b4c969b0aeae85d1ffd61a4118bd21bbc9bd2ca013f2f22cd18cfa"
        );
        assert_eq!(
            to_hex(&f_small.pieces_root.unwrap()),
            "b438e09dd219fdbd38224d97936a2047077ba8bedf35275554e5c39a53590a47"
        );

        let got_small = read_v2_file_range(
            store.as_ref(),
            f_small.pieces_root.unwrap(),
            f_small.length,
            0,
            f_small.length - 1,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got_small, small);

        let got_slice = read_v2_file_range(
            store.as_ref(),
            f_large.pieces_root.unwrap(),
            f_large.length,
            15_000,
            50_000,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got_slice, large[15_000..=50_000]);

        // Materialize entire hybrid torrent into fresh store from raw v2 blobs alone
        let out_store = Arc::new(MemoryStore::new());
        let (mat_cid, mat_size) = materialize_v2_all_to_hashtree(
            store.clone(),
            &fetched,
            HashTreeConfig::new(out_store.clone()).public(),
        )
        .await
        .unwrap()
        .expect("materialized");
        assert_eq!(mat_size, (small.len() + large.len()) as u64);
        let out_tree = HashTree::new(HashTreeConfig::new(out_store).public());
        let large_out_cid = out_tree
            .resolve_path(&mat_cid, "large.bin")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            out_tree.get(&large_out_cid, None).await.unwrap().unwrap(),
            large
        );

        // Tampering with a raw leaf block must fail closed with Error::Content!
        let leaf0_hash = sha256_bytes(&large[0..MERKLE_BLOCK_SIZE]);
        let mut corrupt = large[0..MERKLE_BLOCK_SIZE].to_vec();
        corrupt[7] ^= 0xff;
        store.delete(&leaf0_hash).await.unwrap();
        store.put(leaf0_hash, corrupt).await.unwrap();
        let tampered = read_v2_file_range(
            store.as_ref(),
            f_large.pieces_root.unwrap(),
            f_large.length,
            0,
            100,
        )
        .await;
        assert!(matches!(tampered, Err(Error::Content)));
    }

    #[tokio::test]
    async fn v2_partial_piece_sharing_serves_downloaded_piece_and_misses_unfetched_pieces() {
        let piece_len = 32 * 1024;
        let num_pieces = 4usize;
        let file_data: Vec<u8> = (0..num_pieces * piece_len)
            .map(|i| ((i * 19 + (i >> 8) * 7 + (i >> 16) * 3 + 5) & 0xff) as u8)
            .collect();
        let blocks: Vec<[u8; 32]> = file_data
            .chunks(MERKLE_BLOCK_SIZE)
            .map(sha256_bytes)
            .collect();
        let (pieces_root, layer) =
            crate::merkle::compute_file_v2_hashes(&blocks, file_data.len() as u64, piece_len)
                .unwrap();

        let mut verifier =
            FileMerkleVerifier::new(pieces_root, file_data.len() as u64, piece_len).unwrap();
        // Simulate receiving BEP 52 hashes proof for only pieces 0..2 (with 1 uncle for pieces 2..4)
        let layer = layer.unwrap();
        let p2: [u8; 32] = layer[64..96].try_into().unwrap();
        let p3: [u8; 32] = layer[96..128].try_into().unwrap();
        let uncle_right = sha256_pair(&p2, &p3);
        let mut payload = Vec::new();
        payload.extend_from_slice(&layer[0..64]);
        payload.extend_from_slice(&uncle_right);
        verifier.add_hashes_response(1, 0, 2, 1, &payload).unwrap();

        // Store ONLY piece 1 (32 KiB..64 KiB) in an otherwise empty store!
        let partial_store = MemoryStore::new();
        store_v2_piece_blobs(
            &partial_store,
            &verifier,
            1,
            &file_data[piece_len..2 * piece_len],
        )
        .await
        .unwrap();

        // Piece 1 range reads & verifies straight from pieces_root!
        let got = read_v2_file_range(
            &partial_store,
            pieces_root,
            file_data.len() as u64,
            piece_len as u64 + 100,
            piece_len as u64 + 20_000,
        )
        .await
        .unwrap()
        .expect("piece 1 available");
        assert_eq!(got, file_data[piece_len + 100..=piece_len + 20_000]);

        // Unfetched piece 2 returns clean Ok(None) (not an error) so peer falls back to BitTorrent.
        let miss = read_v2_file_range(
            &partial_store,
            pieces_root,
            file_data.len() as u64,
            (2 * piece_len) as u64,
            (2 * piece_len + 500) as u64,
        )
        .await
        .unwrap();
        assert!(miss.is_none());
    }

    #[tokio::test]
    async fn v1_btinfo_full_tree_and_partial_edge_blob_verify_and_reject_tamper() {
        let store = Arc::new(MemoryStore::new());
        let tree = HashTree::new(HashTreeConfig::new(store.clone()).public());

        // Three files NOT piece-aligned (piece_len = 16384):
        // a.bin = 5000 (0..5000)
        // b.bin = 20000 (5000..25000 -> starts mid piece 0, ends mid piece 1!)
        // c.bin = 12000 (25000..37000)
        let a: Vec<u8> = (0..5_000).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..20_000).map(|i| ((i * 7 + 3) % 251) as u8).collect();
        let c: Vec<u8> = (0..12_000).map(|i| ((i * 13 + 9) % 251) as u8).collect();

        let (cid_a, _) = tree.put_file(&a).await.unwrap();
        let (cid_b, _) = tree.put_file(&b).await.unwrap();
        let (cid_c, _) = tree.put_file(&c).await.unwrap();
        let root_cid = tree
            .put_directory(vec![
                DirEntry::from_cid("a.bin", &cid_a).with_size(a.len() as u64),
                DirEntry::from_cid("b.bin", &cid_b).with_size(b.len() as u64),
                DirEntry::from_cid("c.bin", &cid_c).with_size(c.len() as u64),
            ])
            .await
            .unwrap();

        let snap = Snapshot::new(store.clone(), root_cid.clone(), "bundle", false)
            .await
            .unwrap();
        let meta = create_torrent_from_snapshot(&snap, PureFormat::V1, 16 * 1024)
            .await
            .unwrap();
        assert_eq!(meta.version, TorrentVersion::V1);
        let btih = meta.info_hash_v1.unwrap();
        let btinfo_hash = store_v1_info(store.as_ref(), &meta).await.unwrap();

        // Fetch verified v1 info dict
        let verified_meta = fetch_verified_v1_info(store.as_ref(), btih, btinfo_hash)
            .await
            .unwrap()
            .expect("btinfo present");
        assert_eq!(verified_meta.files.len(), 3);

        // Wrong btih must fail closed!
        let mut wrong_btih = btih;
        wrong_btih[0] ^= 0xff;
        assert!(matches!(
            fetch_verified_v1_info(store.as_ref(), wrong_btih, btinfo_hash).await,
            Err(Error::Content)
        ));

        // 1) Full-tree verified read of b.bin (index 1)
        let full_src = V1MirrorSource::FullTree {
            root_cid: root_cid.clone(),
        };
        assert!(
            verify_v1_first_piece(store.clone(), &verified_meta, 1, &full_src)
                .await
                .unwrap()
        );
        let got_b = read_verified_v1_file_range(
            store.clone(),
            &verified_meta,
            1,
            &full_src,
            0,
            b.len() as u64 - 1,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got_b, b);

        // 2) Partial single-file mirror of ONLY b.bin + edge_blob (without a.bin or c.bin in store!)
        let partial_store = Arc::new(MemoryStore::new());
        let partial_tree = HashTree::new(HashTreeConfig::new(partial_store.clone()).public());
        let (only_b_cid, _) = partial_tree.put_file(&b).await.unwrap();
        // Piece 0 prefix = a[0..5000] (5000 bytes); Piece 1 suffix = c[0..(32768-25000)] (7768 bytes)
        let edge_bytes = encode_v1_edge_blob(&a, &c[..32_768 - 25_000]).unwrap();
        let edge_hash = sha256_bytes(&edge_bytes);
        assert_eq!(
            to_hex(&edge_hash),
            "7294cbd9ae4ebddc825c1383f185b20c0e4fe52ca6e8a4764c61b19f2a03c579"
        );
        partial_store.put(edge_hash, edge_bytes).await.unwrap();

        let partial_src = V1MirrorSource::SingleFile {
            file_cid: only_b_cid,
            edge_blob_sha256: Some(edge_hash),
        };
        let got_partial = read_verified_v1_file_range(
            partial_store.clone(),
            &verified_meta,
            1,
            &partial_src,
            0,
            b.len() as u64 - 1,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got_partial, b);

        // 3) Lying mapper serving spoofed b.bin must fail immediately with Error::Content!
        let mut fake_b = b.clone();
        fake_b[100] ^= 0xff;
        let (fake_b_cid, _) = partial_tree.put_file(&fake_b).await.unwrap();
        let fake_src = V1MirrorSource::SingleFile {
            file_cid: fake_b_cid,
            edge_blob_sha256: Some(edge_hash),
        };
        let res = verify_v1_first_piece(partial_store.clone(), &verified_meta, 1, &fake_src).await;
        assert!(matches!(res, Err(Error::Content)));

        // 4) NIP-35 hint tag roundtrip + WoT anti-spam ranking & top-3 cap
        let nh_root = nhash_encode(&root_cid.hash).unwrap();
        let nh_b = nhash_encode(&cid_b.hash).unwrap();
        let tags = build_nip35_hint_tags(
            &verified_meta,
            Some(btinfo_hash),
            Some(&nh_root),
            &[TorrentFileHint {
                path: "b.bin".into(),
                nhash: nh_b.clone(),
                size: b.len() as u64,
                edge_blob_sha256: Some(edge_hash),
            }],
        );
        let parsed = parse_nip35_hint_tags([1u8; 32], [2u8; 32], 1000, &tags).unwrap();
        assert_eq!(parsed.btinfo_sha256, Some(btinfo_hash));
        assert_eq!(parsed.root_nhash.as_deref(), Some(nh_root.as_str()));
        assert_eq!(parsed.file_hints.len(), 1);
        assert_eq!(parsed.file_hints[0].edge_blob_sha256, Some(edge_hash));

        let spammer = [9u8; 32];
        let muted = [8u8; 32];
        let friend = [3u8; 32];
        let fips_peer = [4u8; 32];
        let mut hints = Vec::new();
        for (i, pk) in [spammer, muted, friend, fips_peer].into_iter().enumerate() {
            let mut h = parsed.clone();
            h.pubkey = pk;
            h.created_at = 2000 + i as u64;
            let mut fake_cid = root_cid.clone();
            fake_cid.hash[0] = i as u8;
            h.root_nhash = Some(nhash_encode(&fake_cid.hash).unwrap());
            hints.push(h);
        }
        let ranked = rank_and_filter_hints(
            &hints,
            |pk| {
                if *pk == muted {
                    HintTrustSignal {
                        wot_score: -10,
                        connected_fips_peer: false,
                    }
                } else if *pk == fips_peer {
                    HintTrustSignal {
                        wot_score: 1,
                        connected_fips_peer: true,
                    }
                } else if *pk == friend {
                    HintTrustSignal {
                        wot_score: 5,
                        connected_fips_peer: false,
                    }
                } else {
                    HintTrustSignal::default()
                }
            },
            &HashSet::new(),
            &HashSet::new(),
            3,
        );
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].pubkey, fips_peer);
        assert_eq!(ranked[1].pubkey, friend);
        assert_eq!(ranked[2].pubkey, spammer);
    }
}
