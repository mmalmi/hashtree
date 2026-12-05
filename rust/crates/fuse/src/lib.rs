use std::collections::{HashMap, HashSet};
#[cfg(any(feature = "fuse", test))]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use futures::executor::block_on;
use hashtree_core::{Cid, HashTree, HashTreeConfig, HashTreeError, Link, LinkType, Store};
use thiserror::Error;

mod cache;
mod diff;
#[cfg(feature = "fuse")]
mod fuse_impl;
mod inodes;
#[cfg(all(test, feature = "fuse", target_os = "linux"))]
mod linux_mount_tests;
#[cfg(test)]
mod tests;
mod tree_io;
mod write_buffer;

use cache::{CacheStore, CachedDir, CachedFileNode};
#[cfg(feature = "fuse")]
use diff::FuseInvalidation;
use inodes::{CachedResolution, EntrySummary, InodeTable, ResolvedEntry};
use tree_io::DirMutation;
use write_buffer::{ChunkedFileBuffer, EMPTY_SHA256_HEX};

pub const ROOT_INODE: u64 = 1;
// Virtual entry used only to wake Linux directory monitors after remote root updates.
pub const DIRECTORY_REFRESH_SENTINEL_NAME: &str = "iris-drive-refresh";
const WHOLE_FILE_HASH_META_KEY: &str = "whole_file_hash";

#[derive(Debug, Error)]
pub enum FsError {
    #[error("root hash is not a directory")]
    InvalidRoot,
    #[error("entry not found")]
    NotFound,
    #[error("not a directory")]
    NotDir,
    #[error("is a directory")]
    IsDir,
    #[error("entry already exists")]
    AlreadyExists,
    #[error("directory not empty")]
    NotEmpty,
    #[error("invalid entry name")]
    InvalidName,
    #[error("tree error: {0}")]
    Tree(String),
    #[error("publish error: {0}")]
    Publish(String),
}

