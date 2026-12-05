use std::sync::Arc;

use futures::executor::block_on;
use hashtree_core::{
    encode_and_hash, encrypt_object, sha256, to_hex, Cid, EncryptionMode, Hash, HashTree, Link,
    LinkType, ObjectKey, Store, TreeNode,
};
use sha2::{Digest, Sha256};

use crate::cache::{CacheStore, CachedFileNode};
use crate::FsError;

pub(crate) const EMPTY_SHA256_HEX: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Maximum number of mutable 2 MiB chunks kept in RAM before full non-tail chunks
/// are spilled to the backing store during large sequential writes.
const MAX_BUFFERED_CHUNKS: usize = 8;

#[derive(Debug, Clone)]
pub(crate) enum ChunkSlot {
    /// Immutable chunk already persisted in the backing store.
    Stored(Link),
    /// Mutable in-memory chunk (len <= chunk_size).
    Buffered(Vec<u8>),
}

/// Chunked, memory-bounded file write buffer supporting:
/// - O(1) amortized sequential writes with incremental SHA-256 hashing
/// - automatic spilling of full chunks on large files (bounded RAM)
/// - chunk-level reuse when patching or shrinking existing files
/// - zero-read truncate-to-zero
pub(crate) struct ChunkedFileBuffer {
    chunk_size: usize,
    size: u64,
    chunks: Vec<ChunkSlot>,
    seq_hasher: Option<(Sha256, u64)>,
    dirty: bool,
}

pub(crate) struct PreparedCommit {
    pub(crate) cid: Cid,
    pub(crate) size: u64,
    pub(crate) link_type: LinkType,
    pub(crate) whole_file_hash: String,
    pub(crate) deferred_puts: Vec<(Hash, Vec<u8>)>,
    pub(crate) pending_chunks: Vec<(usize, Link, Arc<Vec<u8>>)>,
    pub(crate) pending_file_nodes: Vec<(Cid, Arc<CachedFileNode>)>,
}

impl ChunkedFileBuffer {
    pub(crate) fn empty(chunk_size: usize, dirty: bool) -> Self {
        Self {
            chunk_size: chunk_size.max(1),
            size: 0,
            chunks: Vec::new(),
            seq_hasher: Some((Sha256::new(), 0)),
            dirty,
        }
    }

    pub(crate) fn from_stored_links(chunk_size: usize, size: u64, links: Vec<Link>) -> Self {
        if size == 0 {
            return Self::empty(chunk_size, false);
        }
        Self {
            chunk_size: chunk_size.max(1),
            size,
            chunks: links.into_iter().map(ChunkSlot::Stored).collect(),
            seq_hasher: None,
            dirty: false,
        }
    }

    pub(crate) fn from_bytes(chunk_size: usize, bytes: Vec<u8>) -> Self {
        let chunk_size = chunk_size.max(1);
        if bytes.is_empty() {
            return Self::empty(chunk_size, false);
        }
        let size = bytes.len() as u64;
        let chunks = if bytes.len() <= chunk_size {
            vec![ChunkSlot::Buffered(bytes)]
        } else {
            bytes
                .chunks(chunk_size)
                .map(|slice| ChunkSlot::Buffered(slice.to_vec()))
                .collect()
        };
        Self {
            chunk_size,
            size,
            chunks,
            seq_hasher: None,
            dirty: false,
        }
    }

    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub(crate) fn read_at<F>(
        &self,
        offset: u64,
        len: usize,
        mut read_link: F,
    ) -> Result<Vec<u8>, FsError>
    where
        F: FnMut(&Link) -> Result<Arc<Vec<u8>>, FsError>,
    {
        if offset >= self.size || len == 0 {
            return Ok(Vec::new());
        }
        let read_len = (len as u64).min(self.size - offset) as usize;
        let mut out = Vec::with_capacity(read_len);
        let mut pos = offset;
        let end = offset + read_len as u64;
        let cs = self.chunk_size as u64;

        while pos < end {
            let chunk_idx = (pos / cs) as usize;
            let in_chunk = (pos % cs) as usize;
            let take = ((end - pos) as usize).min(self.chunk_size - in_chunk);
            match &self.chunks[chunk_idx] {
                ChunkSlot::Buffered(buf) => {
                    let available = buf.len().saturating_sub(in_chunk).min(take);
                    out.extend_from_slice(&buf[in_chunk..in_chunk + available]);
                }
                ChunkSlot::Stored(link) => {
                    let data = read_link(link)?;
                    let available = data.len().saturating_sub(in_chunk).min(take);
                    out.extend_from_slice(&data[in_chunk..in_chunk + available]);
                }
            }
            pos += take as u64;
        }

        Ok(out)
    }

