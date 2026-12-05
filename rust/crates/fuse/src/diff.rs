use hashtree_core::{Cid, Store};

use crate::{HashtreeFuse, DIRECTORY_REFRESH_SENTINEL_NAME, ROOT_INODE};

#[cfg(feature = "fuse")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FuseInvalidation {
    Entry {
        parent: u64,
        name: String,
    },
    Delete {
        parent: u64,
        child: u64,
        name: String,
    },
}

pub(crate) struct RootDiffPlan {
    #[cfg(feature = "fuse")]
    pub(crate) invalidations: Vec<FuseInvalidation>,
    pub(crate) inodes_to_drop: Vec<u64>,
}

impl<S: Store> HashtreeFuse<S> {
    #[cfg(feature = "fuse")]
    pub(crate) fn changed_known_entries_for_root(&self, new_root: &Cid) -> Vec<FuseInvalidation> {
        let old_root = self.current_root();
        self.plan_root_diff(&old_root, new_root).invalidations
    }

    /// Top-down Merkle diff over known inodes. Identical directory CIDs prune entire
    /// subtrees in O(1) without reading directories or visiting children.
    pub(crate) fn plan_root_diff(&self, old_root: &Cid, new_root: &Cid) -> RootDiffPlan {
        let mut plan = RootDiffPlan {
            #[cfg(feature = "fuse")]
            invalidations: Vec::new(),
            inodes_to_drop: Vec::new(),
        };

        if old_root == new_root {
            return plan;
        }

        self.diff_known_dir(ROOT_INODE, Some(old_root), Some(new_root), &mut plan);
        plan
    }

    fn diff_known_dir(
        &self,
        dir_inode: u64,
        old_cid: Option<&Cid>,
        new_cid: Option<&Cid>,
        plan: &mut RootDiffPlan,
    ) {
        if old_cid.is_some() && old_cid == new_cid {
            return;
        }

        let old_dir = old_cid.and_then(|cid| self.get_cached_dir(cid).ok());
        let new_dir = new_cid.and_then(|cid| self.get_cached_dir(cid).ok());
        if old_dir.is_none() && new_dir.is_none() {
            return;
        }

        let known_children = self
            .inodes
            .read()
            .unwrap()
            .children_snapshot(dir_inode)
            .unwrap_or_default();

        if new_dir.is_none() {
            if let Some(&sentinel_inode) = known_children.get(DIRECTORY_REFRESH_SENTINEL_NAME) {
                plan.inodes_to_drop.push(sentinel_inode);
            }
        }

        if let Some(old_dir_ref) = old_dir.as_ref() {
            for old_item in &old_dir_ref.entries {
                if Self::is_directory_refresh_sentinel(&old_item.name) {
                    continue;
                }
                let maybe_new = new_dir.as_ref().and_then(|dir| dir.get(&old_item.name));

                match maybe_new {
                    None => {
                        #[cfg(feature = "fuse")]
                        plan.invalidations.push(FuseInvalidation::Entry {
                            parent: dir_inode,
                            name: old_item.name.clone(),
                        });
                        if let Some(&child_inode) = known_children.get(&old_item.name) {
                            #[cfg(feature = "fuse")]
                            plan.invalidations.push(FuseInvalidation::Delete {
                                parent: dir_inode,
                                child: child_inode,
                                name: old_item.name.clone(),
                            });
                            plan.inodes_to_drop.push(child_inode);
                            if old_item.entry.link_type.is_directory_like() {
                                self.diff_known_dir(
                                    child_inode,
                                    Some(&old_item.entry.cid),
                                    None,
                                    plan,
                                );
                            }
                        }
                    }
                    Some(new_entry) => {
                        if old_item.entry != *new_entry {
                            #[cfg(feature = "fuse")]
                            plan.invalidations.push(FuseInvalidation::Entry {
                                parent: dir_inode,
                                name: old_item.name.clone(),
                            });
                            if let Some(&child_inode) = known_children.get(&old_item.name) {
                                let both_dirs = old_item.entry.link_type.is_directory_like()
                                    && new_entry.link_type.is_directory_like();
                                if both_dirs {
                                    self.diff_known_dir(
                                        child_inode,
                                        Some(&old_item.entry.cid),
                                        Some(&new_entry.cid),
                                        plan,
                                    );
                                } else {
                                    #[cfg(feature = "fuse")]
                                    plan.inodes_to_drop.push(child_inode);
                                    #[cfg(not(feature = "fuse"))]
                                    if old_item.entry.link_type.is_directory_like()
                                        != new_entry.link_type.is_directory_like()
                                    {
                                        plan.inodes_to_drop.push(child_inode);
                                    }
                                    if old_item.entry.link_type.is_directory_like() {
                                        self.diff_known_dir(
                                            child_inode,
                                            Some(&old_item.entry.cid),
                                            None,
                                            plan,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(new_dir_ref) = new_dir.as_ref() {
            for new_item in &new_dir_ref.entries {
                if Self::is_directory_refresh_sentinel(&new_item.name) {
                    continue;
                }
                let existed_before = old_dir
                    .as_ref()
                    .is_some_and(|dir| dir.get(&new_item.name).is_some());
                if !existed_before {
                    #[cfg(feature = "fuse")]
                    plan.invalidations.push(FuseInvalidation::Entry {
                        parent: dir_inode,
                        name: new_item.name.clone(),
                    });
                }
            }
        }
    }

    pub(crate) fn apply_root_diff_to_inodes(
        &self,
        new_root: &Cid,
        new_version: u64,
        inodes_to_drop: Vec<u64>,
    ) -> Vec<u64> {
        let mut table = self.inodes.write().unwrap();
        table.set_root_cached(new_root.clone(), new_version);
        let mut removed = Vec::new();
        for inode in inodes_to_drop {
            removed.extend(table.remove_subtree(inode));
        }
        removed
    }
}
