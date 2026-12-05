use std::sync::Arc;

use futures::executor::block_on;
use hashtree_core::{
    decode_tree_node, decrypt_object, encode_and_hash, encrypt_object, is_tree_node, sha256, Cid,
    DirEntry as CoreDirEntry, EncryptionMode, Hash, HashTree, HashTreeConfig, Link, LinkType,
    ObjectKey, Store, TreeNode,
};

use crate::cache::{CachedDir, CachedDirEntry, CachedFileNode, MAX_CACHEABLE_CHUNK_BYTES};
use crate::inodes::ResolvedEntry;
use crate::{FsError, HashtreeFuse, RootState, ROOT_INODE};

pub(crate) enum DirMutation {
    Set {
        name: String,
        entry: ResolvedEntry,
    },
    Remove {
        name: String,
    },
    SameDirRename {
        old_name: String,
        new_name: String,
        entry: ResolvedEntry,
    },
}

pub(crate) struct BuiltRootMutation {
    pub(crate) new_root: Cid,
    pub(crate) updated_chain: Vec<(u64, ResolvedEntry)>,
    pub(crate) pending_puts: Vec<(Hash, Vec<u8>)>,
    pub(crate) pending_dirs: Vec<(Cid, Arc<CachedDir>)>,
}

impl<S: Store> HashtreeFuse<S> {
    pub(crate) fn get_cached_dir(&self, dir_cid: &Cid) -> Result<Arc<CachedDir>, FsError> {
        if let Some(cached) = self.caches.get_dir(dir_cid) {
            return Ok(cached);
        }
        let entries = block_on(self.tree.list_directory(dir_cid))?;
        let cached = Arc::new(CachedDir::from_tree_entries(entries));
        self.caches.put_dir(dir_cid.clone(), cached.clone());
        Ok(cached)
    }

    pub(crate) fn resolve_inode_entry(
        &self,
        inode: u64,
        state: &RootState,
    ) -> Result<ResolvedEntry, FsError> {
        if inode == ROOT_INODE {
            return Ok(ResolvedEntry {
                cid: state.cid.clone(),
                link_type: LinkType::Dir,
                size: 0,
                meta: None,
            });
        }

        let (start_inode, start_entry, suffix) = self
            .inodes
            .read()
            .unwrap()
            .resolution_prefix(inode, state.version)?;

        let mut current = match start_entry {
            Some(entry) => entry,
            None => {
                debug_assert_eq!(start_inode, ROOT_INODE);
                ResolvedEntry {
                    cid: state.cid.clone(),
                    link_type: LinkType::Dir,
                    size: 0,
                    meta: None,
                }
            }
        };

        if suffix.is_empty() {
            return Ok(current);
        }

        let mut resolved_steps = Vec::with_capacity(suffix.len());
        for (step_inode, segment) in suffix {
            if !current.link_type.is_directory_like() {
                return Err(FsError::NotDir);
            }
            let dir = self.get_cached_dir(&current.cid)?;
            let next = dir.get(&segment).ok_or(FsError::NotFound)?.clone();
            resolved_steps.push((step_inode, next.clone()));
            current = next;
        }

        let mut table = self.inodes.write().unwrap();
        if start_inode == ROOT_INODE {
            table.set_root_cached(state.cid.clone(), state.version);
        }
        for (step_inode, step_entry) in resolved_steps {
            table.set_cached(step_inode, state.version, step_entry);
        }
        Ok(current)
    }

    pub(crate) fn resolve_dir_cid_for_inode(
        &self,
        inode: u64,
        state: &RootState,
    ) -> Result<Cid, FsError> {
        if inode == ROOT_INODE {
            return Ok(state.cid.clone());
        }
        let summary = self
            .inodes
            .read()
            .unwrap()
            .cached_summary(inode, state.version)?;
        if let Some(summary) = summary {
            if !summary.link_type.is_directory_like() {
                return Err(FsError::NotDir);
            }
            return Ok(summary.cid);
        }

        let entry = self.resolve_inode_entry(inode, state)?;
        if !entry.link_type.is_directory_like() {
            return Err(FsError::NotDir);
        }
        Ok(entry.cid)
    }

