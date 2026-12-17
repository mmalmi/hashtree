//! BEP 52 BitTorrent v2 SHA-256 Merkle tree hashing, piece-layer verification,
//! and wire `hash_request` / `hashes` proof verification.

use std::collections::HashMap;

use sha2_10::{Digest, Sha256};

use crate::{Error, Result};

pub const MERKLE_BLOCK_SIZE: usize = 16 * 1024;
pub const HASH_CHUNK_MAX: usize = 512;
pub const ZERO_HASH: [u8; 32] = [0u8; 32];

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn sha256_pair(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(left);
    h.update(right);
    h.finalize().into()
}

/// Padding hash at tree height `height` (`0 => [0; 32]`, `k => SHA256(pad(k-1) || pad(k-1))`).
pub fn merkle_pad_hash(height: u32) -> [u8; 32] {
    let mut cur = ZERO_HASH;
    for _ in 0..height {
        cur = sha256_pair(&cur, &cur);
    }
    cur
}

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

/// Compute Merkle root of `leaves` padded to power-of-two `leaf_count` with `pad_hash`,
/// optionally recording every non-padding internal node `parent -> (left, right)`.
pub fn compute_merkle_root_recording(
    leaves: &[[u8; 32]],
    leaf_count: usize,
    pad_hash: [u8; 32],
    nodes_out: &mut HashMap<[u8; 32], ([u8; 32], [u8; 32])>,
) -> Result<[u8; 32]> {
    if !leaf_count.is_power_of_two() || leaves.len() > leaf_count {
        return Err(Error::Invalid("invalid Merkle leaf_count".into()));
    }
    if leaf_count == 1 {
        return Ok(leaves.first().copied().unwrap_or(pad_hash));
    }
    if leaves.is_empty() {
        let mut cur = pad_hash;
        let mut width = leaf_count;
        while width > 1 {
            cur = sha256_pair(&cur, &cur);
            width >>= 1;
        }
        return Ok(cur);
    }

    let mut level: Vec<[u8; 32]> = leaves.to_vec();
    let mut level_width = leaf_count;
    let mut cur_pad = pad_hash;

    while level_width > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        let pairs = level.len() / 2;
        for i in 0..pairs {
            let left = level[i * 2];
            let right = level[i * 2 + 1];
            let parent = sha256_pair(&left, &right);
            if left != cur_pad || right != cur_pad {
                nodes_out.insert(parent, (left, right));
            }
            next.push(parent);
        }
        if level.len() % 2 == 1 {
            let left = *level.last().unwrap();
            let right = cur_pad;
            let parent = sha256_pair(&left, &right);
            if left != cur_pad || right != cur_pad {
                nodes_out.insert(parent, (left, right));
            }
            next.push(parent);
        }
        cur_pad = sha256_pair(&cur_pad, &cur_pad);
        level = next;
        level_width >>= 1;
    }
    Ok(level[0])
}

/// Compute Merkle root of `leaves` padded to power-of-two `leaf_count` with `pad_hash`.
pub fn compute_merkle_root(
    leaves: &[[u8; 32]],
    leaf_count: usize,
    pad_hash: [u8; 32],
) -> Result<[u8; 32]> {
    if !leaf_count.is_power_of_two() || leaves.len() > leaf_count {
        return Err(Error::Invalid("invalid Merkle leaf_count".into()));
    }
    if leaf_count == 1 {
        return Ok(leaves.first().copied().unwrap_or(pad_hash));
    }
    let mut level: Vec<[u8; 32]> = Vec::with_capacity(leaf_count);
    level.extend_from_slice(leaves);
    level.resize(leaf_count, pad_hash);

    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len() / 2);
        for pair in level.chunks_exact(2) {
            next.push(sha256_pair(&pair[0], &pair[1]));
        }
        level = next;
    }
    Ok(level[0])
}

