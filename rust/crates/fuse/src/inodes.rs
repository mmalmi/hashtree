use std::collections::{HashMap, VecDeque};

use hashtree_core::{Cid, LinkType};

use crate::{FsError, DIRECTORY_REFRESH_SENTINEL_NAME, ROOT_INODE};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResolvedEntry {
    pub(crate) cid: Cid,
    pub(crate) link_type: LinkType,
    pub(crate) size: u64,
    pub(crate) meta: Option<HashMap<String, serde_json::Value>>,
}

#[derive(Debug, Clone)]
pub(crate) struct EntrySummary {
    pub(crate) cid: Cid,
    pub(crate) link_type: LinkType,
    pub(crate) size: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedResolution {
    pub(crate) root_version: u64,
    pub(crate) entry: ResolvedEntry,
}

#[derive(Debug, Clone)]
struct InodeRecord {
    parent: u64,
    name: String,
    cached: Option<CachedResolution>,
}

/// Consolidated O(1) inode table mapping inodes <-> parent/child relationships
/// and root-versioned resolved metadata.
pub(crate) struct InodeTable {
    records: HashMap<u64, InodeRecord>,
    /// parent_inode -> (child_name -> child_inode).
    /// Nested map enables zero-allocation lookup by `(parent, name: &str)`.
    children: HashMap<u64, HashMap<String, u64>>,
    next_inode: u64,
}

impl InodeTable {
    pub(crate) fn new(root_cid: Cid, root_version: u64) -> Self {
        let mut records = HashMap::new();
        records.insert(
            ROOT_INODE,
            InodeRecord {
                parent: ROOT_INODE,
                name: String::new(),
                cached: Some(CachedResolution {
                    root_version,
                    entry: ResolvedEntry {
                        cid: root_cid,
                        link_type: LinkType::Dir,
                        size: 0,
                        meta: None,
                    },
                }),
            },
        );
        Self {
            records,
            children: HashMap::new(),
            next_inode: ROOT_INODE + 1,
        }
    }

    pub(crate) fn exists(&self, inode: u64) -> bool {
        self.records.contains_key(&inode)
    }

    pub(crate) fn parent_inode(&self, inode: u64) -> u64 {
        self.records
            .get(&inode)
            .map(|record| record.parent)
            .unwrap_or(ROOT_INODE)
    }

    pub(crate) fn is_sentinel(&self, inode: u64) -> Result<bool, FsError> {
        let record = self.records.get(&inode).ok_or(FsError::NotFound)?;
        Ok(inode != ROOT_INODE && record.name == DIRECTORY_REFRESH_SENTINEL_NAME)
    }

    pub(crate) fn path_for_inode(&self, inode: u64) -> Result<Vec<String>, FsError> {
        if !self.records.contains_key(&inode) {
            return Err(FsError::NotFound);
        }
        if inode == ROOT_INODE {
            return Ok(Vec::new());
        }

        let mut segments = Vec::new();
        let mut cur = inode;
        while cur != ROOT_INODE {
            let record = self.records.get(&cur).ok_or(FsError::NotFound)?;
            segments.push(record.name.clone());
            cur = record.parent;
        }
        segments.reverse();
        Ok(segments)
    }

    /// Return the ancestor chain from `ROOT_INODE` down to `inode` inclusive.
    /// Each element is `(inode, segment_name)` where `ROOT_INODE` has an empty name.
    pub(crate) fn ancestor_chain(&self, inode: u64) -> Result<Vec<(u64, String)>, FsError> {
        if !self.records.contains_key(&inode) {
            return Err(FsError::NotFound);
        }
        let mut chain = Vec::new();
        let mut cur = inode;
        loop {
            let record = self.records.get(&cur).ok_or(FsError::NotFound)?;
            chain.push((cur, record.name.clone()));
            if cur == ROOT_INODE {
                break;
            }
            cur = record.parent;
        }
        chain.reverse();
        Ok(chain)
    }

    /// Return the nearest ancestor (including `inode` itself) that already has a
    /// cached resolution for `root_version`, plus the descending `(inode, name)`
    /// suffix from that ancestor's child down to `inode`.
    pub(crate) fn resolution_prefix(
        &self,
        inode: u64,
        root_version: u64,
    ) -> Result<(u64, Option<ResolvedEntry>, Vec<(u64, String)>), FsError> {
        if !self.records.contains_key(&inode) {
            return Err(FsError::NotFound);
        }
        let mut suffix = Vec::new();
        let mut cur = inode;
        loop {
            let record = self.records.get(&cur).ok_or(FsError::NotFound)?;
            if let Some(cached) = &record.cached {
                if cached.root_version == root_version {
                    suffix.reverse();
                    return Ok((cur, Some(cached.entry.clone()), suffix));
                }
            }
            if cur == ROOT_INODE {
                suffix.reverse();
                return Ok((ROOT_INODE, None, suffix));
            }
            suffix.push((cur, record.name.clone()));
            cur = record.parent;
        }
    }