impl From<HashTreeError> for FsError {
    fn from(err: HashTreeError) -> Self {
        FsError::Tree(err.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryAttr {
    pub inode: u64,
    pub size: u64,
    pub kind: EntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub inode: u64,
    pub name: String,
    pub kind: EntryKind,
}

pub trait RootPublisher: Send + Sync {
    fn publish(&self, cid: &Cid) -> Result<(), FsError>;
}

#[derive(Debug, Clone)]
pub(crate) struct RootState {
    pub(crate) cid: Cid,
    pub(crate) version: u64,
}

#[cfg(any(feature = "fuse", test))]
#[derive(Debug, Clone, Copy)]
struct OpenWriteHandle {
    sync: bool,
}

#[cfg(any(feature = "fuse", test))]
#[derive(Default)]
struct OpenHandleTable {
    write_handles: HashMap<u64, OpenWriteHandle>,
    writers_per_inode: HashMap<u64, usize>,
    dir_handles: HashMap<u64, Arc<DirSnapshot>>,
}

#[cfg(any(feature = "fuse", test))]
pub(crate) struct DirSnapshot {
    pub(crate) root_version: u64,
    pub(crate) entries: Vec<(u64, EntryKind, String)>,
}

pub struct HashtreeFuseInner<S: Store> {
    pub(crate) tree: HashTree<S>,
    root: RwLock<RootState>,
    pub(crate) inodes: RwLock<InodeTable>,
    pub(crate) caches: CacheStore,
    empty_blob_cid: Mutex<Option<Cid>>,
    dirty_files: RwLock<HashMap<u64, Arc<Mutex<ChunkedFileBuffer>>>>,
    staged_count: AtomicUsize,
    #[cfg(any(feature = "fuse", test))]
    open_handles: Mutex<OpenHandleTable>,
    #[cfg(any(feature = "fuse", test))]
    next_fh: AtomicU64,
    publisher: Option<Arc<dyn RootPublisher>>,
    refresh_unlinks: Mutex<HashSet<Vec<String>>>,
    modify_lock: Mutex<()>,
    #[cfg(feature = "fuse")]
    pub(crate) uid: u32,
    #[cfg(feature = "fuse")]
    pub(crate) gid: u32,
    #[cfg(feature = "fuse")]
    notifier: Mutex<Option<fuser::Notifier>>,
}

pub struct HashtreeFuse<S: Store> {
    inner: Arc<HashtreeFuseInner<S>>,
}

impl<S: Store> Clone for HashtreeFuse<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<S: Store> std::ops::Deref for HashtreeFuse<S> {
    type Target = HashtreeFuseInner<S>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<S: Store> HashtreeFuse<S> {
    pub fn new(store: Arc<S>, root: Cid) -> Result<Self, FsError> {
        Self::new_with_publisher(store, root, None)
    }

    pub fn new_with_publisher(
        store: Arc<S>,
        root: Cid,
        publisher: Option<Arc<dyn RootPublisher>>,
    ) -> Result<Self, FsError> {
        let mut config = HashTreeConfig::new(store);
        if root.key.is_none() {
            config = config.public();
        }
        let tree = HashTree::new(config);

        let is_dir = block_on(tree.get_directory_node(&root))?.is_some();
        if !is_dir {
            return Err(FsError::InvalidRoot);
        }

        let initial_version = 1;
        let inodes = InodeTable::new(root.clone(), initial_version);

        #[cfg(feature = "fuse")]
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };

        Ok(Self {
            inner: Arc::new(HashtreeFuseInner {
                tree,
                root: RwLock::new(RootState {
                    cid: root,
                    version: initial_version,
                }),
                inodes: RwLock::new(inodes),
                caches: CacheStore::new(),
                empty_blob_cid: Mutex::new(None),
                dirty_files: RwLock::new(HashMap::new()),
                staged_count: AtomicUsize::new(0),
                #[cfg(any(feature = "fuse", test))]
                open_handles: Mutex::new(OpenHandleTable::default()),
                #[cfg(any(feature = "fuse", test))]
                next_fh: AtomicU64::new(1),
                publisher,
                refresh_unlinks: Mutex::new(HashSet::new()),
                modify_lock: Mutex::new(()),
                #[cfg(feature = "fuse")]
                uid,
                #[cfg(feature = "fuse")]
                gid,
                #[cfg(feature = "fuse")]
                notifier: Mutex::new(None),
            }),
        })
    }

    pub fn current_root(&self) -> Cid {
        self.root.read().unwrap().cid.clone()
    }

    fn root_state(&self) -> RootState {
        self.root.read().unwrap().clone()
    }

    pub fn replace_root(&self, root: Cid) -> Result<(), FsError> {
        #[cfg(feature = "fuse")]
        let invalidations = {
            let _guard = self.modify_lock.lock().unwrap();
            self.replace_root_locked(root)?
        };
        #[cfg(not(feature = "fuse"))]
        {
            let _guard = self.modify_lock.lock().unwrap();
            self.replace_root_locked(root)?;
        }

        #[cfg(feature = "fuse")]
        self.notify_entries_invalidated(&invalidations);
        Ok(())
    }

    pub fn replace_root_if_current(
        &self,
        expected_current: &Cid,
        root: Cid,
    ) -> Result<bool, FsError> {
        #[cfg(feature = "fuse")]
        let invalidations = {
            let _guard = self.modify_lock.lock().unwrap();
            if self.current_root() != *expected_current || self.has_dirty_writes() {
                return Ok(false);
            }
            self.replace_root_locked(root)?
        };
        #[cfg(not(feature = "fuse"))]
        {
            let _guard = self.modify_lock.lock().unwrap();
            if self.current_root() != *expected_current || self.has_dirty_writes() {
                return Ok(false);
            }
            self.replace_root_locked(root)?;
        }

        #[cfg(feature = "fuse")]
        self.notify_entries_invalidated(&invalidations);
        Ok(true)
    }

    #[cfg(feature = "fuse")]
    fn replace_root_locked(&self, root: Cid) -> Result<Vec<FuseInvalidation>, FsError> {
        let is_dir = block_on(self.tree.get_directory_node(&root))?.is_some();
        if !is_dir {
            return Err(FsError::InvalidRoot);
        }

        let old_state = self.root_state();
        if old_state.cid == root {
            return Ok(Vec::new());
        }

        let plan = self.plan_root_diff(&old_state.cid, &root);
        let new_version = old_state.version + 1;
        {
            let mut root_guard = self.root.write().unwrap();
            root_guard.cid = root.clone();
            root_guard.version = new_version;
        }

        let dropped = self.apply_root_diff_to_inodes(&root, new_version, plan.inodes_to_drop);
        self.discard_staged_inodes(&dropped);
        Ok(plan.invalidations)
    }

    #[cfg(not(feature = "fuse"))]
    fn replace_root_locked(&self, root: Cid) -> Result<(), FsError> {
        let is_dir = block_on(self.tree.get_directory_node(&root))?.is_some();
        if !is_dir {
            return Err(FsError::InvalidRoot);
        }

        let old_state = self.root_state();
        if old_state.cid == root {
            return Ok(());
        }

        let plan = self.plan_root_diff(&old_state.cid, &root);
        let new_version = old_state.version + 1;
        {
            let mut root_guard = self.root.write().unwrap();
            root_guard.cid = root.clone();
            root_guard.version = new_version;
        }

        let dropped = self.apply_root_diff_to_inodes(&root, new_version, plan.inodes_to_drop);
        self.discard_staged_inodes(&dropped);
        Ok(())
    }

    #[cfg(feature = "fuse")]
    pub fn removed_known_entry_paths_for_root(&self, root: &Cid) -> Vec<Vec<String>> {
        self.changed_known_entries_for_root(root)
            .into_iter()
            .filter_map(|invalidation| match invalidation {
                FuseInvalidation::Delete { parent, name, .. } => {
                    let mut path = self.path_for_inode(parent).ok()?;
                    path.push(name);
                    Some(path)
                }
                _ => None,
            })
            .collect()
    }

    #[cfg(not(feature = "fuse"))]
    pub fn removed_known_entry_paths_for_root(&self, _root: &Cid) -> Vec<Vec<String>> {
        Vec::new()
    }

    pub fn begin_refresh_unlinks(&self, paths: impl IntoIterator<Item = Vec<String>>) {
        self.refresh_unlinks.lock().unwrap().extend(paths);
    }

    pub fn clear_refresh_unlinks(&self) {
        self.refresh_unlinks.lock().unwrap().clear();
    }

    #[cfg(feature = "fuse")]
    pub(crate) fn set_notifier(&self, notifier: fuser::Notifier) {
        *self.notifier.lock().unwrap() = Some(notifier);
    }

    #[cfg(feature = "fuse")]
    pub(crate) fn clear_notifier(&self) {
        *self.notifier.lock().unwrap() = None;
    }

    #[cfg(feature = "fuse")]
    fn notify_entries_invalidated(&self, invalidations: &[FuseInvalidation]) {
        if invalidations.is_empty() {
            return;
        }
        let guard = self.notifier.lock().unwrap();
        let Some(notifier) = guard.as_ref() else {
            return;
        };
        for invalidation in invalidations {
            match invalidation {
                FuseInvalidation::Entry { parent, name } => {
                    let _ = notifier.inval_entry(*parent, std::ffi::OsStr::new(name));
                }
                FuseInvalidation::Delete {
                    parent,
                    child,
                    name,
                } => {
                    let _ = notifier.delete(*parent, *child, std::ffi::OsStr::new(name));
                }
            }
        }
    }

    pub fn lookup_child(&self, parent: u64, name: &str) -> Result<EntryAttr, FsError> {
        if name.is_empty() {
            return Err(FsError::NotFound);
        }
        if name == "." {
            return self.get_attr(parent);
        }
        if name == ".." {
            let parent_inode = self.parent_inode(parent);
            return self.get_attr(parent_inode);
        }
        if Self::is_directory_refresh_sentinel(name) {
            let state = self.root_state();
            let _ = self.resolve_dir_cid_for_inode(parent, &state)?;
            let inode = self
                .inodes
                .write()
                .unwrap()
                .get_or_create_child(parent, name, None)?;
            return Ok(Self::directory_refresh_sentinel_attr(inode));
        }

        let state = self.root_state();
        let parent_dir_cid = self.resolve_dir_cid_for_inode(parent, &state)?;
        let dir = self.get_cached_dir(&parent_dir_cid)?;

        let entry = dir.get(name).ok_or(FsError::NotFound)?.clone();

        let child_inode = self.inodes.write().unwrap().get_or_create_child(
            parent,
            name,
            Some(CachedResolution {
                root_version: state.version,
                entry: entry.clone(),
            }),
        )?;

        if let Some(staged_size) = self.staged_file_size(child_inode) {
            return Ok(EntryAttr {
                inode: child_inode,
                size: staged_size,
                kind: EntryKind::File,
            });
        }

        self.entry_attr_from_summary(
            child_inode,
            &EntrySummary {
                cid: entry.cid,
                link_type: entry.link_type,
                size: entry.size,
            },
        )
    }

    pub fn get_attr(&self, inode: u64) -> Result<EntryAttr, FsError> {
        if inode == ROOT_INODE {
            return Ok(EntryAttr {
                inode,
                size: 0,
                kind: EntryKind::Directory,
            });
        }

        if let Some(staged_size) = self.staged_file_size(inode) {
            return Ok(EntryAttr {
                inode,
                size: staged_size,
                kind: EntryKind::File,
            });
        }

        let state = self.root_state();
        {
            let table = self.inodes.read().unwrap();
            if table.is_sentinel(inode)? {
                let parent = table.parent_inode(inode);
                drop(table);
                self.resolve_dir_cid_for_inode(parent, &state)?;
                return Ok(Self::directory_refresh_sentinel_attr(inode));
            }
            if let Some(summary) = table.cached_summary(inode, state.version)? {
                drop(table);
                return self.entry_attr_from_summary(inode, &summary);
            }
        }

        let entry = self.resolve_inode_entry(inode, &state)?;
        self.entry_attr_from_summary(
            inode,
            &EntrySummary {
                cid: entry.cid,
                link_type: entry.link_type,
                size: entry.size,
            },
        )
    }

    pub fn read_file(&self, inode: u64, offset: u64, size: u32) -> Result<Vec<u8>, FsError> {
        if let Some(buf_arc) = self.get_staged_buffer(inode) {
            let buf = buf_arc.lock().unwrap();
            return buf.read_at(offset, size as usize, |link| self.read_link_cached(link));
        }

        let state = self.root_state();
        let summary = {
            let table = self.inodes.read().unwrap();
            if table.is_sentinel(inode)? {
                return Ok(Vec::new());
            }
            table.cached_summary(inode, state.version)?
        };

        let summary = match summary {
            Some(summary) => summary,
            None => {
                let entry = self.resolve_inode_entry(inode, &state)?;
                EntrySummary {
                    cid: entry.cid,
                    link_type: entry.link_type,
                    size: entry.size,
                }
            }
        };

        if summary.link_type.is_directory_like() {
            return Err(FsError::IsDir);
        }

        let file_size = self.summary_size(&summary)?;
        if offset >= file_size {
            return Ok(Vec::new());
        }
        let read_len = (size as u64).min(file_size - offset);
        if read_len == 0 {
            return Ok(Vec::new());
        }

        self.read_file_range_cached(&summary.cid, offset, read_len)
    }

    pub fn read_dir(&self, inode: u64) -> Result<Vec<DirEntry>, FsError> {
        let state = self.root_state();
        let dir_cid = self.resolve_dir_cid_for_inode(inode, &state)?;
        let dir = self.get_cached_dir(&dir_cid)?;

        let mut table = self.inodes.write().unwrap();
        let mut out = Vec::with_capacity(dir.entries.len());

        for item in &dir.entries {
            if Self::is_directory_refresh_sentinel(&item.name)
                || self.ensure_valid_name(&item.name).is_err()
            {
                continue;
            }
            let child_inode = table.get_or_create_child(
                inode,
                &item.name,
                Some(CachedResolution {
                    root_version: state.version,
                    entry: item.entry.clone(),
                }),
            )?;
            out.push(DirEntry {
                inode: child_inode,
                name: item.name.clone(),
                kind: Self::kind_from_link(item.entry.link_type),
            });
        }

        Ok(out)
    }

    pub fn create_file(&self, parent: u64, name: &str) -> Result<EntryAttr, FsError> {
        self.ensure_valid_name(name)?;
        let _guard = self.modify_lock.lock().unwrap();

        let state = self.root_state();
        let parent_dir_cid = self.resolve_dir_cid_for_inode(parent, &state)?;
        let parent_dir = self.get_cached_dir(&parent_dir_cid)?;
        if parent_dir.get(name).is_some() {
            return Err(FsError::AlreadyExists);
        }

        let empty_cid = self.get_or_put_empty_blob()?;
        let entry = ResolvedEntry {
            cid: empty_cid,
            link_type: LinkType::Blob,
            size: 0,
            meta: Some(Self::file_entry_meta_from_hex(EMPTY_SHA256_HEX.to_string())),
        };

        let new_version = self.mutate_directory_and_commit(
            parent,
            DirMutation::Set {
                name: name.to_string(),
                entry: entry.clone(),
            },
            Vec::new(),
        )?;

        let inode = self.inodes.write().unwrap().get_or_create_child(
            parent,
            name,
            Some(CachedResolution {
                root_version: new_version,
                entry,
            }),
        )?;

        Ok(EntryAttr {
            inode,
            size: 0,
            kind: EntryKind::File,
        })
    }

    pub fn mkdir(&self, parent: u64, name: &str) -> Result<EntryAttr, FsError> {
        self.ensure_valid_name(name)?;
        let _guard = self.modify_lock.lock().unwrap();

        let state = self.root_state();
        let parent_dir_cid = self.resolve_dir_cid_for_inode(parent, &state)?;
        let parent_dir = self.get_cached_dir(&parent_dir_cid)?;
        if parent_dir.get(name).is_some() {
            return Err(FsError::AlreadyExists);
        }

        let dir_cid = block_on(self.tree.put_directory(Vec::new()))?;
        self.caches.put_dir(
            dir_cid.clone(),
            Arc::new(CachedDir::from_resolved(Vec::new())),
        );

        let entry = ResolvedEntry {
            cid: dir_cid,
            link_type: LinkType::Dir,
            size: 0,
            meta: None,
        };

        let new_version = self.mutate_directory_and_commit(
            parent,
            DirMutation::Set {
                name: name.to_string(),
                entry: entry.clone(),
            },
            Vec::new(),
        )?;

        let inode = self.inodes.write().unwrap().get_or_create_child(
            parent,
            name,
            Some(CachedResolution {
                root_version: new_version,
                entry,
            }),
        )?;

        Ok(EntryAttr {
            inode,
            size: 0,
            kind: EntryKind::Directory,
        })
    }

    pub fn write_file(&self, inode: u64, offset: u64, data: &[u8]) -> Result<u32, FsError> {
        let _guard = self.modify_lock.lock().unwrap();
        let state = self.root_state();
        let entry = self.resolve_inode_entry(inode, &state)?;
        if entry.link_type.is_directory_like() {
            return Err(FsError::IsDir);
        }

        if let Some(existing_staged) = self.get_staged_buffer(inode) {
            let mut staged = existing_staged.lock().unwrap();
            staged.write_at(offset, data, &self.tree, &self.caches, |link| {
                self.read_link_cached(link)
            })?;
            self.commit_buffer_locked(inode, &mut staged)?;
            return Ok(data.len() as u32);
        }

        let mut buffer = self.load_buffer_for_entry(&entry)?;
        buffer.write_at(offset, data, &self.tree, &self.caches, |link| {
            self.read_link_cached(link)
        })?;
        self.commit_buffer_locked(inode, &mut buffer)?;
        Ok(data.len() as u32)
    }

    pub fn truncate_file(&self, inode: u64, size: u64) -> Result<(), FsError> {
        let _guard = self.modify_lock.lock().unwrap();
        if let Some(existing_staged) = self.get_staged_buffer(inode) {
            let mut staged = existing_staged.lock().unwrap();
            staged.truncate(size, |link| self.read_link_cached(link))?;
            self.commit_buffer_locked(inode, &mut staged)?;
            return Ok(());
        }

        let state = self.root_state();
        let entry = self.resolve_inode_entry(inode, &state)?;
        if entry.link_type.is_directory_like() {
            return Err(FsError::IsDir);
        }

        let mut buffer = if size == 0 {
            ChunkedFileBuffer::empty(self.tree.chunk_size(), true)
        } else {
            let mut buf = self.load_buffer_for_entry(&entry)?;
            buf.truncate(size, |link| self.read_link_cached(link))?;
            buf
        };

        self.commit_buffer_locked(inode, &mut buffer)?;
        Ok(())
    }

    pub fn unlink(&self, parent: u64, name: &str) -> Result<(), FsError> {
        if Self::is_directory_refresh_sentinel(name) {
            return Ok(());
        }
        if self.take_refresh_unlink(parent, name)? {
            return Ok(());
        }
        self.ensure_valid_name(name)?;
        let _guard = self.modify_lock.lock().unwrap();

        let state = self.root_state();
        let parent_dir_cid = self.resolve_dir_cid_for_inode(parent, &state)?;
        let parent_dir = self.get_cached_dir(&parent_dir_cid)?;
        let entry = parent_dir.get(name).ok_or(FsError::NotFound)?;
        if entry.link_type.is_directory_like() {
            return Err(FsError::IsDir);
        }

        self.mutate_directory_and_commit(
            parent,
            DirMutation::Remove {
                name: name.to_string(),
            },
            Vec::new(),
        )?;

        let removed = self
            .inodes
            .write()
            .unwrap()
            .remove_child_by_name(parent, name);
        self.discard_staged_inodes(&removed);
        Ok(())
    }

    pub fn rmdir(&self, parent: u64, name: &str) -> Result<(), FsError> {
        if self.take_refresh_unlink(parent, name)? {
            return Ok(());
        }
        self.ensure_valid_name(name)?;
        let _guard = self.modify_lock.lock().unwrap();

        let state = self.root_state();
        let parent_dir_cid = self.resolve_dir_cid_for_inode(parent, &state)?;
        let parent_dir = self.get_cached_dir(&parent_dir_cid)?;
        let entry = parent_dir.get(name).ok_or(FsError::NotFound)?;
        if !entry.link_type.is_directory_like() {
            return Err(FsError::NotDir);
        }

        let target_dir = self.get_cached_dir(&entry.cid)?;
        if !target_dir.entries.is_empty() {
            return Err(FsError::NotEmpty);
        }

        self.mutate_directory_and_commit(
            parent,
            DirMutation::Remove {
                name: name.to_string(),
            },
            Vec::new(),
        )?;

        let removed = self
            .inodes
            .write()
            .unwrap()
            .remove_child_by_name(parent, name);
        self.discard_staged_inodes(&removed);
        Ok(())
    }

    pub fn rename(
        &self,
        parent: u64,
        name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> Result<(), FsError> {
        self.ensure_valid_name(name)?;
        self.ensure_valid_name(new_name)?;
        let _guard = self.modify_lock.lock().unwrap();

        if parent == new_parent && name == new_name {
            return Ok(());
        }

        let src_inode = {
            let table = self.inodes.read().unwrap();
            let src = table.lookup_child_inode(parent, name);
            if let Some(src_inode) = src {
                if table.is_descendant_or_self(new_parent, src_inode) {
                    return Err(FsError::InvalidName);
                }
            }
            src
        };
        if let Some(src_inode) = src_inode {
            self.flush_dirty_inode_locked(src_inode)?;
        }

        let state = self.root_state();
        let parent_dir_cid = self.resolve_dir_cid_for_inode(parent, &state)?;
        let parent_dir = self.get_cached_dir(&parent_dir_cid)?;
        let entry = parent_dir.get(name).ok_or(FsError::NotFound)?.clone();

        let new_version = if parent == new_parent {
            self.mutate_directory_and_commit(
                parent,
                DirMutation::SameDirRename {
                    old_name: name.to_string(),
                    new_name: new_name.to_string(),
                    entry: entry.clone(),
                },
                Vec::new(),
            )?
        } else {
            let _ = self.resolve_dir_cid_for_inode(new_parent, &state)?;
            let intermediate = self.build_mutated_root(
                &state.cid,
                new_parent,
                DirMutation::Set {
                    name: new_name.to_string(),
                    entry: entry.clone(),
                },
                &state,
                true,
            )?;
            // Flush intermediate directories so second step can resolve them from cache/store.
            self.flush_pending_puts_and_dirs(intermediate.pending_puts, intermediate.pending_dirs)?;

            let final_build = self.build_mutated_root(
                &intermediate.new_root,
                parent,
                DirMutation::Remove {
                    name: name.to_string(),
                },
                &state,
                false,
            )?;
            self.flush_pending_puts_and_dirs(final_build.pending_puts, final_build.pending_dirs)?;
            self.commit_new_root(final_build.new_root, final_build.updated_chain)?
        };

        let (_moved, dropped) = self.inodes.write().unwrap().rename_child(
            parent,
            name,
            new_parent,
            new_name,
            CachedResolution {
                root_version: new_version,
                entry,
            },
        )?;
        self.discard_staged_inodes(&dropped);

        Ok(())
    }

    // ============ OPEN HANDLE / BUFFERED WRITE LIFECYCLE ============

    #[cfg(feature = "fuse")]
    pub(crate) fn is_sentinel_inode(&self, inode: u64) -> bool {
        self.inodes
            .read()
            .unwrap()
            .is_sentinel(inode)
            .unwrap_or(false)
    }

    #[cfg(any(feature = "fuse", test))]
    pub(crate) fn open_write_handle(
        &self,
        inode: u64,
        sync: bool,
        just_created_empty: bool,
    ) -> Result<u64, FsError> {
        let _guard = self.modify_lock.lock().unwrap();
        if !self.inodes.read().unwrap().exists(inode) {
            return Err(FsError::NotFound);
        }

        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        {
            let mut handles = self.open_handles.lock().unwrap();
            handles.write_handles.insert(fh, OpenWriteHandle { sync });
            *handles.writers_per_inode.entry(inode).or_insert(0) += 1;
        }

        if just_created_empty {
            let mut dirty = self.dirty_files.write().unwrap();
            dirty.entry(inode).or_insert_with(|| {
                Arc::new(Mutex::new(ChunkedFileBuffer::empty(
                    self.tree.chunk_size(),
                    false,
                )))
            });
            self.staged_count.store(dirty.len(), Ordering::Release);
        }

        Ok(fh)
    }

    #[cfg(any(feature = "fuse", test))]
    pub(crate) fn write_open_handle(
        &self,
        inode: u64,
        fh: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<u32, FsError> {
        let _guard = self.modify_lock.lock().unwrap();
        let handle = self
            .open_handles
            .lock()
            .unwrap()
            .write_handles
            .get(&fh)
            .copied();

        let Some(handle) = handle else {
            drop(_guard);
            return self.write_file(inode, offset, data);
        };

        let buf_arc = self.get_or_init_staged_buffer_locked(inode, false)?;
        let mut buf = buf_arc.lock().unwrap();
        buf.write_at(offset, data, &self.tree, &self.caches, |link| {
            self.read_link_cached(link)
        })?;
        if handle.sync {
            self.commit_buffer_locked(inode, &mut buf)?;
        }
        Ok(data.len() as u32)
    }

    #[cfg(feature = "fuse")]
    pub(crate) fn truncate_for_fuse(
        &self,
        inode: u64,
        fh: Option<u64>,
        size: u64,
    ) -> Result<EntryAttr, FsError> {
        let _guard = self.modify_lock.lock().unwrap();
        let has_writer = {
            let handles = self.open_handles.lock().unwrap();
            let fh_is_writer = fh.is_some_and(|id| handles.write_handles.contains_key(&id));
            fh_is_writer || handles.writers_per_inode.get(&inode).copied().unwrap_or(0) > 0
        };

        if has_writer {
            if size == 0 {
                let buf_arc = self.get_or_init_staged_buffer_locked(inode, true)?;
                let mut buf = buf_arc.lock().unwrap();
                buf.truncate(0, |link| self.read_link_cached(link))?;
            } else {
                let buf_arc = self.get_or_init_staged_buffer_locked(inode, false)?;
                let mut buf = buf_arc.lock().unwrap();
                buf.truncate(size, |link| self.read_link_cached(link))?;
            }
            return Ok(EntryAttr {
                inode,
                size,
                kind: EntryKind::File,
            });
        }

        drop(_guard);
        self.truncate_file(inode, size)?;
        Ok(EntryAttr {
            inode,
            size,
            kind: EntryKind::File,
        })
    }

    #[cfg(any(feature = "fuse", test))]
    pub(crate) fn flush_dirty_inode(&self, inode: u64) -> Result<(), FsError> {
        if self.staged_count.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let _guard = self.modify_lock.lock().unwrap();
        self.flush_dirty_inode_locked(inode)
    }

    #[cfg(any(feature = "fuse", test))]
    pub(crate) fn release_open_handle(&self, inode: u64, fh: u64) -> Result<(), FsError> {
        let _guard = self.modify_lock.lock().unwrap();
        let last_writer = {
            let mut handles = self.open_handles.lock().unwrap();
            if handles.write_handles.remove(&fh).is_none() {
                return Ok(());
            }
            let remaining = handles
                .writers_per_inode
                .get_mut(&inode)
                .map(|count| {
                    *count = count.saturating_sub(1);
                    *count
                })
                .unwrap_or(0);
            if remaining == 0 {
                handles.writers_per_inode.remove(&inode);
                true
            } else {
                false
            }
        };

        let flush_res = self.flush_dirty_inode_locked(inode);
        if last_writer {
            let mut dirty = self.dirty_files.write().unwrap();
            dirty.remove(&inode);
            self.staged_count.store(dirty.len(), Ordering::Release);
        }
        flush_res
    }

    #[cfg(feature = "fuse")]
    pub(crate) fn flush_all_dirty(&self) -> Result<(), FsError> {
        if self.staged_count.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let _guard = self.modify_lock.lock().unwrap();
        let inodes: Vec<u64> = self.dirty_files.read().unwrap().keys().copied().collect();
        for inode in inodes {
            self.flush_dirty_inode_locked(inode)?;
        }
        Ok(())
    }

    #[cfg(any(feature = "fuse", test))]
    pub(crate) fn open_dir_handle(&self, inode: u64) -> Result<u64, FsError> {
        let snapshot = Arc::new(self.build_dir_snapshot(inode)?);
        let dh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.open_handles
            .lock()
            .unwrap()
            .dir_handles
            .insert(dh, snapshot);
        Ok(dh)
    }

    #[cfg(any(feature = "fuse", test))]
    pub(crate) fn read_dir_handle_snapshot(
        &self,
        inode: u64,
        fh: u64,
        refresh_if_stale: bool,
    ) -> Result<Arc<DirSnapshot>, FsError> {
        if fh != 0 {
            let current_version = self.root.read().unwrap().version;
            let existing = self
                .open_handles
                .lock()
                .unwrap()
                .dir_handles
                .get(&fh)
                .cloned();
            if let Some(existing) = existing {
                if !refresh_if_stale || existing.root_version == current_version {
                    return Ok(existing);
                }
            }
            let fresh = Arc::new(self.build_dir_snapshot(inode)?);
            self.open_handles
                .lock()
                .unwrap()
                .dir_handles
                .insert(fh, fresh.clone());
            return Ok(fresh);
        }

        Ok(Arc::new(self.build_dir_snapshot(inode)?))
    }

    #[cfg(any(feature = "fuse", test))]
    pub(crate) fn release_dir_handle(&self, fh: u64) {
        self.open_handles.lock().unwrap().dir_handles.remove(&fh);
    }

    #[cfg(any(feature = "fuse", test))]
    fn build_dir_snapshot(&self, inode: u64) -> Result<DirSnapshot, FsError> {
        let state = self.root_state();
        let dir_cid = self.resolve_dir_cid_for_inode(inode, &state)?;
        let dir = self.get_cached_dir(&dir_cid)?;

        let mut table = self.inodes.write().unwrap();
        let parent = table.parent_inode(inode);
        let mut entries = Vec::with_capacity(dir.entries.len() + 2);
        entries.push((inode, EntryKind::Directory, ".".to_string()));
        entries.push((parent, EntryKind::Directory, "..".to_string()));

        for item in &dir.entries {
            if Self::is_directory_refresh_sentinel(&item.name)
                || self.ensure_valid_name(&item.name).is_err()
            {
                continue;
            }
            let child_inode = table.get_or_create_child(
                inode,
                &item.name,
                Some(CachedResolution {
                    root_version: state.version,
                    entry: item.entry.clone(),
                }),
            )?;
            entries.push((
                child_inode,
                Self::kind_from_link(item.entry.link_type),
                item.name.clone(),
            ));
        }

        Ok(DirSnapshot {
            root_version: state.version,
            entries,
        })
    }

    // ============ INTERNAL STAGING & COMMIT HELPERS ============

    fn has_dirty_writes(&self) -> bool {
        if self.staged_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        let dirty = self.dirty_files.read().unwrap();
        dirty.values().any(|buf| buf.lock().unwrap().is_dirty())
    }

    fn get_staged_buffer(&self, inode: u64) -> Option<Arc<Mutex<ChunkedFileBuffer>>> {
        if self.staged_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        self.dirty_files.read().unwrap().get(&inode).cloned()
    }

    fn staged_file_size(&self, inode: u64) -> Option<u64> {
        let buf = self.get_staged_buffer(inode)?;
        let size = buf.lock().unwrap().size();
        Some(size)
    }

    fn discard_staged_inodes(&self, inodes: &[u64]) {
        if inodes.is_empty() || self.staged_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut dirty = self.dirty_files.write().unwrap();
        for inode in inodes {
            dirty.remove(inode);
        }
        self.staged_count.store(dirty.len(), Ordering::Release);
    }

    #[cfg(any(feature = "fuse", test))]
    fn get_or_init_staged_buffer_locked(
        &self,
        inode: u64,
        start_empty: bool,
    ) -> Result<Arc<Mutex<ChunkedFileBuffer>>, FsError> {
        let existing = self.dirty_files.read().unwrap().get(&inode).cloned();
        if let Some(existing) = existing {
            return Ok(existing);
        }

        let state = self.root_state();
        let entry = self.resolve_inode_entry(inode, &state)?;
        if entry.link_type.is_directory_like() {
            return Err(FsError::IsDir);
        }

        let buf = if start_empty {
            ChunkedFileBuffer::empty(self.tree.chunk_size(), true)
        } else {
            self.load_buffer_for_entry(&entry)?
        };

        let arc = Arc::new(Mutex::new(buf));
        let mut dirty = self.dirty_files.write().unwrap();
        dirty.insert(inode, arc.clone());
        self.staged_count.store(dirty.len(), Ordering::Release);
        Ok(arc)
    }

    fn flush_dirty_inode_locked(&self, inode: u64) -> Result<(), FsError> {
        let buf_arc = self.dirty_files.read().unwrap().get(&inode).cloned();
        let Some(buf_arc) = buf_arc else {
            return Ok(());
        };
        let mut buf = buf_arc.lock().unwrap();
        if !buf.is_dirty() {
            return Ok(());
        }
        if !self.inodes.read().unwrap().exists(inode) {
            return Ok(());
        }
        self.commit_buffer_locked(inode, &mut buf)
    }

    fn commit_buffer_locked(&self, inode: u64, buf: &mut ChunkedFileBuffer) -> Result<(), FsError> {
        let (parent_inode, name) = {
            let table = self.inodes.read().unwrap();
            let chain = table.ancestor_chain(inode)?;
            if chain.len() < 2 {
                return Err(FsError::IsDir);
            }
            let parent = chain[chain.len() - 2].0;
            let file_name = chain[chain.len() - 1].1.clone();
            (parent, file_name)
        };

        let empty_cid = if buf.size() == 0 {
            Some(self.get_or_put_empty_blob()?)
        } else {
            None
        };

        let prepared = buf.prepare_commit(&self.tree, empty_cid.as_ref(), |link| {
            self.read_link_cached(link)
        })?;

        let entry = ResolvedEntry {
            cid: prepared.cid.clone(),
            link_type: prepared.link_type,
            size: prepared.size,
            meta: Some(Self::file_entry_meta_from_hex(prepared.whole_file_hash)),
        };

        let new_version = self.mutate_directory_and_commit(
            parent_inode,
            DirMutation::Set {
                name,
                entry: entry.clone(),
            },
            prepared.deferred_puts,
        )?;

        buf.finish_commit(
            &self.caches,
            &prepared.cid,
            prepared.size,
            prepared.pending_chunks,
            prepared.pending_file_nodes,
        );

        self.inodes
            .write()
            .unwrap()
            .set_cached(inode, new_version, entry);
        Ok(())
    }

    fn load_buffer_for_entry(&self, entry: &ResolvedEntry) -> Result<ChunkedFileBuffer, FsError> {
        let chunk_size = self.tree.chunk_size();
        let file_size = self.entry_size(entry)?;
        if file_size == 0 {
            return Ok(ChunkedFileBuffer::empty(chunk_size, false));
        }

        if let Some(leaf_links) = self.collect_uniform_leaf_links(&entry.cid, file_size)? {
            return Ok(ChunkedFileBuffer::from_stored_links(
                chunk_size, file_size, leaf_links,
            ));
        }

        let bytes = self.read_file_range_cached(&entry.cid, 0, file_size)?;
        Ok(ChunkedFileBuffer::from_bytes(chunk_size, bytes))
    }

    fn collect_uniform_leaf_links(
        &self,
        cid: &Cid,
        expected_size: u64,
    ) -> Result<Option<Vec<Link>>, FsError> {
        let chunk_size = self.tree.chunk_size() as u64;
        let node = self.load_file_node(cid)?;
        match node.as_ref() {
            CachedFileNode::SingleBlob { size } => {
                if *size != expected_size || *size > chunk_size {
                    return Ok(None);
                }
                Ok(Some(vec![Link {
                    hash: cid.hash,
                    name: None,
                    size: *size,
                    key: cid.key,
                    link_type: LinkType::Blob,
                    meta: None,
                }]))
            }
            CachedFileNode::Tree {
                links, total_size, ..
            } => {
                if *total_size != expected_size {
                    return Ok(None);
                }
                let mut leaves = Vec::with_capacity(links.len());
                if !self.flatten_leaf_links(links, &mut leaves)? {
                    return Ok(None);
                }
                if leaves.is_empty() {
                    return Ok(None);
                }
                for (i, link) in leaves.iter().enumerate() {
                    let is_last = i + 1 == leaves.len();
                    if is_last {
                        if link.size == 0 || link.size > chunk_size {
                            return Ok(None);
                        }
                    } else if link.size != chunk_size {
                        return Ok(None);
                    }
                }
                Ok(Some(leaves))
            }
        }
    }

    fn flatten_leaf_links(&self, links: &[Link], out: &mut Vec<Link>) -> Result<bool, FsError> {
        for link in links {
            match link.link_type {
                LinkType::Blob => out.push(link.clone()),
                LinkType::File => {
                    let sub = self.load_file_node(&link.to_cid())?;
                    match sub.as_ref() {
                        CachedFileNode::Tree {
                            links: sub_links, ..
                        } => {
                            if !self.flatten_leaf_links(sub_links, out)? {
                                return Ok(false);
                            }
                        }
                        CachedFileNode::SingleBlob { .. } => return Ok(false),
                    }
                }
                LinkType::Dir | LinkType::Fanout => return Ok(false),
            }
        }
        Ok(true)
    }

    pub(crate) fn commit_new_root(
        &self,
        new_root: Cid,
        updated_chain: Vec<(u64, ResolvedEntry)>,
    ) -> Result<u64, FsError> {
        if let Some(publisher) = &self.publisher {
            publisher.publish(&new_root)?;
        }

        let new_version = {
            let mut root_guard = self.root.write().unwrap();
            root_guard.cid = new_root.clone();
            root_guard.version += 1;
            root_guard.version
        };

        let mut table = self.inodes.write().unwrap();
        table.set_root_cached(new_root, new_version);
        for (inode, entry) in updated_chain {
            table.set_cached(inode, new_version, entry);
        }
        Ok(new_version)
    }

    fn get_or_put_empty_blob(&self) -> Result<Cid, FsError> {
        let cached = self.empty_blob_cid.lock().unwrap().clone();
        if let Some(cid) = cached {
            return Ok(cid);
        }
        let (cid, _) = block_on(self.tree.put(&[]))?;
        self.caches.put_chunk(cid.clone(), Arc::new(Vec::new()));
        self.caches.put_file_node(
            cid.clone(),
            Arc::new(CachedFileNode::SingleBlob { size: 0 }),
        );
        self.caches.put_file_size(cid.clone(), 0);
        *self.empty_blob_cid.lock().unwrap() = Some(cid.clone());
        Ok(cid)
    }

    fn entry_attr_from_summary(
        &self,
        inode: u64,
        summary: &EntrySummary,
    ) -> Result<EntryAttr, FsError> {
        let kind = Self::kind_from_link(summary.link_type);
        let size = if kind == EntryKind::Directory {
            0
        } else {
            self.summary_size(summary)?
        };
        Ok(EntryAttr { inode, size, kind })
    }

    fn entry_size(&self, entry: &ResolvedEntry) -> Result<u64, FsError> {
        self.summary_size(&EntrySummary {
            cid: entry.cid.clone(),
            link_type: entry.link_type,
            size: entry.size,
        })
    }

    fn summary_size(&self, summary: &EntrySummary) -> Result<u64, FsError> {
        if summary.link_type.is_directory_like() {
            return Ok(0);
        }
        if summary.size > 0 {
            return Ok(summary.size);
        }
        if let Some(size) = self.caches.get_file_size(&summary.cid) {
            return Ok(size);
        }

        let node = self.load_file_node(&summary.cid)?;
        let size = node.total_size();
        self.caches.put_file_size(summary.cid.clone(), size);
        Ok(size)
    }

    fn ensure_valid_name(&self, name: &str) -> Result<(), FsError> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains(['/', '\0'])
            || Self::is_directory_refresh_sentinel(name)
        {
            return Err(FsError::InvalidName);
        }
        Ok(())
    }

    pub(crate) fn is_directory_refresh_sentinel(name: &str) -> bool {
        name == DIRECTORY_REFRESH_SENTINEL_NAME
    }

    fn directory_refresh_sentinel_attr(inode: u64) -> EntryAttr {
        EntryAttr {
            inode,
            size: 0,
            kind: EntryKind::File,
        }
    }

    fn path_for_inode(&self, inode: u64) -> Result<Vec<String>, FsError> {
        self.inodes.read().unwrap().path_for_inode(inode)
    }

    fn parent_inode(&self, inode: u64) -> u64 {
        self.inodes.read().unwrap().parent_inode(inode)
    }

    fn take_refresh_unlink(&self, parent: u64, name: &str) -> Result<bool, FsError> {
        let mut child_path = self.path_for_inode(parent)?;
        child_path.push(name.to_string());
        Ok(self.refresh_unlinks.lock().unwrap().remove(&child_path))
    }

    fn file_entry_meta_from_hex(hash_hex: String) -> HashMap<String, serde_json::Value> {
        HashMap::from([(
            WHOLE_FILE_HASH_META_KEY.to_string(),
            serde_json::Value::String(hash_hex),
        )])
    }

    fn kind_from_link(link_type: LinkType) -> EntryKind {
        match link_type {
            LinkType::Dir | LinkType::Fanout => EntryKind::Directory,
            LinkType::Blob | LinkType::File => EntryKind::File,
        }
    }
}
