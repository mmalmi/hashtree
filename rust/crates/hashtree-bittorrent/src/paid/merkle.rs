//! BEP 52 (BitTorrent v2) SHA-256 Merkle tree construction and leaf-proof verification.
//!
//! Each non-empty v2 file is split into 16 KiB leaf blocks hashed with raw SHA-256
//! (identical to a 16 KiB Hashtree blob). Missing leaves up to the next power of two
//! are zero-filled (`[0u8; 32]`), and every internal node is `SHA256(left || right)`.

use sha2::{Digest, Sha256};

pub const V2_BLOCK_BYTES: usize = 16 * 1024;

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub fn hash_pair(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(left);
    hasher.update(right);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Expected number of Merkle sibling hashes from a 16 KiB leaf to a v2 file's `pieces root`.
pub fn proof_depth(file_size: u64) -> Option<usize> {
    if file_size == 0 {
        return None;
    }
    let blocks = file_size.div_ceil(V2_BLOCK_BYTES as u64);
    if blocks <= 1 {
        Some(0)
    } else {
        Some(blocks.next_power_of_two().trailing_zeros() as usize)
    }
}

/// Complete binary Merkle tree levels for one v2 file (`levels[0]` = padded leaves, last = `[root]`).
#[derive(Clone, Debug)]
pub struct V2MerkleTree {
    num_blocks: usize,
    levels: Vec<Vec<[u8; 32]>>,
}

impl V2MerkleTree {
    /// Build a BEP 52 Merkle tree from the ordered 16 KiB block hashes of one non-empty file.
    pub fn from_leaves(leaves: Vec<[u8; 32]>) -> Option<Self> {
        if leaves.is_empty() {
            return None;
        }
        let num_blocks = leaves.len();
        let padded = num_blocks.next_power_of_two();
        let mut level = leaves;
        level.resize(padded, [0u8; 32]);
        let mut levels = Vec::new();
        levels.push(level);
        while levels.last().unwrap().len() > 1 {
            let prev = levels.last().unwrap();
            let mut next = Vec::with_capacity(prev.len() / 2);
            for pair in prev.chunks_exact(2) {
                next.push(hash_pair(&pair[0], &pair[1]));
            }
            levels.push(next);
        }
        Some(Self { num_blocks, levels })
    }

    pub fn root(&self) -> [u8; 32] {
        self.levels.last().unwrap()[0]
    }

    pub fn leaf(&self, block_index: usize) -> Option<[u8; 32]> {
        (block_index < self.num_blocks).then(|| self.levels[0][block_index])
    }

    /// Extract sibling hashes from `block_index` up to (excluding) the root.
    pub fn proof(&self, block_index: usize) -> Option<([u8; 32], Vec<[u8; 32]>)> {
        let leaf = self.leaf(block_index)?;
        let depth = self.levels.len() - 1;
        let mut siblings = Vec::with_capacity(depth);
        let mut idx = block_index;
        for level in &self.levels[..depth] {
            siblings.push(level[idx ^ 1]);
            idx >>= 1;
        }
        Some((leaf, siblings))
    }

    pub fn approx_bytes(&self) -> usize {
        self.levels.iter().map(|l| l.len() * 32).sum()
    }
}

/// Verify that `leaf_hash` is the exact BEP 52 SHA-256 leaf at `block_index`
/// in a file of `file_size` bytes whose trusted `pieces root` is `expected_root`.
pub fn verify_v2_proof(
    leaf_hash: [u8; 32],
    block_index: u64,
    file_size: u64,
    siblings: &[[u8; 32]],
    expected_root: [u8; 32],
) -> bool {
    let Some(expected_depth) = proof_depth(file_size) else {
        return false;
    };
    let num_blocks = file_size.div_ceil(V2_BLOCK_BYTES as u64);
    if block_index >= num_blocks || siblings.len() != expected_depth {
        return false;
    }
    let mut current = leaf_hash;
    let mut idx = block_index;
    for sibling in siblings {
        current = if idx & 1 == 0 {
            hash_pair(&current, sibling)
        } else {
            hash_pair(sibling, &current)
        };
        idx >>= 1;
    }
    current == expected_root
}

/// Verify a BEP 52 piece layer (e.g. from `.torrent` metadata) against `expected_root`.
/// When `piece_length == 16384`, a verified piece layer gives every leaf hash directly.
pub fn verify_v2_piece_layer(
    piece_layer: &[[u8; 32]],
    file_size: u64,
    piece_length: usize,
    expected_root: [u8; 32],
) -> bool {
    if file_size == 0
        || piece_length < V2_BLOCK_BYTES
        || !piece_length.is_power_of_two()
        || piece_layer.is_empty()
    {
        return false;
    }
    let num_pieces = file_size.div_ceil(piece_length as u64);
    if piece_layer.len() as u64 != num_pieces {
        return false;
    }
    if num_pieces == 1 {
        return piece_layer[0] == expected_root;
    }
    let blocks_per_piece = piece_length / V2_BLOCK_BYTES;
    let mut pad = [0u8; 32];
    for _ in 0..blocks_per_piece.trailing_zeros() {
        pad = hash_pair(&pad, &pad);
    }
    let padded = piece_layer.len().next_power_of_two();
    let mut level = piece_layer.to_vec();
    level.resize(padded, pad);
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len() / 2);
        for pair in level.chunks_exact(2) {
            next.push(hash_pair(&pair[0], &pair[1]));
        }
        level = next;
    }
    level[0] == expected_root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_block_and_odd_block_merkle_proofs_verify_and_reject_tampering() {
        // Single block: root == leaf, 0 siblings.
        let leaf0 = sha256_bytes(b"hello world");
        let tree1 = V2MerkleTree::from_leaves(vec![leaf0]).unwrap();
        assert_eq!(tree1.root(), leaf0);
        let (l, sibs) = tree1.proof(0).unwrap();
        assert_eq!(l, leaf0);
        assert!(sibs.is_empty());
        assert!(verify_v2_proof(l, 0, 11, &sibs, tree1.root()));
        assert!(!verify_v2_proof([0u8; 32], 0, 11, &sibs, tree1.root()));

        // 5 blocks (not power of 2 -> padded to 8 leaves with zero hashes).
        let leaves: Vec<[u8; 32]> = (0u8..5).map(|i| sha256_bytes(&[i; 64])).collect();
        let file_size = 4 * V2_BLOCK_BYTES as u64 + 777;
        let tree5 = V2MerkleTree::from_leaves(leaves.clone()).unwrap();
        let root = tree5.root();
        assert!(verify_v2_piece_layer(
            &leaves,
            file_size,
            V2_BLOCK_BYTES,
            root
        ));

        for idx in 0..5 {
            let (leaf, sibs) = tree5.proof(idx).unwrap();
            assert_eq!(leaf, leaves[idx]);
            assert_eq!(sibs.len(), 3);
            assert!(verify_v2_proof(leaf, idx as u64, file_size, &sibs, root));
            // Wrong index rejected.
            assert!(!verify_v2_proof(
                leaf,
                ((idx + 1) % 5) as u64,
                file_size,
                &sibs,
                root
            ));
            // Tampered sibling rejected.
            let mut bad_sibs = sibs.clone();
            bad_sibs[0][0] ^= 0xff;
            assert!(!verify_v2_proof(
                leaf, idx as u64, file_size, &bad_sibs, root
            ));
        }
        // Out-of-range block index rejected even though tree padded to 8 leaves.
        assert!(!verify_v2_proof(
            [0u8; 32],
            5,
            file_size,
            &[[0u8; 32]; 3],
            root
        ));

        // 32 KiB pieces (2 blocks per piece): piece layer has 3 hashes.
        let piece_layer = vec![
            hash_pair(&leaves[0], &leaves[1]),
            hash_pair(&leaves[2], &leaves[3]),
            hash_pair(&leaves[4], &[0u8; 32]),
        ];
        assert!(verify_v2_piece_layer(&piece_layer, file_size, 32768, root));
        let mut bad_layer = piece_layer.clone();
        bad_layer[2][0] ^= 1;
        assert!(!verify_v2_piece_layer(&bad_layer, file_size, 32768, root));
    }
}