    pub(crate) fn write_at<S, F>(
        &mut self,
        offset: u64,
        data: &[u8],
        tree: &HashTree<S>,
        caches: &CacheStore,
        mut read_link: F,
    ) -> Result<(), FsError>
    where
        S: Store,
        F: FnMut(&Link) -> Result<Arc<Vec<u8>>, FsError>,
    {
        if data.is_empty() {
            return Ok(());
        }

        if let Some((ref mut hasher, ref mut hashed_len)) = self.seq_hasher {
            if offset == self.size && *hashed_len == self.size {
                hasher.update(data);
                *hashed_len = hashed_len.saturating_add(data.len() as u64);
            } else {
                self.seq_hasher = None;
            }
        }

        if offset > self.size {
            self.zero_extend_to(offset, &mut read_link)?;
        }

        let cs = self.chunk_size as u64;
        let mut pos = offset;
        let mut src_off = 0usize;

        while src_off < data.len() {
            let chunk_idx = (pos / cs) as usize;
            let in_chunk = (pos % cs) as usize;
            let take = (data.len() - src_off).min(self.chunk_size - in_chunk);
            let slice = &data[src_off..src_off + take];

            if chunk_idx == self.chunks.len() {
                let mut buf = Vec::with_capacity(in_chunk + take);
                buf.resize(in_chunk, 0);
                buf.extend_from_slice(slice);
                self.chunks.push(ChunkSlot::Buffered(buf));
            } else {
                let overwrites_full_chunk = in_chunk == 0
                    && (take == self.chunk_size
                        || (chunk_idx + 1 == self.chunks.len()
                            && pos.saturating_add(take as u64) >= self.size));
                if overwrites_full_chunk && matches!(self.chunks[chunk_idx], ChunkSlot::Stored(_)) {
                    self.chunks[chunk_idx] = ChunkSlot::Buffered(slice.to_vec());
                } else {
                    self.ensure_buffered(chunk_idx, &mut read_link)?;
                    if let ChunkSlot::Buffered(buf) = &mut self.chunks[chunk_idx] {
                        let needed = in_chunk + take;
                        if buf.len() < needed {
                            buf.resize(needed, 0);
                        }
                        buf[in_chunk..needed].copy_from_slice(slice);
                    }
                }
            }

            pos += take as u64;
            src_off += take;
        }

        let end = offset.saturating_add(data.len() as u64);
        if end > self.size {
            self.size = end;
        }
        self.dirty = true;

        self.spill_full_chunks_if_needed(tree, caches)?;
        Ok(())
    }

    pub(crate) fn truncate<F>(&mut self, new_size: u64, mut read_link: F) -> Result<(), FsError>
    where
        F: FnMut(&Link) -> Result<Arc<Vec<u8>>, FsError>,
    {
        if new_size == self.size {
            return Ok(());
        }

        if new_size == 0 {
            self.chunks.clear();
            self.size = 0;
            self.seq_hasher = Some((Sha256::new(), 0));
            self.dirty = true;
            return Ok(());
        }

        self.seq_hasher = None;

        if new_size < self.size {
            let cs = self.chunk_size as u64;
            let keep_chunks = new_size.div_ceil(cs) as usize;
            self.chunks.truncate(keep_chunks);
            let rem = (new_size % cs) as usize;
            if rem > 0 {
                let last_idx = keep_chunks - 1;
                self.ensure_buffered(last_idx, &mut read_link)?;
                if let ChunkSlot::Buffered(buf) = &mut self.chunks[last_idx] {
                    buf.truncate(rem);
                }
            }
            self.size = new_size;
            self.dirty = true;
            return Ok(());
        }

        self.zero_extend_to(new_size, &mut read_link)?;
        self.size = new_size;
        self.dirty = true;
        Ok(())
    }

