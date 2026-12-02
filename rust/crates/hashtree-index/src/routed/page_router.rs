//! Streaming logarithmic page-router writer & reader (`iris-social/post-search-v5-page-router@1`).

use std::sync::Arc;

use hashtree_core::{
    decode_tree_node, nhash_decode, nhash_encode, sha256, Hash, Link, LinkType, Store,
};
use serde::{Deserialize, Serialize};

use super::packed_page::{
    decode_packed_page, read_packed_page, PackedPage, PackedPageKind, PACKED_PAGE_FORMAT,
};
use super::{compare_utf16, encode_public_dir, Result, RoutedError};

pub const PAGE_ROUTER_FORMAT: &str = "iris-social/post-search-v5-page-router@1";
pub const PAGE_ROUTER_MAX_METADATA_BYTES: usize = 1_048_576;
pub const PAGE_ROUTER_MAX_CHILDREN: usize = 128;
pub const PAGE_ROUTER_MAX_HEIGHT: usize = 52;
const ROUTER_INDEX_ENVELOPE_OVERHEAD_BYTES: usize = 512;
const INDEX_ENTRY: &str = "index.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageDescriptor {
    pub min_key: String,
    pub max_key: String,
    pub hash: Hash,
    pub byte_length: usize,
    pub entry_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRouterSummary {
    pub hash: Hash,
    pub page_kind: PackedPageKind,
    pub min_key: String,
    pub max_key: String,
    pub height: usize,
    pub page_count: u64,
    pub router_node_count: u64,
    pub reachable_node_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePageDescriptor {
    pub min_key: String,
    pub max_key: String,
    pub root: String,
    pub byte_length: usize,
    pub entry_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireNodeDescriptor {
    pub min_key: String,
    pub max_key: String,
    pub root: String,
    pub height: usize,
    pub page_count: u64,
    pub router_node_count: u64,
    pub reachable_node_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageRouterLeafIndex {
    pub format: String,
    pub packed_page_format: String,
    pub page_kind: PackedPageKind,
    pub kind: String,
    pub height: usize,
    pub min_key: String,
    pub max_key: String,
    pub page_count: u64,
    pub router_node_count: u64,
    pub reachable_node_count: u64,
    pub children: Vec<WirePageDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageRouterInternalIndex {
    pub format: String,
    pub packed_page_format: String,
    pub page_kind: PackedPageKind,
    pub kind: String,
    pub height: usize,
    pub min_key: String,
    pub max_key: String,
    pub page_count: u64,
    pub router_node_count: u64,
    pub reachable_node_count: u64,
    pub children: Vec<WireNodeDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageRouterIndex {
    Leaf(PageRouterLeafIndex),
    Internal(PageRouterInternalIndex),
}

impl PageRouterIndex {
    pub fn summary(&self, hash: Hash) -> PageRouterSummary {
        match self {
            Self::Leaf(i) => PageRouterSummary {
                hash,
                page_kind: i.page_kind,
                min_key: i.min_key.clone(),
                max_key: i.max_key.clone(),
                height: i.height,
                page_count: i.page_count,
                router_node_count: i.router_node_count,
                reachable_node_count: i.reachable_node_count,
            },
            Self::Internal(i) => PageRouterSummary {
                hash,
                page_kind: i.page_kind,
                min_key: i.min_key.clone(),
                max_key: i.max_key.clone(),
                height: i.height,
                page_count: i.page_count,
                router_node_count: i.router_node_count,
                reachable_node_count: i.reachable_node_count,
            },
        }
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let bytes = match self {
            Self::Leaf(i) => serde_json::to_vec(i)?,
            Self::Internal(i) => serde_json::to_vec(i)?,
        };
        if bytes.len() > PAGE_ROUTER_MAX_METADATA_BYTES {
            return Err(RoutedError::Invalid(
                "page router metadata exceeds 1 MiB".into(),
            ));
        }
        Ok(bytes)
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_slice(bytes)?;
        let kind = value
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or_else(|| RoutedError::Invalid("missing page router kind".into()))?;
        let parsed = match kind {
            "leaf" => Self::Leaf(serde_json::from_value(value)?),
            "internal" => Self::Internal(serde_json::from_value(value)?),
            _ => return Err(RoutedError::Invalid(format!("invalid router kind: {kind}"))),
        };
        Ok(parsed)
    }
}

struct PendingGroup<T, W> {
    items: Vec<T>,
    wire: Vec<W>,
    bytes: usize,
    first_bytes: usize,
}

impl<T, W> Default for PendingGroup<T, W> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            wire: Vec::new(),
            bytes: 0,
            first_bytes: 0,
        }
    }
}

impl<T, W> PendingGroup<T, W> {
    fn exceeds_upper_bound(&self, entry_bytes: usize) -> bool {
        ROUTER_INDEX_ENVELOPE_OVERHEAD_BYTES + self.bytes + self.first_bytes + entry_bytes * 2
            > PAGE_ROUTER_MAX_METADATA_BYTES
    }

    fn push(&mut self, item: T, wire: W, entry_bytes: usize) {
        if self.items.is_empty() {
            self.first_bytes = entry_bytes;
        }
        self.items.push(item);
        self.wire.push(wire);
        self.bytes += entry_bytes;
    }
}

fn to_wire_page(d: &PageDescriptor) -> Result<WirePageDescriptor> {
    Ok(WirePageDescriptor {
        min_key: d.min_key.clone(),
        max_key: d.max_key.clone(),
        root: nhash_encode(&d.hash)?,
        byte_length: d.byte_length,
        entry_count: d.entry_count,
    })
}

fn to_wire_node(s: &PageRouterSummary) -> Result<WireNodeDescriptor> {
    Ok(WireNodeDescriptor {
        min_key: s.min_key.clone(),
        max_key: s.max_key.clone(),
        root: nhash_encode(&s.hash)?,
        height: s.height,
        page_count: s.page_count,
        router_node_count: s.router_node_count,
        reachable_node_count: s.reachable_node_count,
    })
}

fn leaf_index(page_kind: PackedPageKind, children: Vec<WirePageDescriptor>) -> PageRouterLeafIndex {
    let min_key = children[0].min_key.clone();
    let max_key = children.last().unwrap().max_key.clone();
    let page_count = children.len() as u64;
    PageRouterLeafIndex {
        format: PAGE_ROUTER_FORMAT.to_owned(),
        packed_page_format: PACKED_PAGE_FORMAT.to_owned(),
        page_kind,
        kind: "leaf".to_owned(),
        height: 0,
        min_key,
        max_key,
        page_count,
        router_node_count: 2,
        reachable_node_count: page_count + 2,
        children,
    }
}

fn internal_index(
    page_kind: PackedPageKind,
    children: Vec<WireNodeDescriptor>,
) -> Result<PageRouterInternalIndex> {
    let height = children[0].height + 1;
    if height > PAGE_ROUTER_MAX_HEIGHT || children.iter().any(|c| c.height != height - 1) {
        return Err(RoutedError::Invalid(
            "page router child heights are inconsistent".into(),
        ));
    }
    let min_key = children[0].min_key.clone();
    let max_key = children.last().unwrap().max_key.clone();
    let page_count: u64 = children.iter().map(|c| c.page_count).sum();
    let router_node_count: u64 = 2 + children.iter().map(|c| c.router_node_count).sum::<u64>();
    let reachable_node_count: u64 =
        2 + children.iter().map(|c| c.reachable_node_count).sum::<u64>();
    Ok(PageRouterInternalIndex {
        format: PAGE_ROUTER_FORMAT.to_owned(),
        packed_page_format: PACKED_PAGE_FORMAT.to_owned(),
        page_kind,
        kind: "internal".to_owned(),
        height,
        min_key,
        max_key,
        page_count,
        router_node_count,
        reachable_node_count,
        children,
    })
}

/// Streaming single-pass writer producing a deterministic logarithmic page router.
pub struct PageRouterWriter<S: Store> {
    store: Arc<S>,
    page_kind: PackedPageKind,
    pending_pages: PendingGroup<PageDescriptor, WirePageDescriptor>,
    levels: Vec<PendingGroup<PageRouterSummary, WireNodeDescriptor>>,
    previous_max_key: Option<String>,
}

impl<S: Store> PageRouterWriter<S> {
    pub fn new(store: Arc<S>, page_kind: PackedPageKind) -> Self {
        Self {
            store,
            page_kind,
            pending_pages: PendingGroup::default(),
            levels: Vec::new(),
            previous_max_key: None,
        }
    }

    pub async fn append_page_bytes(&mut self, bytes: Vec<u8>) -> Result<PageDescriptor> {
        let page = decode_packed_page(&bytes)?;
        if page.kind != self.page_kind {
            return Err(RoutedError::Invalid(
                "routed page kind is inconsistent".into(),
            ));
        }
        let min_key = page.entries[0].0.clone();
        let max_key = page.entries.last().unwrap().0.clone();
        let entry_count = page.entries.len();
        let byte_length = bytes.len();
        let hash = sha256(&bytes);
        self.store.put(hash, bytes).await?;
        let descriptor = PageDescriptor {
            min_key,
            max_key,
            hash,
            byte_length,
            entry_count,
        };
        self.append_descriptor(descriptor.clone()).await?;
        Ok(descriptor)
    }

    pub async fn append_preencoded_page(
        &mut self,
        bytes: Vec<u8>,
        min_key: String,
        max_key: String,
        entry_count: usize,
    ) -> Result<PageDescriptor> {
        let byte_length = bytes.len();
        let hash = sha256(&bytes);
        self.store.put(hash, bytes).await?;
        let descriptor = PageDescriptor {
            min_key,
            max_key,
            hash,
            byte_length,
            entry_count,
        };
        self.append_descriptor(descriptor.clone()).await?;
        Ok(descriptor)
    }

    async fn append_descriptor(&mut self, descriptor: PageDescriptor) -> Result<()> {
        if let Some(prev) = &self.previous_max_key {
            if !compare_utf16(prev, &descriptor.min_key).is_lt() {
                return Err(RoutedError::Invalid(
                    "page descriptors overlap or are out of order".into(),
                ));
            }
        }
        let wire = to_wire_page(&descriptor)?;
        let entry_bytes = serde_json::to_vec(&wire)?.len() + 1;
        if !self.pending_pages.items.is_empty()
            && self.pending_pages.exceeds_upper_bound(entry_bytes)
        {
            let mut candidate = self.pending_pages.wire.clone();
            candidate.push(wire.clone());
            let candidate_idx = PageRouterIndex::Leaf(leaf_index(self.page_kind, candidate));
            if candidate_idx.encode().is_err() {
                self.flush_pages().await?;
            }
        }
        self.previous_max_key = Some(descriptor.max_key.clone());
        self.pending_pages.push(descriptor, wire, entry_bytes);
        if self.pending_pages.items.len() == PAGE_ROUTER_MAX_CHILDREN {
            self.flush_pages().await?;
        }
        Ok(())
    }

    async fn flush_pages(&mut self) -> Result<()> {
        if self.pending_pages.items.is_empty() {
            return Ok(());
        }
        let group = std::mem::take(&mut self.pending_pages);
        let node = self.write_leaf_node(&group.items, group.wire).await?;
        self.emit(0, node).await
    }

    async fn emit(&mut self, start_level: usize, start_node: PageRouterSummary) -> Result<()> {
        let mut level = start_level;
        let mut node = start_node;
        loop {
            while self.levels.len() <= level {
                self.levels.push(PendingGroup::default());
            }
            let wire = to_wire_node(&node)?;
            let entry_bytes = serde_json::to_vec(&wire)?.len() + 1;
            let must_flush_before = !self.levels[level].items.is_empty()
                && self.levels[level].exceeds_upper_bound(entry_bytes)
                && {
                    let mut candidate = self.levels[level].wire.clone();
                    candidate.push(wire.clone());
                    internal_index(self.page_kind, candidate)
                        .and_then(|idx| PageRouterIndex::Internal(idx).encode())
                        .is_err()
                };
            if must_flush_before {
                let pending = std::mem::take(&mut self.levels[level]);
                let parent = self
                    .write_internal_node(&pending.items, pending.wire)
                    .await?;
                self.levels[level].push(node, wire, entry_bytes);
                level += 1;
                node = parent;
                continue;
            }
            self.levels[level].push(node, wire, entry_bytes);
            if self.levels[level].items.len() == PAGE_ROUTER_MAX_CHILDREN {
                let full = std::mem::take(&mut self.levels[level]);
                let parent = self.write_internal_node(&full.items, full.wire).await?;
                level += 1;
                node = parent;
                continue;
            }
            break;
        }
        Ok(())
    }

    pub async fn finish(mut self) -> Result<PageRouterSummary> {
        if self.previous_max_key.is_none() {
            return Err(RoutedError::Invalid(
                "page router requires at least one page".into(),
            ));
        }
        self.flush_pages().await?;
        loop {
            let occupied: Vec<usize> = self
                .levels
                .iter()
                .enumerate()
                .filter_map(|(i, g)| (!g.items.is_empty()).then_some(i))
                .collect();
            if occupied.len() == 1 && self.levels[occupied[0]].items.len() == 1 {
                return Ok(self.levels[occupied[0]].items.pop().unwrap());
            }
            let lowest = *occupied
                .first()
                .ok_or_else(|| RoutedError::Invalid("page router lost its root".into()))?;
            let group = std::mem::take(&mut self.levels[lowest]);
            let parent = self.write_internal_node(&group.items, group.wire).await?;
            self.emit(lowest + 1, parent).await?;
        }
    }

    async fn write_leaf_node(
        &self,
        children: &[PageDescriptor],
        wire_children: Vec<WirePageDescriptor>,
    ) -> Result<PageRouterSummary> {
        let index = PageRouterIndex::Leaf(leaf_index(self.page_kind, wire_children));
        let mut links = Vec::with_capacity(children.len() + 1);
        for (i, child) in children.iter().enumerate() {
            links.push(Link {
                hash: child.hash,
                name: Some(format!("page-{i:03}")),
                size: child.byte_length as u64,
                key: None,
                link_type: LinkType::Blob,
                meta: None,
            });
        }
        self.write_node(&index, links).await
    }

    async fn write_internal_node(
        &self,
        children: &[PageRouterSummary],
        wire_children: Vec<WireNodeDescriptor>,
    ) -> Result<PageRouterSummary> {
        let index = PageRouterIndex::Internal(internal_index(self.page_kind, wire_children)?);
        let mut links = Vec::with_capacity(children.len() + 1);
        for (i, child) in children.iter().enumerate() {
            links.push(Link {
                hash: child.hash,
                name: Some(format!("node-{i:03}")),
                size: child.reachable_node_count,
                key: None,
                link_type: LinkType::Dir,
                meta: None,
            });
        }
        self.write_node(&index, links).await
    }

    async fn write_node(
        &self,
        index: &PageRouterIndex,
        mut links: Vec<Link>,
    ) -> Result<PageRouterSummary> {
        let index_bytes = index.encode()?;
        let index_len = index_bytes.len() as u64;
        let index_hash = sha256(&index_bytes);
        self.store.put(index_hash, index_bytes).await?;
        links.push(Link {
            hash: index_hash,
            name: Some(INDEX_ENTRY.to_owned()),
            size: index_len,
            key: None,
            link_type: LinkType::Blob,
            meta: None,
        });
        let (dir_bytes, dir_hash) = encode_public_dir(links)?;
        self.store.put(dir_hash, dir_bytes).await?;
        Ok(index.summary(dir_hash))
    }
}

/// Reader for a `PageRouter` branch (point lookup + ordered streaming page scan).
pub struct PageRouterReader<S: Store> {
    store: Arc<S>,
    root_hash: Hash,
    root_index: PageRouterIndex,
}

impl<S: Store> PageRouterReader<S> {
    pub async fn open(store: Arc<S>, root_hash: Hash) -> Result<Self> {
        let root_index = read_router_node(&*store, &root_hash).await?;
        Ok(Self {
            store,
            root_hash,
            root_index,
        })
    }

    pub fn summary(&self) -> PageRouterSummary {
        self.root_index.summary(self.root_hash)
    }

    /// Collect all leaf page hashes in canonical sorted key order (without loading page payloads).
    pub async fn collect_page_hashes(&self) -> Result<Vec<Hash>> {
        let mut out = Vec::with_capacity(self.summary().page_count as usize);
        let mut stack: Vec<PageRouterIndex> = vec![self.root_index.clone()];
        while let Some(node) = stack.pop() {
            match node {
                PageRouterIndex::Leaf(leaf) => {
                    for child in &leaf.children {
                        let decoded = nhash_decode(&child.root)?;
                        out.push(decoded.hash);
                    }
                }
                PageRouterIndex::Internal(internal) => {
                    for child in internal.children.iter().rev() {
                        let decoded = nhash_decode(&child.root)?;
                        let child_idx = read_router_node(&*self.store, &decoded.hash).await?;
                        stack.push(child_idx);
                    }
                }
            }
        }
        Ok(out)
    }

    pub async fn read_page(&self, hash: &Hash) -> Result<PackedPage> {
        read_packed_page(&*self.store, hash).await
    }

    pub async fn get(&self, key: &str) -> Result<Option<String>> {
        let mut current = self.root_index.clone();
        loop {
            match current {
                PageRouterIndex::Leaf(leaf) => {
                    let idx = leaf
                        .children
                        .binary_search_by(|c| {
                            if compare_utf16(key, &c.min_key).is_lt() {
                                std::cmp::Ordering::Greater
                            } else if compare_utf16(key, &c.max_key).is_gt() {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Equal
                            }
                        })
                        .ok();
                    let Some(i) = idx else {
                        return Ok(None);
                    };
                    let decoded = nhash_decode(&leaf.children[i].root)?;
                    let page = read_packed_page(&*self.store, &decoded.hash).await?;
                    return Ok(page
                        .entries
                        .binary_search_by(|(k, _)| compare_utf16(k, key))
                        .ok()
                        .map(|pos| page.entries[pos].1.clone()));
                }
                PageRouterIndex::Internal(internal) => {
                    let idx = internal
                        .children
                        .binary_search_by(|c| {
                            if compare_utf16(key, &c.min_key).is_lt() {
                                std::cmp::Ordering::Greater
                            } else if compare_utf16(key, &c.max_key).is_gt() {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Equal
                            }
                        })
                        .ok();
                    let Some(i) = idx else {
                        return Ok(None);
                    };
                    let decoded = nhash_decode(&internal.children[i].root)?;
                    current = read_router_node(&*self.store, &decoded.hash).await?;
                }
            }
        }
    }
}

async fn read_router_node<S: Store>(store: &S, hash: &Hash) -> Result<PageRouterIndex> {
    let dir_bytes = store
        .get(hash)
        .await?
        .ok_or_else(|| RoutedError::Invalid("missing page router directory node".into()))?;
    let node = decode_tree_node(&dir_bytes)?;
    let index_link = node
        .links
        .iter()
        .find(|l| l.name.as_deref() == Some(INDEX_ENTRY))
        .ok_or_else(|| {
            RoutedError::Invalid("missing index.json link in page router node".into())
        })?;
    let index_bytes = store
        .get(&index_link.hash)
        .await?
        .ok_or_else(|| RoutedError::Invalid("missing page router index.json block".into()))?;
    PageRouterIndex::parse(&index_bytes)
}