    pub(crate) fn mutate_directory_and_commit(
        &self,
        dir_inode: u64,
        mutation: DirMutation,
        mut extra_puts: Vec<(Hash, Vec<u8>)>,
    ) -> Result<u64, FsError> {
        let state = self.root_state();
        let built = self.build_mutated_root(&state.cid, dir_inode, mutation, &state, true)?;
        extra_puts.extend(built.pending_puts);
        self.flush_pending_puts_and_dirs(extra_puts, built.pending_dirs)?;
        self.commit_new_root(built.new_root, built.updated_chain)
    }

    pub(crate) fn flush_pending_puts_and_dirs(
        &self,
        pending_puts: Vec<(Hash, Vec<u8>)>,
        pending_dirs: Vec<(Cid, Arc<CachedDir>)>,
    ) -> Result<(), FsError> {
        if !pending_puts.is_empty() {
            let store = self.tree.get_store();
            if pending_puts.len() == 1 {
                let (hash, bytes) = pending_puts.into_iter().next().unwrap();
                block_on(store.put(hash, bytes)).map_err(|e| FsError::Tree(e.to_string()))?;
            } else {
                block_on(store.put_many(pending_puts)).map_err(|e| FsError::Tree(e.to_string()))?;
            }
        }
        for (cid, dir) in pending_dirs {
            self.caches.put_dir(cid, dir);
        }
        Ok(())
    }

    pub(crate) fn build_mutated_root(
        &self,
        base_root: &Cid,
        dir_inode: u64,
        mutation: DirMutation,
        state: &RootState,
        use_inode_cache: bool,
    ) -> Result<BuiltRootMutation, FsError> {
        let chain = self.inodes.read().unwrap().ancestor_chain(dir_inode)?;
        let mut dir_cids: Vec<(u64, String, Cid, LinkType)> = Vec::with_capacity(chain.len());

        let mut cur_cid = base_root.clone();
        dir_cids.push((ROOT_INODE, String::new(), cur_cid.clone(), LinkType::Dir));

        for (step_inode, seg_name) in chain.iter().skip(1) {
            if use_inode_cache {
                let summary = self
                    .inodes
                    .read()
                    .unwrap()
                    .cached_summary(*step_inode, state.version)?;
                if let Some(summary) = summary {
                    if !summary.link_type.is_directory_like() {
                        return Err(FsError::NotDir);
                    }
                    cur_cid = summary.cid.clone();
                    dir_cids.push((
                        *step_inode,
                        seg_name.clone(),
                        summary.cid,
                        summary.link_type,
                    ));
                    continue;
                }
            }
            let parent_dir = self.get_cached_dir(&cur_cid)?;
            let child = parent_dir.get(seg_name).ok_or(FsError::NotFound)?;
            if !child.link_type.is_directory_like() {
                return Err(FsError::NotDir);
            }
            cur_cid = child.cid.clone();
            dir_cids.push((
                *step_inode,
                seg_name.clone(),
                child.cid.clone(),
                child.link_type,
            ));
        }

        let target_old_cid = &dir_cids.last().unwrap().2;
        let target_dir = self.get_cached_dir(target_old_cid)?;
        let mut next_entries: Vec<CachedDirEntry> = match mutation {
            DirMutation::Set { name, entry } => {
                let mut entries: Vec<CachedDirEntry> = target_dir
                    .entries
                    .iter()
                    .filter(|item| item.name != name)
                    .cloned()
                    .collect();
                entries.push(CachedDirEntry { name, entry });
                entries
            }
            DirMutation::Remove { name } => target_dir
                .entries
                .iter()
                .filter(|item| item.name != name)
                .cloned()
                .collect(),
            DirMutation::SameDirRename {
                old_name,
                new_name,
                entry,
            } => {
                let mut entries: Vec<CachedDirEntry> = target_dir
                    .entries
                    .iter()
                    .filter(|item| item.name != old_name && item.name != new_name)
                    .cloned()
                    .collect();
                entries.push(CachedDirEntry {
                    name: new_name,
                    entry,
                });
                entries
            }
        };

        next_entries.sort_by(|a, b| a.name.cmp(&b.name));

        let mut pending_puts = Vec::with_capacity(dir_cids.len());
        let mut pending_dirs = Vec::with_capacity(dir_cids.len());

        let mut child_cid = self.encode_or_put_directory(
            target_old_cid,
            next_entries,
            &mut pending_puts,
            &mut pending_dirs,
        )?;

        let mut updated_chain: Vec<(u64, ResolvedEntry)> = Vec::with_capacity(dir_cids.len());
        let leaf_meta = dir_cids.last().unwrap();
        updated_chain.push((
            leaf_meta.0,
            ResolvedEntry {
                cid: child_cid.clone(),
                link_type: leaf_meta.3,
                size: 0,
                meta: None,
            },
        ));

        for idx in (0..dir_cids.len() - 1).rev() {
            let (ancestor_inode, _, ref ancestor_old_cid, ancestor_link_type) = dir_cids[idx];
            let child_name = &dir_cids[idx + 1].1;
            let ancestor_dir = self.get_cached_dir(ancestor_old_cid)?;

            let mut updated_entries = Vec::with_capacity(ancestor_dir.entries.len());
            for item in &ancestor_dir.entries {
                if item.name == *child_name {
                    updated_entries.push(CachedDirEntry {
                        name: item.name.clone(),
                        entry: ResolvedEntry {
                            cid: child_cid.clone(),
                            link_type: item.entry.link_type,
                            size: 0,
                            meta: item.entry.meta.clone(),
                        },
                    });
                } else {
                    updated_entries.push(item.clone());
                }
            }

            child_cid = self.encode_or_put_directory(
                ancestor_old_cid,
                updated_entries,
                &mut pending_puts,
                &mut pending_dirs,
            )?;
            updated_chain.push((
                ancestor_inode,
                ResolvedEntry {
                    cid: child_cid.clone(),
                    link_type: ancestor_link_type,
                    size: 0,
                    meta: None,
                },
            ));
        }

        Ok(BuiltRootMutation {
            new_root: child_cid,
            updated_chain,
            pending_puts,
            pending_dirs,
        })
    }