    /// Encode dirty chunks and file tree nodes without mutating `self` or `caches` yet.
    /// Call `finish_commit` once the store `put_many` batch succeeds.
    pub(crate) fn prepare_commit<S, F>(
        &self,
        tree: &HashTree<S>,
        empty_blob_cid: Option<&Cid>,
        mut read_link: F,
    ) -> Result<PreparedCommit, FsError>
    where
        S: Store,
        F: FnMut(&Link) -> Result<Arc<Vec<u8>>, FsError>,
    {
        // 1. Empty file fast path.
        if self.size == 0 {
            let cid = if let Some(cached_empty) = empty_blob_cid {
                cached_empty.clone()
            } else {
                let (cid, _) = block_on(tree.put(&[]))?;
                cid
            };
            return Ok(PreparedCommit {
                cid,
                size: 0,
                link_type: LinkType::Blob,
                whole_file_hash: EMPTY_SHA256_HEX.to_string(),
                deferred_puts: Vec::new(),
                pending_chunks: Vec::new(),
                pending_file_nodes: Vec::new(),
            });
        }

        let encrypted = tree.is_encrypted();

        // 2. Single-chunk file fast path.
        if self.chunks.len() == 1 && self.size <= self.chunk_size as u64 {
            match &self.chunks[0] {
                ChunkSlot::Buffered(buf) => {
                    let plain_hash = if let Some((ref hasher, hashed_len)) = self.seq_hasher {
                        if hashed_len == self.size {
                            let digest = hasher.clone().finalize();
                            let mut h = [0u8; 32];
                            h.copy_from_slice(&digest);
                            h
                        } else {
                            sha256(buf)
                        }
                    } else {
                        sha256(buf)
                    };

                    let (stored_hash, stored_key, stored_bytes) =
                        encode_chunk_bytes(buf, encrypted, Some(plain_hash))?;
                    let cid = Cid {
                        hash: stored_hash,
                        key: stored_key,
                    };
                    let link = Link {
                        hash: stored_hash,
                        name: None,
                        size: self.size,
                        key: stored_key,
                        link_type: LinkType::Blob,
                        meta: None,
                    };
                    return Ok(PreparedCommit {
                        cid: cid.clone(),
                        size: self.size,
                        link_type: LinkType::Blob,
                        whole_file_hash: to_hex(&plain_hash),
                        deferred_puts: vec![(stored_hash, stored_bytes)],
                        pending_chunks: vec![(0, link, Arc::new(buf.clone()))],
                        pending_file_nodes: vec![(
                            cid,
                            Arc::new(CachedFileNode::SingleBlob { size: self.size }),
                        )],
                    });
                }
                ChunkSlot::Stored(link) => {
                    let hash_hex = if let Some((ref hasher, hashed_len)) = self.seq_hasher {
                        if hashed_len == self.size {
                            let digest = hasher.clone().finalize();
                            to_hex(&digest)
                        } else if link.key.is_none() {
                            to_hex(&link.hash)
                        } else {
                            let bytes = read_link(link)?;
                            to_hex(&sha256(&bytes))
                        }
                    } else if link.key.is_none() {
                        to_hex(&link.hash)
                    } else {
                        let bytes = read_link(link)?;
                        to_hex(&sha256(&bytes))
                    };
                    return Ok(PreparedCommit {
                        cid: link.to_cid(),
                        size: self.size,
                        link_type: LinkType::Blob,
                        whole_file_hash: hash_hex,
                        deferred_puts: Vec::new(),
                        pending_chunks: Vec::new(),
                        pending_file_nodes: Vec::new(),
                    });
                }
            }
        }

        // 3. Multi-chunk file path.
        let whole_file_hash = self.compute_whole_file_hash(&mut read_link)?;
        let mut deferred_puts: Vec<(Hash, Vec<u8>)> = Vec::new();
        let mut links: Vec<Link> = Vec::with_capacity(self.chunks.len());
        let mut pending_chunks: Vec<(usize, Link, Arc<Vec<u8>>)> = Vec::new();

        for (idx, slot) in self.chunks.iter().enumerate() {
            match slot {
                ChunkSlot::Stored(link) => {
                    links.push(link.clone());
                }
                ChunkSlot::Buffered(buf) => {
                    let (hash, key, stored_bytes) = encode_chunk_bytes(buf, encrypted, None)?;
                    let link = Link {
                        hash,
                        name: None,
                        size: buf.len() as u64,
                        key,
                        link_type: LinkType::Blob,
                        meta: None,
                    };
                    deferred_puts.push((hash, stored_bytes));
                    links.push(link.clone());
                    pending_chunks.push((idx, link, Arc::new(buf.clone())));
                }
            }
        }

        let mut raw_nodes: Vec<(Cid, TreeNode)> = Vec::new();
        let (root_cid, link_type) = build_tree_level(
            links,
            Some(self.size),
            tree.max_links(),
            encrypted,
            &mut deferred_puts,
            &mut raw_nodes,
        )?;

        let pending_file_nodes = raw_nodes
            .into_iter()
            .map(|(cid, node)| (cid, Arc::new(CachedFileNode::from_tree_node(node))))
            .collect();

        Ok(PreparedCommit {
            cid: root_cid,
            size: self.size,
            link_type,
            whole_file_hash,
            deferred_puts,
            pending_chunks,
            pending_file_nodes,
        })
    }

