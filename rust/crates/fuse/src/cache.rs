use std::collections::HashMap;
use std::hash::Hash as StdHash;
use std::sync::{Arc, Mutex};

use hashtree_core::{Cid, Hash, Link, ObjectKey, TreeEntry, TreeNode};

#[derive(Debug, Clone, Copy, PartialEq, Eq, StdHash)]
struct CidKey {
    hash: Hash,
    key: Option<ObjectKey>,
}

impl From<&Cid> for CidKey {
    fn from(cid: &Cid) -> Self {
        Self {
            hash: cid.hash,
            key: cid.key,
        }
    }
}

use crate::inodes::ResolvedEntry;

const MAX_DIR_CACHE_ITEMS: usize = 4_096;
const MAX_DIR_CACHE_BYTES: usize = 16 * 1024 * 1024;

const MAX_FILE_SIZE_CACHE_ITEMS: usize = 16_384;

const MAX_FILE_NODE_CACHE_ITEMS: usize = 4_096;
const MAX_FILE_NODE_CACHE_BYTES: usize = 8 * 1024 * 1024;

const MAX_CHUNK_CACHE_ITEMS: usize = 4_096;
pub(crate) const MAX_CHUNK_CACHE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_CACHEABLE_CHUNK_BYTES: usize = 4 * 1024 * 1024;

struct LruSlot<K, V> {
    key: K,
    value: V,
    weight: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Safe, zero-dependency, O(1) LRU cache bounded by both item count and byte weight.
pub(crate) struct ByteLru<K, V> {
    map: HashMap<K, usize>,
    slots: Vec<Option<LruSlot<K, V>>>,
    free_list: Vec<usize>,
    head: Option<usize>, // most recently used
    tail: Option<usize>, // least recently used
    total_weight: usize,
    max_items: usize,
    max_weight: usize,
}

impl<K: Eq + StdHash + Clone, V> ByteLru<K, V> {
    pub(crate) fn new(max_items: usize, max_weight: usize) -> Self {
        Self {
            map: HashMap::new(),
            slots: Vec::new(),
            free_list: Vec::new(),
            head: None,
            tail: None,
            total_weight: 0,
            max_items: max_items.max(1),
            max_weight: max_weight.max(1),
        }
    }

    pub(crate) fn get(&mut self, key: &K) -> Option<&V> {
        let idx = *self.map.get(key)?;
        self.move_to_front(idx);
        self.slots[idx].as_ref().map(|slot| &slot.value)
    }