    fn encode_or_put_directory(
        &self,
        original_cid: &Cid,
        sorted_entries: Vec<CachedDirEntry>,
        pending_puts: &mut Vec<(Hash, Vec<u8>)>,
        pending_dirs: &mut Vec<(Cid, Arc<CachedDir>)>,
    ) -> Result<Cid, FsError> {
        let use_rnd_v1 = original_cid
            .key
            .is_some_and(|key| key.mode() == EncryptionMode::RndV1);

        // Single-node directories (<= max_links) are encoded directly into `pending_puts`
        // so the entire ancestor chain is persisted in ONE `store.put_many` transaction.
        if sorted_entries.len() <= self.tree.max_links() {
            let links: Vec<Link> = sorted_entries
                .iter()
                .map(|item| Link {
                    hash: item.entry.cid.hash,
                    name: Some(item.name.clone()),
                    size: item.entry.size,
                    key: item.entry.cid.key,
                    link_type: item.entry.link_type,
                    meta: item.entry.meta.clone(),
                })
                .collect();
            let node = TreeNode {
                node_type: LinkType::Dir,
                links,
            };
            let (encoded, plain_hash) =
                encode_and_hash(&node).map_err(|e| FsError::Tree(e.to_string()))?;

            let (hash, key, stored): (Hash, Option<ObjectKey>, Vec<u8>) = if use_rnd_v1 {
                let (ciphertext, key) = encrypt_object(&encoded, EncryptionMode::RndV1)
                    .map_err(|e| FsError::Tree(e.to_string()))?;
                (sha256(&ciphertext), Some(key), ciphertext)
            } else if self.tree.is_encrypted() {
                let (ciphertext, key) = encrypt_object(&encoded, EncryptionMode::default())
                    .map_err(|e| FsError::Tree(e.to_string()))?;
                (sha256(&ciphertext), Some(key), ciphertext)
            } else {
                (plain_hash, None, encoded)
            };

            let cid = Cid { hash, key };
            pending_puts.push((hash, stored));
            pending_dirs.push((
                cid.clone(),
                Arc::new(CachedDir::from_resolved(sorted_entries)),
            ));
            return Ok(cid);
        }

        // Fanout directory (> max_links): delegate to HashTree::put_directory for BUD-17 layout.
        let core_entries: Vec<CoreDirEntry> = sorted_entries
            .iter()
            .map(|item| CoreDirEntry {
                name: item.name.clone(),
                hash: item.entry.cid.hash,
                size: item.entry.size,
                key: item.entry.cid.key,
                link_type: item.entry.link_type,
                meta: item.entry.meta.clone(),
            })
            .collect();

        let new_cid = if use_rnd_v1 {
            let writer = HashTree::new(
                HashTreeConfig::new(self.tree.get_store())
                    .with_chunk_size(self.tree.chunk_size())
                    .with_max_links(self.tree.max_links()),
            )
            .with_encryption_mode(EncryptionMode::RndV1);
            block_on(writer.put_directory(core_entries))?
        } else {
            block_on(self.tree.put_directory(core_entries))?
        };

        pending_dirs.push((
            new_cid.clone(),
            Arc::new(CachedDir::from_resolved(sorted_entries)),
        ));
        Ok(new_cid)
    }