/// Compute the BEP 52 Merkle hash of one piece (`piece_data`) belonging to a file of `file_length`.
pub fn compute_piece_merkle_hash(
    piece_data: &[u8],
    file_length: u64,
    piece_length: usize,
) -> Result<[u8; 32]> {
    if piece_length < MERKLE_BLOCK_SIZE
        || !piece_length.is_power_of_two()
        || piece_data.len() > piece_length
    {
        return Err(Error::Invalid("invalid piece_length or piece_data".into()));
    }
    let mut block_hashes = Vec::new();
    let mut off = 0;
    while off < piece_data.len() {
        let end = (off + MERKLE_BLOCK_SIZE).min(piece_data.len());
        block_hashes.push(sha256_bytes(&piece_data[off..end]));
        off = end;
    }
    if block_hashes.is_empty() {
        return Ok(ZERO_HASH);
    }
    let needs_piece_layer = file_length > piece_length as u64;
    let leaf_count = if needs_piece_layer {
        piece_length / MERKLE_BLOCK_SIZE
    } else {
        next_pow2(block_hashes.len())
    };
    compute_merkle_root(&block_hashes, leaf_count, ZERO_HASH)
}

/// Compute `(pieces_root, optional_piece_layer_bytes)` for a complete file from its 16 KiB block hashes.
pub fn compute_file_v2_hashes(
    block_hashes: &[[u8; 32]],
    file_length: u64,
    piece_length: usize,
) -> Result<([u8; 32], Option<Vec<u8>>)> {
    if file_length == 0 || block_hashes.is_empty() {
        return Err(Error::Invalid("empty file has no pieces root".into()));
    }
    let blocks_per_piece = piece_length / MERKLE_BLOCK_SIZE;
    let piece_layer_height = log2_pow2(blocks_per_piece);
    if file_length <= piece_length as u64 {
        let root = compute_merkle_root(block_hashes, next_pow2(block_hashes.len()), ZERO_HASH)?;
        return Ok((root, None));
    }
    let mut piece_hashes = Vec::new();
    for chunk in block_hashes.chunks(blocks_per_piece) {
        let h = compute_merkle_root(chunk, blocks_per_piece, ZERO_HASH)?;
        piece_hashes.push(h);
    }
    let piece_level_size = next_pow2(piece_hashes.len());
    let root = compute_merkle_root(
        &piece_hashes,
        piece_level_size,
        merkle_pad_hash(piece_layer_height),
    )?;
    let mut layer_bytes = Vec::with_capacity(piece_hashes.len() * 32);
    for h in &piece_hashes {
        layer_bytes.extend_from_slice(h);
    }
    Ok((root, Some(layer_bytes)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashRequestParams {
    pub file_root: [u8; 32],
    pub base_layer: u32,
    pub index: u32,
    pub count: u32,
    pub proof_layers: u32,
}

/// Per-file BEP 52 Merkle verifier tracking authenticated piece hashes and generating
/// wire `hash_request` parameters.
#[derive(Debug, Clone)]
pub struct FileMerkleVerifier {
    pub pieces_root: [u8; 32],
    pub file_length: u64,
    pub piece_length: usize,
    pub blocks_per_piece: usize,
    pub piece_layer: u32,
    pub num_layers: u32,
    pub file_num_pieces: usize,
    pub needs_piece_layer: bool,
    pub piece_level_size: usize,
    piece_hashes: HashMap<usize, [u8; 32]>,
    verified_internal_nodes: HashMap<[u8; 32], ([u8; 32], [u8; 32])>,
}

impl FileMerkleVerifier {
    pub fn new(pieces_root: [u8; 32], file_length: u64, piece_length: usize) -> Result<Self> {
        if piece_length < MERKLE_BLOCK_SIZE
            || !piece_length.is_power_of_two()
            || !piece_length.is_multiple_of(MERKLE_BLOCK_SIZE)
        {
            return Err(Error::Invalid(
                "v2 piece_length must be power-of-two multiple of 16 KiB".into(),
            ));
        }
        if file_length == 0 {
            return Err(Error::Invalid(
                "zero-length file has no Merkle verifier".into(),
            ));
        }
        let blocks_per_piece = piece_length / MERKLE_BLOCK_SIZE;
        let piece_layer = log2_pow2(blocks_per_piece);
        let num_blocks = (file_length.div_ceil(MERKLE_BLOCK_SIZE as u64)).max(1) as usize;
        let tree_leaves = next_pow2(num_blocks);
        let num_layers = log2_pow2(tree_leaves);
        let file_num_pieces = (file_length.div_ceil(piece_length as u64)).max(1) as usize;
        let needs_piece_layer = file_length > piece_length as u64;
        let piece_level_size = if needs_piece_layer {
            tree_leaves >> piece_layer
        } else {
            1
        };

        let mut piece_hashes = HashMap::new();
        if !needs_piece_layer {
            piece_hashes.insert(0, pieces_root);
        }

        Ok(Self {
            pieces_root,
            file_length,
            piece_length,
            blocks_per_piece,
            piece_layer,
            num_layers,
            file_num_pieces,
            needs_piece_layer,
            piece_level_size,
            piece_hashes,
            verified_internal_nodes: HashMap::new(),
        })
    }

    pub fn has_piece_hash(&self, rel_piece: usize) -> bool {
        self.piece_hashes.contains_key(&rel_piece)
    }

    pub fn piece_hash(&self, rel_piece: usize) -> Option<[u8; 32]> {
        self.piece_hashes.get(&rel_piece).copied()
    }

    /// Authenticated 64-byte BEP 52 internal Merkle nodes (`parent_hash -> (left, right)`)
    /// verified against `pieces_root` (from `.torrent` piece layers or wire uncle proofs).
    pub fn verified_internal_nodes(&self) -> &HashMap<[u8; 32], ([u8; 32], [u8; 32])> {
        &self.verified_internal_nodes
    }

    /// Authenticate and load a complete `.torrent` `piece layers` entry for this file.
    pub fn load_piece_layer(&mut self, layer_bytes: &[u8]) -> Result<()> {
        if !self.needs_piece_layer {
            if layer_bytes.len() == 32 && layer_bytes == self.pieces_root {
                return Ok(());
            }
            return Err(Error::Invalid("single-piece v2 layer mismatch".into()));
        }
        if layer_bytes.len() != self.file_num_pieces * 32 {
            return Err(Error::Invalid(format!(
                "v2 piece layer length {} != expected {}",
                layer_bytes.len(),
                self.file_num_pieces * 32
            )));
        }
        let mut hashes = Vec::with_capacity(self.file_num_pieces);
        for chunk in layer_bytes.chunks_exact(32) {
            let mut h = [0u8; 32];
            h.copy_from_slice(chunk);
            hashes.push(h);
        }
        let mut new_nodes = HashMap::new();
        let computed = compute_merkle_root_recording(
            &hashes,
            self.piece_level_size,
            merkle_pad_hash(self.piece_layer),
            &mut new_nodes,
        )?;
        if computed != self.pieces_root {
            return Err(Error::Invalid(
                "v2 piece layer does not match pieces root".into(),
            ));
        }
        self.verified_internal_nodes.extend(new_nodes);
        for (i, h) in hashes.into_iter().enumerate() {
            self.piece_hashes.insert(i, h);
        }
        Ok(())
    }

    /// Build a BEP 52 `hash_request` (msg 21) covering `rel_piece`.
    ///
    /// Fixes the `file_num_pieces % 512 == 1` edge case by ensuring `count >= 2`
    /// whenever `needs_piece_layer` is true (since `piece_level_size >= 2` and `chunk_index`
    /// is aligned to 512).
    pub fn build_piece_hash_request(&self, rel_piece: usize) -> Option<HashRequestParams> {
        if !self.needs_piece_layer || rel_piece >= self.file_num_pieces {
            return None;
        }
        let chunk_index = (rel_piece / HASH_CHUNK_MAX) * HASH_CHUNK_MAX;
        let remaining = self.file_num_pieces - chunk_index;
        let count = next_pow2(remaining)
            .clamp(2, HASH_CHUNK_MAX)
            .min(self.piece_level_size);
        let layers_above_base = self.num_layers - self.piece_layer;
        let proof_layers = if count >= self.piece_level_size {
            0
        } else {
            layers_above_base - 1
        };
        Some(HashRequestParams {
            file_root: self.pieces_root,
            base_layer: self.piece_layer,
            index: chunk_index as u32,
            count: count as u32,
            proof_layers,
        })
    }

    /// Validate a BEP 52 `hashes` (msg 22) wire response and store all authenticated piece hashes.
    pub fn add_hashes_response(
        &mut self,
        base: u32,
        index: u32,
        count: u32,
        proof_layers: u32,
        payload_hashes: &[u8],
    ) -> Result<()> {
        if !self.needs_piece_layer || base != self.piece_layer {
            return Err(Error::Invalid("unexpected BEP 52 base layer".into()));
        }
        let count_u = count as usize;
        let index_u = index as usize;
        let layers_above_base = self.num_layers - self.piece_layer;
        if !(2..=8192).contains(&count_u)
            || !count_u.is_power_of_two()
            || index_u % count_u != 0
            || index_u + count_u > self.piece_level_size
            || proof_layers >= layers_above_base
        {
            return Err(Error::Invalid("invalid BEP 52 hashes geometry".into()));
        }
        let sub_root_depth = log2_pow2(count_u);
        let base_tree_layers = sub_root_depth - 1;
        let expected_uncles = proof_layers.saturating_sub(base_tree_layers) as usize;
        if payload_hashes.len() != (count_u + expected_uncles) * 32 {
            return Err(Error::Invalid(
                "unexpected BEP 52 hashes payload length".into(),
            ));
        }

        let mut base_hashes = Vec::with_capacity(count_u);
        for i in 0..count_u {
            let mut h = [0u8; 32];
            h.copy_from_slice(&payload_hashes[i * 32..(i + 1) * 32]);
            base_hashes.push(h);
        }

        let mut new_nodes = HashMap::new();
        let mut cur = compute_merkle_root_recording(
            &base_hashes,
            count_u,
            merkle_pad_hash(base),
            &mut new_nodes,
        )?;
        let mut cur_layer = layers_above_base - sub_root_depth;
        if cur_layer as usize != expected_uncles {
            return Err(Error::Invalid(
                "BEP 52 proof does not reach pieces root".into(),
            ));
        }
        let mut node_pos = index_u >> sub_root_depth;
        for u in 0..expected_uncles {
            let off = (count_u + u) * 32;
            let mut uncle = [0u8; 32];
            uncle.copy_from_slice(&payload_hashes[off..off + 32]);
            let (left, right) = if (node_pos & 1) == 0 {
                (cur, uncle)
            } else {
                (uncle, cur)
            };
            cur = sha256_pair(&left, &right);
            new_nodes.insert(cur, (left, right));
            node_pos >>= 1;
            cur_layer -= 1;
        }
        if cur_layer != 0 || cur != self.pieces_root {
            return Err(Error::Invalid(
                "BEP 52 Merkle proof failed root verification".into(),
            ));
        }

        self.verified_internal_nodes.extend(new_nodes);
        let end = self.file_num_pieces.min(index_u + count_u);
        for (i, h) in base_hashes.into_iter().enumerate().take(end - index_u) {
            self.piece_hashes.insert(index_u + i, h);
        }
        Ok(())
    }

    pub fn verify_piece(&self, rel_piece: usize, data: &[u8]) -> Result<bool> {
        let Some(expected) = self.piece_hash(rel_piece) else {
            return Err(Error::Invalid("piece hash not yet authenticated".into()));
        };
        let actual = compute_piece_merkle_hash(data, self.file_length, self.piece_length)?;
        Ok(actual == expected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_513_piece_file_tail_hash_request_has_count_at_least_2() {
        let piece_len = 16 * 1024;
        let num_pieces = 513usize;
        let file_len = (num_pieces * piece_len) as u64;
        let blocks: Vec<[u8; 32]> = (0..num_pieces)
            .map(|i| sha256_bytes(&vec![(i % 251) as u8; piece_len]))
            .collect();
        let (root, layer) = compute_file_v2_hashes(&blocks, file_len, piece_len).unwrap();
        let mut verifier = FileMerkleVerifier::new(root, file_len, piece_len).unwrap();

        // Piece 512 is the 513th piece (remaining == 1); count must be >= 2 (not 1!).
        let req = verifier.build_piece_hash_request(512).unwrap();
        assert_eq!(req.index, 512);
        assert_eq!(req.count, 2);
        assert!(req.count.is_power_of_two());

        // Also test loading full piece layer and verifying piece 512.
        verifier
            .load_piece_layer(layer.as_deref().unwrap())
            .unwrap();
        let tail_data = vec![(512 % 251) as u8; piece_len];
        assert!(verifier.verify_piece(512, &tail_data).unwrap());
    }

    #[test]
    fn verifies_bep52_wire_proof_with_uncles() {
        let piece_len = 32 * 1024; // 2 blocks per piece
        let num_pieces = 4usize;
        let file_len = (num_pieces * piece_len) as u64;
        let mut blocks = Vec::new();
        for p in 0..num_pieces {
            blocks.push(sha256_bytes(&vec![p as u8; 16 * 1024]));
            blocks.push(sha256_bytes(&vec![(p + 10) as u8; 16 * 1024]));
        }
        let (root, layer) = compute_file_v2_hashes(&blocks, file_len, piece_len).unwrap();
        let layer = layer.unwrap();
        let mut p_hashes = Vec::new();
        for c in layer.chunks_exact(32) {
            let mut h = [0u8; 32];
            h.copy_from_slice(c);
            p_hashes.push(h);
        }
        let uncle_right = sha256_pair(&p_hashes[2], &p_hashes[3]);

        // Prove first 2 pieces (index=0, count=2) with 1 uncle (proof_layers=1)
        let mut payload = Vec::new();
        payload.extend_from_slice(&p_hashes[0]);
        payload.extend_from_slice(&p_hashes[1]);
        payload.extend_from_slice(&uncle_right);

        let mut verifier = FileMerkleVerifier::new(root, file_len, piece_len).unwrap();
        verifier
            .add_hashes_response(1, 0, 2, 1, &payload)
            .expect("valid BEP 52 proof");
        assert!(verifier.has_piece_hash(0));
        assert!(verifier.has_piece_hash(1));
        assert!(!verifier.has_piece_hash(2));

        // Corrupt uncle must be rejected
        let mut bad = payload.clone();
        bad[64] ^= 0xff;
        let mut verifier2 = FileMerkleVerifier::new(root, file_len, piece_len).unwrap();
        assert!(verifier2.add_hashes_response(1, 0, 2, 1, &bad).is_err());
    }

    #[test]
    fn bep52_pieces_root_matches_typescript_package_bit_for_bit() {
        let payload: Vec<u8> = (0..40_000usize)
            .map(|i| ((i.wrapping_mul(31).wrapping_add(7)) & 0xff) as u8)
            .collect();
        let blocks: Vec<[u8; 32]> = payload
            .chunks(MERKLE_BLOCK_SIZE)
            .map(sha256_bytes)
            .collect();
        let (root, _layer) = compute_file_v2_hashes(&blocks, payload.len() as u64, 32_768).unwrap();
        assert_eq!(
            hex::encode(root),
            "d114609b8e5818457eb191b9d5cd087c08a8b55885270a86c83bbb450afcd0e8",
            "BEP 52 pieces_root must match TypeScript @hashtree/bittorrent bit-for-bit"
        );
    }
}