    pub(crate) fn finish_commit(
        &mut self,
        caches: &CacheStore,
        cid: &Cid,
        size: u64,
        pending_chunks: Vec<(usize, Link, Arc<Vec<u8>>)>,
        pending_file_nodes: Vec<(Cid, Arc<CachedFileNode>)>,
    ) {
        if size == 0 {
            self.chunks.clear();
        } else {
            for (idx, link, plain) in pending_chunks {
                caches.put_chunk(link.to_cid(), plain);
                if idx < self.chunks.len() {
                    self.chunks[idx] = ChunkSlot::Stored(link);
                }
            }
            for (node_cid, node) in pending_file_nodes {
                caches.put_file_node(node_cid, node);
            }
        }
        caches.put_file_size(cid.clone(), size);
        self.dirty = false;
    }

    fn compute_whole_file_hash<F>(&self, read_link: &mut F) -> Result<String, FsError>
    where
        F: FnMut(&Link) -> Result<Arc<Vec<u8>>, FsError>,
    {
        if let Some((ref hasher, hashed_len)) = self.seq_hasher {
            if hashed_len == self.size {
                let digest = hasher.clone().finalize();
                return Ok(to_hex(&digest));
            }
        }

        let mut hasher = Sha256::new();
        for slot in &self.chunks {
            match slot {
                ChunkSlot::Buffered(buf) => hasher.update(buf),
                ChunkSlot::Stored(link) => {
                    let bytes = read_link(link)?;
                    hasher.update(bytes.as_slice());
                }
            }
        }
        let digest = hasher.finalize();
        Ok(to_hex(&digest))
    }

    fn zero_extend_to<F>(&mut self, target: u64, read_link: &mut F) -> Result<(), FsError>
    where
        F: FnMut(&Link) -> Result<Arc<Vec<u8>>, FsError>,
    {
        if target <= self.size {
            return Ok(());
        }
        let cs = self.chunk_size as u64;

        if !self.chunks.is_empty() {
            let rem = (self.size % cs) as usize;
            if rem != 0 {
                let last_idx = self.chunks.len() - 1;
                let last_chunk_start = (last_idx as u64) * cs;
                let target_in_chunk = (target - last_chunk_start).min(cs) as usize;
                self.ensure_buffered(last_idx, read_link)?;
                if let ChunkSlot::Buffered(buf) = &mut self.chunks[last_idx] {
                    if buf.len() < target_in_chunk {
                        buf.resize(target_in_chunk, 0);
                    }
                }
                self.size = last_chunk_start + target_in_chunk as u64;
            }
        }

        while self.size < target {
            let take = (target - self.size).min(cs) as usize;
            self.chunks.push(ChunkSlot::Buffered(vec![0u8; take]));
            self.size += take as u64;
        }

        Ok(())
    }

    fn ensure_buffered<F>(&mut self, idx: usize, read_link: &mut F) -> Result<(), FsError>
    where
        F: FnMut(&Link) -> Result<Arc<Vec<u8>>, FsError>,
    {
        if let ChunkSlot::Stored(link) = &self.chunks[idx] {
            let bytes = read_link(link)?;
            self.chunks[idx] = ChunkSlot::Buffered((*bytes).clone());
        }
        Ok(())
    }