    pub(crate) fn load_file_node(&self, cid: &Cid) -> Result<Arc<CachedFileNode>, FsError> {
        if let Some(cached) = self.caches.get_file_node(cid) {
            return Ok(cached);
        }

        let stored = block_on(self.tree.get_blob(&cid.hash))?.ok_or(FsError::NotFound)?;
        let decrypted = decrypt_cid_root_bytes(cid, stored)?;

        if is_tree_node(&decrypted) {
            let node = decode_tree_node(&decrypted).map_err(|e| FsError::Tree(e.to_string()))?;
            let cached = Arc::new(CachedFileNode::from_tree_node(node));
            self.caches.put_file_node(cid.clone(), cached.clone());
            return Ok(cached);
        }

        let size = decrypted.len() as u64;
        let cached = Arc::new(CachedFileNode::SingleBlob { size });
        self.caches.put_chunk(cid.clone(), Arc::new(decrypted));
        self.caches.put_file_node(cid.clone(), cached.clone());
        self.caches.put_file_size(cid.clone(), size);
        Ok(cached)
    }

    pub(crate) fn read_link_cached(&self, link: &Link) -> Result<Arc<Vec<u8>>, FsError> {
        let cid = link.to_cid();
        if let Some(cached) = self.caches.get_chunk(&cid) {
            return Ok(cached);
        }

        let stored = block_on(self.tree.get_blob(&link.hash))?.ok_or(FsError::NotFound)?;
        let plain = match &link.key {
            Some(key) => decrypt_object(&stored, key).map_err(|e| FsError::Tree(e.to_string()))?,
            None => stored,
        };
        let arc = Arc::new(plain);
        self.caches.put_chunk(cid, arc.clone());
        Ok(arc)
    }