    pub(crate) fn insert(&mut self, key: K, value: V, weight: usize) {
        let weight = weight.max(1);
        if weight > self.max_weight {
            return;
        }

        if let Some(&idx) = self.map.get(&key) {
            if let Some(slot) = self.slots[idx].as_mut() {
                self.total_weight = self.total_weight.saturating_sub(slot.weight) + weight;
                slot.value = value;
                slot.weight = weight;
            }
            self.move_to_front(idx);
            self.evict_if_needed();
            return;
        }

        let idx = if let Some(free_idx) = self.free_list.pop() {
            self.slots[free_idx] = Some(LruSlot {
                key: key.clone(),
                value,
                weight,
                prev: None,
                next: self.head,
            });
            free_idx
        } else {
            let idx = self.slots.len();
            self.slots.push(Some(LruSlot {
                key: key.clone(),
                value,
                weight,
                prev: None,
                next: self.head,
            }));
            idx
        };

        if let Some(old_head) = self.head {
            if let Some(head_slot) = self.slots[old_head].as_mut() {
                head_slot.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
        self.map.insert(key, idx);
        self.total_weight += weight;
        self.evict_if_needed();
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        let (prev, next) = match self.slots[idx].as_ref() {
            Some(slot) => (slot.prev, slot.next),
            None => return,
        };

        if let Some(prev_idx) = prev {
            if let Some(prev_slot) = self.slots[prev_idx].as_mut() {
                prev_slot.next = next;
            }
        }
        if let Some(next_idx) = next {
            if let Some(next_slot) = self.slots[next_idx].as_mut() {
                next_slot.prev = prev;
            }
        } else {
            self.tail = prev;
        }

        let old_head = self.head;
        if let Some(slot) = self.slots[idx].as_mut() {
            slot.prev = None;
            slot.next = old_head;
        }
        if let Some(old_head_idx) = old_head {
            if let Some(old_head_slot) = self.slots[old_head_idx].as_mut() {
                old_head_slot.prev = Some(idx);
            }
        }
        self.head = Some(idx);
        if self.tail.is_none() {
            self.tail = Some(idx);
        }
    }

    fn evict_if_needed(&mut self) {
        while self.map.len() > self.max_items || self.total_weight > self.max_weight {
            let Some(tail_idx) = self.tail else {
                break;
            };
            let Some(evicted) = self.slots[tail_idx].take() else {
                break;
            };
            self.map.remove(&evicted.key);
            self.total_weight = self.total_weight.saturating_sub(evicted.weight);
            self.tail = evicted.prev;
            if let Some(new_tail) = evicted.prev {
                if let Some(tail_slot) = self.slots[new_tail].as_mut() {
                    tail_slot.next = None;
                }
            } else {
                self.head = None;
            }
            self.free_list.push(tail_idx);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CachedDirEntry {
    pub(crate) name: String,
    pub(crate) entry: ResolvedEntry,
}

#[derive(Debug)]
pub(crate) struct CachedDir {
    pub(crate) entries: Vec<CachedDirEntry>,
    pub(crate) by_name: HashMap<String, usize>,
}

impl CachedDir {
    pub(crate) fn from_tree_entries(entries: Vec<TreeEntry>) -> Self {
        let mut out = Vec::with_capacity(entries.len());
        let mut by_name = HashMap::with_capacity(entries.len());
        for entry in entries {
            let idx = out.len();
            by_name.insert(entry.name.clone(), idx);
            out.push(CachedDirEntry {
                name: entry.name,
                entry: ResolvedEntry {
                    cid: Cid {
                        hash: entry.hash,
                        key: entry.key,
                    },
                    link_type: entry.link_type,
                    size: entry.size,
                    meta: entry.meta,
                },
            });
        }
        Self {
            entries: out,
            by_name,
        }
    }

    pub(crate) fn from_resolved(mut entries: Vec<CachedDirEntry>) -> Self {
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let mut by_name = HashMap::with_capacity(entries.len());
        for (idx, item) in entries.iter().enumerate() {
            by_name.insert(item.name.clone(), idx);
        }
        Self { entries, by_name }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&ResolvedEntry> {
        self.by_name
            .get(name)
            .and_then(|&idx| self.entries.get(idx))
            .map(|item| &item.entry)
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        256 + self.entries.len() * 192
    }
}

#[derive(Debug)]
pub(crate) enum CachedFileNode {
    SingleBlob {
        size: u64,
    },
    Tree {
        cumulative_ends: Vec<u64>,
        links: Vec<Link>,
        total_size: u64,
    },
}

impl CachedFileNode {
    pub(crate) fn from_tree_node(node: TreeNode) -> Self {
        let mut cumulative_ends = Vec::with_capacity(node.links.len());
        let mut acc = 0u64;
        for link in &node.links {
            acc = acc.saturating_add(link.size);
            cumulative_ends.push(acc);
        }
        Self::Tree {
            cumulative_ends,
            links: node.links,
            total_size: acc,
        }
    }

    pub(crate) fn total_size(&self) -> u64 {
        match self {
            CachedFileNode::SingleBlob { size } => *size,
            CachedFileNode::Tree { total_size, .. } => *total_size,
        }
    }

    /// Binary search for the child link containing `offset`.
    /// Returns `(link_index, link_start_offset)`.
    pub(crate) fn find_offset(&self, offset: u64) -> Option<(usize, u64)> {
        let CachedFileNode::Tree {
            cumulative_ends, ..
        } = self
        else {
            return None;
        };
        let idx = cumulative_ends.partition_point(|&end| end <= offset);
        if idx >= cumulative_ends.len() {
            return None;
        }
        let start = if idx == 0 {
            0
        } else {
            cumulative_ends[idx - 1]
        };
        Some((idx, start))
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        match self {
            CachedFileNode::SingleBlob { .. } => 64,
            CachedFileNode::Tree { links, .. } => 128 + links.len() * 128,
        }
    }
}

/// Content-addressed bounded caches shared across all `HashtreeFuse` operations.
/// Every cache entry is keyed by immutable `Cid` (hash + key) and never goes stale.
pub(crate) struct CacheStore {
    dirs: Mutex<ByteLru<CidKey, Arc<CachedDir>>>,
    file_sizes: Mutex<ByteLru<CidKey, u64>>,
    file_nodes: Mutex<ByteLru<CidKey, Arc<CachedFileNode>>>,
    chunks: Mutex<ByteLru<CidKey, Arc<Vec<u8>>>>,
}

impl CacheStore {
    pub(crate) fn new() -> Self {
        Self {
            dirs: Mutex::new(ByteLru::new(MAX_DIR_CACHE_ITEMS, MAX_DIR_CACHE_BYTES)),
            file_sizes: Mutex::new(ByteLru::new(
                MAX_FILE_SIZE_CACHE_ITEMS,
                MAX_FILE_SIZE_CACHE_ITEMS * 64,
            )),
            file_nodes: Mutex::new(ByteLru::new(
                MAX_FILE_NODE_CACHE_ITEMS,
                MAX_FILE_NODE_CACHE_BYTES,
            )),
            chunks: Mutex::new(ByteLru::new(MAX_CHUNK_CACHE_ITEMS, MAX_CHUNK_CACHE_BYTES)),
        }
    }

    pub(crate) fn get_dir(&self, cid: &Cid) -> Option<Arc<CachedDir>> {
        self.dirs.lock().unwrap().get(&CidKey::from(cid)).cloned()
    }

    pub(crate) fn put_dir(&self, cid: Cid, dir: Arc<CachedDir>) {
        let weight = dir.estimated_bytes();
        self.dirs
            .lock()
            .unwrap()
            .insert(CidKey::from(&cid), dir, weight);
    }

    pub(crate) fn get_file_size(&self, cid: &Cid) -> Option<u64> {
        self.file_sizes
            .lock()
            .unwrap()
            .get(&CidKey::from(cid))
            .copied()
    }

    pub(crate) fn put_file_size(&self, cid: Cid, size: u64) {
        self.file_sizes
            .lock()
            .unwrap()
            .insert(CidKey::from(&cid), size, 64);
    }

    pub(crate) fn get_file_node(&self, cid: &Cid) -> Option<Arc<CachedFileNode>> {
        self.file_nodes
            .lock()
            .unwrap()
            .get(&CidKey::from(cid))
            .cloned()
    }

    pub(crate) fn put_file_node(&self, cid: Cid, node: Arc<CachedFileNode>) {
        let weight = node.estimated_bytes();
        self.file_nodes
            .lock()
            .unwrap()
            .insert(CidKey::from(&cid), node, weight);
    }

    pub(crate) fn get_chunk(&self, cid: &Cid) -> Option<Arc<Vec<u8>>> {
        self.chunks.lock().unwrap().get(&CidKey::from(cid)).cloned()
    }

    pub(crate) fn put_chunk(&self, cid: Cid, bytes: Arc<Vec<u8>>) {
        if bytes.len() > MAX_CACHEABLE_CHUNK_BYTES {
            return;
        }
        let weight = bytes.len().max(64);
        self.chunks
            .lock()
            .unwrap()
            .insert(CidKey::from(&cid), bytes, weight);
    }
}