    fn spill_full_chunks_if_needed<S: Store>(
        &mut self,
        tree: &HashTree<S>,
        caches: &CacheStore,
    ) -> Result<(), FsError> {
        let buffered_count = self
            .chunks
            .iter()
            .filter(|slot| matches!(slot, ChunkSlot::Buffered(_)))
            .count();
        if buffered_count <= MAX_BUFFERED_CHUNKS {
            return Ok(());
        }

        let last_idx = self.chunks.len().saturating_sub(1);
        let encrypted = tree.is_encrypted();
        let mut batch: Vec<(Hash, Vec<u8>)> = Vec::new();
        let mut spilled: Vec<(usize, Link)> = Vec::new();

        for idx in 0..last_idx {
            if let ChunkSlot::Buffered(buf) = &self.chunks[idx] {
                if buf.len() == self.chunk_size {
                    let (hash, key, stored_bytes) = encode_chunk_bytes(buf, encrypted, None)?;
                    let link = Link {
                        hash,
                        name: None,
                        size: buf.len() as u64,
                        key,
                        link_type: LinkType::Blob,
                        meta: None,
                    };
                    batch.push((hash, stored_bytes));
                    spilled.push((idx, link));
                }
            }
        }

        if batch.is_empty() {
            return Ok(());
        }

        let store = tree.get_store();
        block_on(store.put_many(batch)).map_err(|e| FsError::Tree(e.to_string()))?;
        for (idx, link) in spilled {
            if let ChunkSlot::Buffered(buf) =
                std::mem::replace(&mut self.chunks[idx], ChunkSlot::Stored(link.clone()))
            {
                caches.put_chunk(link.to_cid(), Arc::new(buf));
            }
        }
        Ok(())
    }
}

fn encode_chunk_bytes(
    plaintext: &[u8],
    encrypted: bool,
    precomputed_plain_hash: Option<Hash>,
) -> Result<(Hash, Option<ObjectKey>, Vec<u8>), FsError> {
    if encrypted {
        let (ciphertext, key) = encrypt_object(plaintext, EncryptionMode::default())
            .map_err(|e| FsError::Tree(e.to_string()))?;
        let hash = sha256(&ciphertext);
        Ok((hash, Some(key), ciphertext))
    } else {
        let hash = precomputed_plain_hash.unwrap_or_else(|| sha256(plaintext));
        Ok((hash, None, plaintext.to_vec()))
    }
}

fn build_tree_level(
    links: Vec<Link>,
    total_size: Option<u64>,
    max_links: usize,
    encrypted: bool,
    pending_puts: &mut Vec<(Hash, Vec<u8>)>,
    pending_nodes: &mut Vec<(Cid, TreeNode)>,
) -> Result<(Cid, LinkType), FsError> {
    if links.len() == 1 {
        if let Some(ts) = total_size {
            if links[0].size == ts {
                return Ok((links[0].to_cid(), links[0].link_type));
            }
        }
    }

    if links.len() <= max_links {
        let node = TreeNode {
            node_type: LinkType::File,
            links,
        };
        let (encoded, plain_hash) =
            encode_and_hash(&node).map_err(|e| FsError::Tree(e.to_string()))?;
        let (hash, key, stored) = encode_chunk_bytes(&encoded, encrypted, Some(plain_hash))?;
        let cid = Cid { hash, key };
        pending_puts.push((hash, stored));
        pending_nodes.push((cid.clone(), node));
        return Ok((cid, LinkType::File));
    }

    let mut sub_links = Vec::with_capacity(links.len().div_ceil(max_links));
    for batch in links.chunks(max_links) {
        let batch_size: u64 = batch.iter().map(|l| l.size).sum();
        let (sub_cid, sub_type) = build_tree_level(
            batch.to_vec(),
            Some(batch_size),
            max_links,
            encrypted,
            pending_puts,
            pending_nodes,
        )?;
        sub_links.push(Link {
            hash: sub_cid.hash,
            name: None,
            size: batch_size,
            key: sub_cid.key,
            link_type: sub_type,
            meta: None,
        });
    }

    build_tree_level(
        sub_links,
        total_size,
        max_links,
        encrypted,
        pending_puts,
        pending_nodes,
    )
}