    pub(crate) fn read_file_range_cached(
        &self,
        cid: &Cid,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, FsError> {
        let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        self.append_cached_range(cid, offset, offset.saturating_add(len), &mut out)?;
        Ok(out)
    }

    fn append_cached_range(
        &self,
        cid: &Cid,
        start: u64,
        end: u64,
        out: &mut Vec<u8>,
    ) -> Result<(), FsError> {
        if start >= end {
            return Ok(());
        }

        let node = self.load_file_node(cid)?;
        match node.as_ref() {
            CachedFileNode::SingleBlob { size } => {
                let actual_end = end.min(*size);
                if start >= actual_end {
                    return Ok(());
                }
                if let Some(cached) = self.caches.get_chunk(cid) {
                    let s = usize::try_from(start).unwrap_or(cached.len());
                    let e = usize::try_from(actual_end)
                        .unwrap_or(cached.len())
                        .min(cached.len());
                    if s < e {
                        out.extend_from_slice(&cached[s..e]);
                    }
                    return Ok(());
                }

                if cid.key.is_none() && *size > MAX_CACHEABLE_CHUNK_BYTES as u64 {
                    let store = self.tree.get_store();
                    let slice = block_on(store.get_range(&cid.hash, start, actual_end - 1))
                        .map_err(|e| FsError::Tree(e.to_string()))?
                        .ok_or(FsError::NotFound)?;
                    out.extend_from_slice(&slice);
                    return Ok(());
                }

                let stored = block_on(self.tree.get_blob(&cid.hash))?.ok_or(FsError::NotFound)?;
                let plain = decrypt_cid_root_bytes(cid, stored)?;
                let s = usize::try_from(start).unwrap_or(plain.len());
                let e = usize::try_from(actual_end)
                    .unwrap_or(plain.len())
                    .min(plain.len());
                if s < e {
                    out.extend_from_slice(&plain[s..e]);
                }
                self.caches.put_chunk(cid.clone(), Arc::new(plain));
                Ok(())
            }
            CachedFileNode::Tree {
                cumulative_ends,
                links,
                ..
            } => {
                let mut pos = start;
                let Some((mut idx, mut link_start)) = node.find_offset(pos) else {
                    return Ok(());
                };

                while pos < end && idx < links.len() {
                    let link = &links[idx];
                    let link_end = cumulative_ends[idx];
                    if link_end <= pos {
                        idx += 1;
                        link_start = link_end;
                        continue;
                    }

                    let rel_start = pos - link_start;
                    let rel_end = end.min(link_end) - link_start;
                    if rel_start < rel_end {
                        let link_cid = link.to_cid();
                        if link.link_type == LinkType::File {
                            self.append_cached_range(&link_cid, rel_start, rel_end, out)?;
                        } else if let Some(cached) = self.caches.get_chunk(&link_cid) {
                            let s = usize::try_from(rel_start).unwrap_or(cached.len());
                            let e = usize::try_from(rel_end)
                                .unwrap_or(cached.len())
                                .min(cached.len());
                            if s < e {
                                out.extend_from_slice(&cached[s..e]);
                            }
                        } else if link.key.is_none() && link.size > MAX_CACHEABLE_CHUNK_BYTES as u64
                        {
                            let store = self.tree.get_store();
                            let slice =
                                block_on(store.get_range(&link.hash, rel_start, rel_end - 1))
                                    .map_err(|e| FsError::Tree(e.to_string()))?
                                    .ok_or(FsError::NotFound)?;
                            out.extend_from_slice(&slice);
                        } else {
                            let stored = block_on(self.tree.get_blob(&link.hash))?
                                .ok_or(FsError::NotFound)?;
                            let plain = match &link.key {
                                Some(key) => decrypt_object(&stored, key)
                                    .map_err(|e| FsError::Tree(e.to_string()))?,
                                None => stored,
                            };

                            if let Some(child_tree) = decode_linked_file_node(link, &plain)? {
                                let cached_sub =
                                    Arc::new(CachedFileNode::from_tree_node(child_tree));
                                self.caches.put_file_node(link_cid.clone(), cached_sub);
                                self.append_cached_range(&link_cid, rel_start, rel_end, out)?;
                            } else {
                                let s = usize::try_from(rel_start).unwrap_or(plain.len());
                                let e = usize::try_from(rel_end)
                                    .unwrap_or(plain.len())
                                    .min(plain.len());
                                if s < e {
                                    out.extend_from_slice(&plain[s..e]);
                                }
                                self.caches.put_chunk(link_cid, Arc::new(plain));
                            }
                        }
                    }

                    pos = link_end;
                    idx += 1;
                    link_start = link_end;
                }

                Ok(())
            }
        }
    }
}

fn decrypt_cid_root_bytes(cid: &Cid, data: Vec<u8>) -> Result<Vec<u8>, FsError> {
    let Some(key) = &cid.key else {
        return Ok(data);
    };

    match decrypt_object(&data, key) {
        Ok(decrypted) => Ok(decrypted),
        Err(_) if key.mode() == EncryptionMode::LegacyChk && is_tree_node(&data) => Ok(data),
        Err(error) => Err(FsError::Tree(error.to_string())),
    }
}

fn decode_linked_file_node(link: &Link, data: &[u8]) -> Result<Option<TreeNode>, FsError> {
    match link.link_type {
        LinkType::File => match decode_tree_node(data) {
            Ok(node) => Ok(Some(node)),
            Err(_) if link.size == data.len() as u64 => Ok(None),
            Err(err) => Err(FsError::Tree(err.to_string())),
        },
        LinkType::Blob => {
            if link.size == data.len() as u64 {
                return Ok(None);
            }
            match decode_tree_node(data) {
                Ok(node) if node.node_type == LinkType::File => Ok(Some(node)),
                _ => Ok(None),
            }
        }
        LinkType::Dir | LinkType::Fanout => Ok(None),
    }
}