    pub(crate) fn cached_summary(
        &self,
        inode: u64,
        root_version: u64,
    ) -> Result<Option<EntrySummary>, FsError> {
        let record = self.records.get(&inode).ok_or(FsError::NotFound)?;
        Ok(record
            .cached
            .as_ref()
            .filter(|cached| cached.root_version == root_version)
            .map(|cached| EntrySummary {
                cid: cached.entry.cid.clone(),
                link_type: cached.entry.link_type,
                size: cached.entry.size,
            }))
    }

    pub(crate) fn set_cached(&mut self, inode: u64, root_version: u64, entry: ResolvedEntry) {
        if let Some(record) = self.records.get_mut(&inode) {
            record.cached = Some(CachedResolution {
                root_version,
                entry,
            });
        }
    }

    pub(crate) fn set_root_cached(&mut self, root_cid: Cid, root_version: u64) {
        self.set_cached(
            ROOT_INODE,
            root_version,
            ResolvedEntry {
                cid: root_cid,
                link_type: LinkType::Dir,
                size: 0,
                meta: None,
            },
        );
    }

    pub(crate) fn lookup_child_inode(&self, parent: u64, name: &str) -> Option<u64> {
        self.children
            .get(&parent)
            .and_then(|map| map.get(name))
            .copied()
    }

    pub(crate) fn children_snapshot(&self, parent: u64) -> Option<HashMap<String, u64>> {
        self.children.get(&parent).cloned()
    }

    pub(crate) fn get_or_create_child(
        &mut self,
        parent: u64,
        name: &str,
        cached: Option<CachedResolution>,
    ) -> Result<u64, FsError> {
        if !self.records.contains_key(&parent) {
            return Err(FsError::NotFound);
        }

        if let Some(&existing) = self.children.get(&parent).and_then(|map| map.get(name)) {
            if let Some(cached) = cached {
                if let Some(record) = self.records.get_mut(&existing) {
                    record.cached = Some(cached);
                }
            }
            return Ok(existing);
        }

        let inode = self.next_inode;
        self.next_inode += 1;
        let name_owned = name.to_string();
        self.records.insert(
            inode,
            InodeRecord {
                parent,
                name: name_owned.clone(),
                cached,
            },
        );
        self.children
            .entry(parent)
            .or_default()
            .insert(name_owned, inode);
        Ok(inode)
    }

    pub(crate) fn is_descendant_or_self(&self, candidate: u64, ancestor: u64) -> bool {
        let mut cur = candidate;
        loop {
            if cur == ancestor {
                return true;
            }
            if cur == ROOT_INODE {
                return false;
            }
            match self.records.get(&cur) {
                Some(record) if record.parent != cur => cur = record.parent,
                _ => return false,
            }
        }
    }

    /// Move child `(old_parent, old_name)` to `(new_parent, new_name)`.
    /// Drops any previously mapped inode at `(new_parent, new_name)` and returns
    /// `(moved_inode, dropped_inodes)`.
    pub(crate) fn rename_child(
        &mut self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
        cached: CachedResolution,
    ) -> Result<(u64, Vec<u64>), FsError> {
        if !self.records.contains_key(&old_parent) || !self.records.contains_key(&new_parent) {
            return Err(FsError::NotFound);
        }

        let moved_inode = self.get_or_create_child(old_parent, old_name, None)?;
        let mut dropped = Vec::new();
        if let Some(existing_target) = self.lookup_child_inode(new_parent, new_name) {
            if existing_target != moved_inode {
                dropped = self.remove_subtree(existing_target);
            }
        }

        if let Some(old_map) = self.children.get_mut(&old_parent) {
            old_map.remove(old_name);
            if old_map.is_empty() {
                self.children.remove(&old_parent);
            }
        }
        self.children
            .entry(new_parent)
            .or_default()
            .insert(new_name.to_string(), moved_inode);

        if let Some(record) = self.records.get_mut(&moved_inode) {
            record.parent = new_parent;
            record.name = new_name.to_string();
            record.cached = Some(cached);
        }

        Ok((moved_inode, dropped))
    }

    /// Remove `inode` and all of its descendants from the table.
    /// Returns the list of removed inodes.
    pub(crate) fn remove_subtree(&mut self, root_inode: u64) -> Vec<u64> {
        if root_inode == ROOT_INODE {
            return Vec::new();
        }
        let Some(root_record) = self.records.remove(&root_inode) else {
            return Vec::new();
        };

        if let Some(parent_children) = self.children.get_mut(&root_record.parent) {
            parent_children.remove(&root_record.name);
            if parent_children.is_empty() {
                self.children.remove(&root_record.parent);
            }
        }

        let mut removed = vec![root_inode];
        let mut queue = VecDeque::new();
        queue.push_back(root_inode);

        while let Some(dir_inode) = queue.pop_front() {
            if let Some(child_map) = self.children.remove(&dir_inode) {
                for child_inode in child_map.into_values() {
                    if self.records.remove(&child_inode).is_some() {
                        removed.push(child_inode);
                        queue.push_back(child_inode);
                    }
                }
            }
        }

        removed
    }

    pub(crate) fn remove_child_by_name(&mut self, parent: u64, name: &str) -> Vec<u64> {
        if let Some(child_inode) = self.lookup_child_inode(parent, name) {
            self.remove_subtree(child_inode)
        } else {
            Vec::new()
        }
    }
}
