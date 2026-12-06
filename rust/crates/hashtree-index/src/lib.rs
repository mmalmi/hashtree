//! Content-addressed B-tree indexes backed by hashtree.

mod compact;
mod link_diff;
mod link_lookup;
mod link_update;
pub mod routed;
mod search;
pub use compact::{
    BTreeCompactReport, CompactLinksOptions, CompactWaveProgress, LinkTreeDepthProbe,
};
pub use link_diff::{LinkComparisonLimits, LinkComparisonReport, LinkTreeVerifier};

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use hashtree_core::{
    Cid, DirEntry, Hash, HashTree, HashTreeConfig, HashTreeError, LinkType, Store, TreeEntry,
};
pub use search::{
    SearchError, SearchIndex, SearchIndexOptions, SearchLinkResult, SearchOptions, SearchResult,
};

const DEFAULT_ORDER: usize = 32;
const UPDATE_CHILD_CONCURRENCY: usize = 4;
const PARALLEL_UPDATE_MIN_CHANGES: usize = 2;
const PARALLEL_STRING_UPDATE_MIN_CHANGES: usize = 256;

#[derive(Debug, Clone, Default)]
pub struct BTreeOptions {
    pub order: Option<usize>,
}

/// Result of a copy-on-write link-index update.
///
/// `superseded_nodes` contains only B-tree directory nodes replaced by `root`.
/// Their referenced values and untouched descendant nodes are deliberately not
/// included. Callers may delete these nodes after the new root is durable.
#[derive(Debug, Clone, Default)]
pub struct BTreeLinkUpdate {
    pub root: Option<Cid>,
    pub superseded_nodes: Vec<Cid>,
}

/// Exhaustive structural validation report for one CID-link B-tree.
///
/// Validation reads every B-tree node through the configured store while
/// retaining only one root-to-leaf path at a time. Linked value blobs are
/// deliberately reported as samples rather than traversed: callers that know
/// the value format can validate those CIDs semantically.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BTreeLinkValidation {
    pub nodes: u64,
    pub links: u64,
    pub first: Option<(String, Cid)>,
    pub last: Option<(String, Cid)>,
}

/// Exhaustive structural validation report for one string-value B-tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BTreeValueValidation {
    pub nodes: u64,
    pub entries: u64,
    pub first: Option<String>,
    pub last: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum BTreeError {
    #[error("hash tree error: {0}")]
    HashTree(#[from] HashTreeError),
    #[error("value was not valid utf-8: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),
    #[error("sorted B-tree input moved backwards from `{previous}` to `{next}`")]
    UnsortedInput { previous: String, next: String },
    #[error("invalid CID-link B-tree: {0}")]
    InvalidLinkTree(String),
    #[error("invalid string-value B-tree: {0}")]
    InvalidValueTree(String),
}

#[derive(Debug, Clone)]
struct SplitResult {
    left: Cid,
    right: Cid,
    left_first_key: String,
    right_first_key: String,
    left_count: u64,
    right_count: u64,
}

#[derive(Debug, Clone, Copy)]
enum InsertValue<'a> {
    String(&'a str),
    Link(&'a Cid),
}

type BTreeFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, BTreeError>> + 'a>>;

pub struct BTree<S: Store> {
    store: Arc<S>,
    tree: HashTree<S>,
    max_keys: usize,
    update_child_concurrency: usize,
    read_child_concurrency: usize,
}

/// Incremental builder for an already sorted CID-link stream.
pub struct BTreeLinkBulkBuilder<'a, S: Store> {
    index: &'a BTree<S>,
    levels: Vec<Vec<BuiltNode>>,
    leaf: Vec<(String, Cid)>,
    pending: Option<(String, Cid)>,
}

#[derive(Debug, Clone)]
struct BuiltNode {
    first_key: String,
    cid: Cid,
    count: Option<u64>,
}

#[derive(Debug, Default)]
struct LinkNodeUpdate {
    nodes: Vec<BuiltNode>,
    superseded_nodes: Vec<Cid>,
}

impl<S: Store> BTree<S> {
    pub fn new(store: Arc<S>, options: BTreeOptions) -> Self {
        let order = options.order.unwrap_or(DEFAULT_ORDER).max(2);
        Self {
            tree: HashTree::new(HashTreeConfig::new(Arc::clone(&store))),
            store,
            max_keys: order - 1,
            update_child_concurrency: UPDATE_CHILD_CONCURRENCY,
            read_child_concurrency: 1,
        }
    }

    /// Bound parallel copy-on-write subtree updates.
    ///
    /// Large derived-index projections can touch many independent root
    /// children at once. Restricting that fanout lets callers operating under
    /// a tight memory cgroup trade throughput for a lower peak working set.
    pub fn with_update_concurrency(mut self, concurrency: usize) -> Self {
        self.update_child_concurrency = concurrency.max(1);
        self
    }

    /// Bound scoped workers for bulk required reads from a synchronous local store.
    /// Defaults to one; opt in only when store futures can run on scoped workers.
    /// Descendant reads share this bound rather than spawning at every depth.
    pub fn with_read_concurrency(mut self, concurrency: usize) -> Self {
        self.read_child_concurrency = concurrency.clamp(1, 64);
        self
    }

    pub fn read_concurrency(&self) -> usize {
        self.read_child_concurrency
    }

    pub fn update_concurrency(&self) -> usize {
        self.update_child_concurrency
    }

    pub fn order(&self) -> usize {
        self.max_keys + 1
    }

    pub async fn insert(
        &self,
        root: Option<&Cid>,
        key: &str,
        value: &str,
    ) -> Result<Cid, BTreeError> {
        if let Some(root) = root {
            let result = self
                .insert_recursive(root.clone(), key, InsertValue::String(value), true)
                .await?;
            return self.finish_insert(root, result).await;
        }

        self.create_leaf(&[(key.to_string(), value.to_string())])
            .await
    }

    pub async fn get(&self, root: Option<&Cid>, key: &str) -> Result<Option<String>, BTreeError> {
        let Some(root) = root else {
            return Ok(None);
        };
        let mut current = root.clone();
        loop {
            let entries = self.tree.list_directory(&current).await?;
            if is_leaf_node(&entries) {
                let escaped = escape_key_cow(key);
                let Some(entry) = entries.iter().find(|entry| entry.name == escaped.as_ref())
                else {
                    return Ok(None);
                };
                if entry.link_type != LinkType::Blob {
                    return Ok(None);
                }

                let cid = entry_cid(entry);
                let Some(data) = self.tree.get(&cid, None).await? else {
                    return Ok(None);
                };
                return Ok(Some(String::from_utf8(data)?));
            }

            let child_idx = find_child_index(&entries, key);
            current = entry_cid(&entries[child_idx]);
        }
    }

    pub async fn insert_link(
        &self,
        root: Option<&Cid>,
        key: &str,
        target_cid: &Cid,
    ) -> Result<Cid, BTreeError> {
        if let Some(root) = root {
            let result = self
                .insert_recursive(root.clone(), key, InsertValue::Link(target_cid), true)
                .await?;
            return self.finish_insert(root, result).await;
        }

        self.create_leaf_with_links(&[(key.to_string(), target_cid.clone())])
            .await
    }

    pub async fn insert_link_unchecked(
        &self,
        root: Option<&Cid>,
        key: &str,
        target_cid: &Cid,
    ) -> Result<Cid, BTreeError> {
        if let Some(root) = root {
            let result = self
                .insert_recursive(root.clone(), key, InsertValue::Link(target_cid), false)
                .await?;
            return self.finish_insert(root, result).await;
        }

        self.create_leaf_with_links(&[(key.to_string(), target_cid.clone())])
            .await
    }

    pub async fn get_link(&self, root: Option<&Cid>, key: &str) -> Result<Option<Cid>, BTreeError> {
        let Some(root) = root else {
            return Ok(None);
        };
        let mut current = root.clone();
        loop {
            let entries = self.tree.list_directory(&current).await?;
            if is_leaf_node(&entries) {
                let escaped = escape_key_cow(key);
                let Some(entry) = entries.iter().find(|entry| entry.name == escaped.as_ref())
                else {
                    return Ok(None);
                };
                if entry.link_type != LinkType::File {
                    return Ok(None);
                }
                return Ok(Some(entry_cid(entry)));
            }

            let child_idx = find_child_index(&entries, key);
            current = entry_cid(&entries[child_idx]);
        }
    }

    /// Resolve many link keys in one tree walk, skipping subtrees that cannot
    /// contain any requested key.
    pub async fn get_links<I>(
        &self,
        root: Option<&Cid>,
        keys: I,
    ) -> Result<BTreeMap<String, Cid>, BTreeError>
    where
        I: IntoIterator<Item = String>,
    {
        let Some(root) = root else {
            return Ok(BTreeMap::new());
        };
        let mut keys = keys.into_iter().collect::<Vec<_>>();
        if keys.is_empty() {
            return Ok(BTreeMap::new());
        }
        keys.sort_unstable();
        keys.dedup();
        self.get_links_recursive(root.clone(), &keys, false, true)
            .await
    }

    /// Resolve link keys without interpreting unavailable existing nodes as misses.
    pub async fn get_links_required<I>(
        &self,
        root: &Cid,
        keys: I,
    ) -> Result<BTreeMap<String, Cid>, BTreeError>
    where
        I: IntoIterator<Item = String>,
    {
        let mut keys = keys.into_iter().collect::<Vec<_>>();
        if keys.is_empty() {
            return Ok(BTreeMap::new());
        }
        keys.sort_unstable();
        keys.dedup();
        self.get_links_recursive(root.clone(), &keys, true, true)
            .await
    }

    pub async fn entries(&self, root: Option<&Cid>) -> Result<Vec<(String, String)>, BTreeError> {
        let Some(root) = root else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        self.traverse_in_order(root.clone(), &mut out).await?;
        Ok(out)
    }

    pub async fn links_entries(
        &self,
        root: Option<&Cid>,
    ) -> Result<Vec<(String, Cid)>, BTreeError> {
        let Some(root) = root else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        self.traverse_links_in_order(root.clone(), &mut out).await?;
        Ok(out)
    }

    pub async fn links_entries_limited(
        &self,
        root: Option<&Cid>,
        limit: usize,
    ) -> Result<Vec<(String, Cid)>, BTreeError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(root) = root else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(limit.min(1024));
        self.range_link_traverse_limited(root.clone(), None, None, limit, false, &mut out)
            .await?;
        Ok(out)
    }

    /// Count CID links by walking the tree.
    ///
    /// Uses stored subtree sizes when available, but scans descendants when
    /// older roots do not carry complete counts.
    pub async fn count_links(&self, root: Option<&Cid>) -> Result<u64, BTreeError> {
        self.scan_links(root).await
    }

    /// Count CID links by explicitly walking the tree.
    pub async fn scan_links(&self, root: Option<&Cid>) -> Result<u64, BTreeError> {
        let Some(root) = root else {
            return Ok(0);
        };
        self.count_links_recursive(root.clone(), false).await
    }

    /// Exhaustively validate every node in a CID-link B-tree.
    ///
    /// Unlike [`Self::scan_links`], this never trusts stored subtree counts.
    /// It walks every descendant node, verifies routing separators, strict key
    /// order, leaf link types, and exact subtree counts, and returns real leaf
    /// samples for caller-specific value validation.
    pub async fn validate_link_tree(
        &self,
        root: Option<&Cid>,
    ) -> Result<BTreeLinkValidation, BTreeError> {
        let Some(root) = root else {
            return Ok(BTreeLinkValidation::default());
        };
        self.validate_link_tree_recursive(root.clone()).await
    }

    /// Exhaustively validate every node in a string-value B-tree.
    ///
    /// This verifies strict key order, homogeneous node link types, routing
    /// separators, and exact stored subtree counts. Callers can then traverse
    /// [`Self::entries`] to validate every value semantically.
    pub async fn validate_value_tree(
        &self,
        root: Option<&Cid>,
    ) -> Result<BTreeValueValidation, BTreeError> {
        let Some(root) = root else {
            return Ok(BTreeValueValidation::default());
        };
        self.validate_value_tree_recursive(root.clone()).await
    }

    /// Read the stored CID-link count from the root node without scanning.
    ///
    /// Returns `Ok(None)` when the root was built by older code that does not
    /// store complete subtree sizes.
    pub async fn count_stored_links(&self, root: Option<&Cid>) -> Result<Option<u64>, BTreeError> {
        let Some(root) = root else {
            return Ok(Some(0));
        };

        let entries = self.tree.list_directory(root).await?;
        if is_leaf_node(&entries) {
            return Ok(Some(count_link_entries(&entries)));
        }

        let mut count = 0;
        for entry in &entries {
            let Some(child_count) = stored_link_subtree_count(entry) else {
                return Ok(None);
            };
            count += child_count;
        }
        Ok(Some(count))
    }

    pub async fn range(
        &self,
        root: &Cid,
        start: Option<&str>,
        end: Option<&str>,
    ) -> Result<Vec<(String, String)>, BTreeError> {
        let mut out = Vec::new();
        self.range_traverse(root.clone(), start, end, None, &mut out)
            .await?;
        Ok(out)
    }

    pub async fn prefix(
        &self,
        root: &Cid,
        prefix: &str,
    ) -> Result<Vec<(String, String)>, BTreeError> {
        let end = increment_prefix(prefix);
        self.range(root, Some(prefix), end.as_deref()).await
    }

    pub async fn prefix_limited(
        &self,
        root: &Cid,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<(String, String)>, BTreeError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let end = increment_prefix(prefix);
        let mut out = Vec::with_capacity(limit.min(1024));
        self.range_traverse(
            root.clone(),
            Some(prefix),
            end.as_deref(),
            Some(limit),
            &mut out,
        )
        .await?;
        Ok(out)
    }

    pub async fn prefix_links(
        &self,
        root: &Cid,
        prefix: &str,
    ) -> Result<Vec<(String, Cid)>, BTreeError> {
        let end = increment_prefix(prefix);
        let mut out = Vec::new();
        self.range_link_traverse(root.clone(), Some(prefix), end.as_deref(), &mut out)
            .await?;
        Ok(out)
    }

    pub async fn prefix_links_limited(
        &self,
        root: &Cid,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<(String, Cid)>, BTreeError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let end = increment_prefix(prefix);
        let mut out = Vec::with_capacity(limit.min(1024));
        self.range_link_traverse_limited(
            root.clone(),
            Some(prefix),
            end.as_deref(),
            limit,
            false,
            &mut out,
        )
        .await?;
        Ok(out)
    }

    /// Read a bounded page of CID-link entries in key order.
    ///
    /// `start` is inclusive and `end` is exclusive. Use
    /// [`Self::range_links_limited_after`] for forward pagination; synthesizing
    /// an exclusive bound by appending a character can skip valid keys.
    pub async fn range_links_limited(
        &self,
        root: &Cid,
        start: Option<&str>,
        end: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, Cid)>, BTreeError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(limit.min(1024));
        self.range_link_traverse_limited(root.clone(), start, end, limit, false, &mut out)
            .await?;
        Ok(out)
    }

    /// Read a bounded page strictly after `after`, with an exclusive `end`.
    ///
    /// This remains correct for arbitrary string keys, including keys that
    /// contain NUL characters or have the prior key as a prefix.
    pub async fn range_links_limited_after(
        &self,
        root: &Cid,
        after: Option<&str>,
        end: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, Cid)>, BTreeError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let fetch_limit = limit.saturating_add(1);
        let mut page = Vec::with_capacity(fetch_limit.min(1024));
        self.range_link_traverse_limited(root.clone(), after, end, fetch_limit, false, &mut page)
            .await?;
        if let Some(after) = after {
            if page.first().is_some_and(|(key, _)| key.as_str() <= after) {
                page.retain(|(key, _)| key.as_str() > after);
            }
        }
        page.truncate(limit);
        Ok(page)
    }

    /// Read a bounded link page while requiring every visited node to exist.
    /// `after` switches the inclusive start into an exclusive continuation.
    pub async fn range_links_required(
        &self,
        root: &Cid,
        start: &str,
        end: &str,
        limit: usize,
        after: bool,
    ) -> Result<Vec<(String, Cid)>, BTreeError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let fetch_limit = limit.saturating_add(usize::from(after));
        let mut page = Vec::with_capacity(fetch_limit.min(1024));
        self.range_link_traverse_limited(
            root.clone(),
            Some(start),
            Some(end),
            fetch_limit,
            true,
            &mut page,
        )
        .await?;
        if after && page.first().is_some_and(|(key, _)| key.as_str() <= start) {
            page.retain(|(key, _)| key.as_str() > start);
        }
        page.truncate(limit);
        Ok(page)
    }

    pub async fn delete(&self, root: &Cid, key: &str) -> Result<Option<Cid>, BTreeError> {
        Ok(self.delete_recursive(root.clone(), key).await?.cid)
    }

    pub async fn merge(
        &self,
        base: Option<&Cid>,
        other: Option<&Cid>,
        prefer_other: bool,
    ) -> Result<Option<Cid>, BTreeError> {
        let Some(other) = other else {
            return Ok(base.cloned());
        };
        let Some(base) = base else {
            return Ok(Some(other.clone()));
        };
        if cid_equals(base, other) {
            return Ok(Some(base.clone()));
        }

        let other_entries = self.entries(Some(other)).await?;
        if other_entries.is_empty() {
            return Ok(Some(base.clone()));
        }

        if prefer_other {
            return self
                .update(
                    Some(base),
                    other_entries
                        .into_iter()
                        .map(|(key, value)| (key, Some(value))),
                )
                .await;
        }

        let keys = other_entries
            .iter()
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        let mut existing = BTreeSet::new();
        self.existing_blob_keys_into(base.clone(), &keys, &mut existing)
            .await?;
        let changes: Vec<(String, Option<String>)> = other_entries
            .into_iter()
            .filter(|(key, _)| !existing.contains(key))
            .map(|(key, value)| (key, Some(value)))
            .collect();
        if changes.is_empty() {
            return Ok(Some(base.clone()));
        }
        self.update(Some(base), changes).await
    }

    pub async fn merge_links(
        &self,
        base: Option<&Cid>,
        other: Option<&Cid>,
        prefer_other: bool,
    ) -> Result<Option<Cid>, BTreeError> {
        let Some(other) = other else {
            return Ok(base.cloned());
        };
        let Some(base) = base else {
            return Ok(Some(other.clone()));
        };
        if cid_equals(base, other) {
            return Ok(Some(base.clone()));
        }

        let other_entries = self.links_entries(Some(other)).await?;
        if other_entries.is_empty() {
            return Ok(Some(base.clone()));
        }

        if prefer_other {
            return self
                .update_links(
                    Some(base),
                    other_entries.into_iter().map(|(key, cid)| (key, Some(cid))),
                )
                .await;
        }

        let existing = self
            .get_links(Some(base), other_entries.iter().map(|(key, _)| key.clone()))
            .await?;
        let changes: Vec<(String, Option<Cid>)> = other_entries
            .into_iter()
            .filter(|(key, _)| !existing.contains_key(key))
            .map(|(key, cid)| (key, Some(cid)))
            .collect();
        if changes.is_empty() {
            return Ok(Some(base.clone()));
        }
        self.update_links(Some(base), changes).await
    }

    pub async fn build<I>(&self, items: I) -> Result<Option<Cid>, BTreeError>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let sorted = sort_and_dedup_last_wins(items);
        if sorted.is_empty() {
            return Ok(None);
        }

        let mut level = self.build_string_leaves(&sorted).await?;
        drop(sorted);

        while level.len() > 1 {
            level = self.build_internal_level(&level).await?;
        }

        Ok(level.pop().map(|node| node.cid))
    }

    async fn build_string_leaves(
        &self,
        sorted: &[(String, String)],
    ) -> Result<Vec<BuiltNode>, BTreeError> {
        let chunk_count = sorted.len().div_ceil(self.max_keys);
        if self.update_child_concurrency > 1 && chunk_count >= 64 {
            let worker_count = self.update_child_concurrency.min(chunk_count);
            let chunks_per_worker = chunk_count.div_ceil(worker_count);
            let items_per_worker = chunks_per_worker * self.max_keys;
            return std::thread::scope(|scope| {
                let handles = sorted
                    .chunks(items_per_worker)
                    .map(|slice| {
                        scope.spawn(move || {
                            futures::executor::block_on(async {
                                let mut built =
                                    Vec::with_capacity(slice.len().div_ceil(self.max_keys));
                                for chunk in slice.chunks(self.max_keys) {
                                    let cid = self.create_leaf(chunk).await?;
                                    built.push(BuiltNode {
                                        first_key: chunk[0].0.clone(),
                                        cid,
                                        count: Some(chunk.len() as u64),
                                    });
                                }
                                Ok::<_, BTreeError>(built)
                            })
                        })
                    })
                    .collect::<Vec<_>>();
                let mut level = Vec::with_capacity(chunk_count);
                for handle in handles {
                    level.extend(
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
                    );
                }
                Ok(level)
            });
        }

        let mut level = Vec::with_capacity(chunk_count);
        for chunk in sorted.chunks(self.max_keys) {
            let cid = self.create_leaf(chunk).await?;
            level.push(BuiltNode {
                first_key: chunk[0].0.clone(),
                cid,
                count: Some(chunk.len() as u64),
            });
        }
        Ok(level)
    }

    async fn build_internal_level(
        &self,
        level: &[BuiltNode],
    ) -> Result<Vec<BuiltNode>, BTreeError> {
        let chunk_count = level.len().div_ceil(self.max_keys);
        if self.update_child_concurrency > 1 && chunk_count >= 16 {
            let worker_count = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(self.update_child_concurrency)
                .min(chunk_count)
                .max(2);
            let chunks_per_worker = chunk_count.div_ceil(worker_count);
            let items_per_worker = chunks_per_worker * self.max_keys;
            let parts = std::thread::scope(|scope| {
                let handles = level
                    .chunks(items_per_worker)
                    .map(|slice| {
                        scope.spawn(move || {
                            let mut built = Vec::with_capacity(slice.len().div_ceil(self.max_keys));
                            let mut blobs = Vec::with_capacity(slice.len().div_ceil(self.max_keys));
                            let mut fallbacks: Vec<(usize, Vec<DirEntry>)> = Vec::new();
                            for chunk in slice.chunks(self.max_keys) {
                                if self.max_keys >= 2 && chunk.len() == 1 {
                                    built.push(chunk[0].clone());
                                } else {
                                    let entries = Self::internal_node_dir_entries(chunk);
                                    let first_key = chunk[0].first_key.clone();
                                    let count = chunk.iter().map(|child| child.count).sum();
                                    match self.tree.prepare_single_directory_node_owned(entries)? {
                                        Ok((cid, hash, blob)) => {
                                            blobs.push((hash, blob));
                                            built.push(BuiltNode {
                                                first_key,
                                                cid,
                                                count,
                                            });
                                        }
                                        Err(entries) => {
                                            let slot = built.len();
                                            built.push(BuiltNode {
                                                first_key,
                                                cid: Cid::public([0u8; 32]),
                                                count,
                                            });
                                            fallbacks.push((slot, entries));
                                        }
                                    }
                                }
                            }
                            Ok::<_, BTreeError>((built, blobs, fallbacks))
                        })
                    })
                    .collect::<Vec<_>>();
                let mut results = Vec::with_capacity(handles.len());
                for handle in handles {
                    results.push(
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
                    );
                }
                Ok::<_, BTreeError>(results)
            })?;
            let mut next_level = Vec::with_capacity(chunk_count);
            let mut all_blobs = Vec::with_capacity(chunk_count);
            for (mut built, blobs, fallbacks) in parts {
                for (slot, entries) in fallbacks {
                    built[slot].cid = self.tree.put_directory(entries).await?;
                }
                next_level.extend(built);
                all_blobs.extend(blobs);
            }
            if !all_blobs.is_empty() {
                self.store
                    .put_many(all_blobs)
                    .await
                    .map_err(|e| BTreeError::HashTree(HashTreeError::Store(e.to_string())))?;
            }
            return Ok(next_level);
        }

        let mut next_level = Vec::with_capacity(chunk_count);
        let mut blobs = Vec::with_capacity(chunk_count);
        for chunk in level.chunks(self.max_keys) {
            if self.max_keys >= 2 && chunk.len() == 1 {
                next_level.push(chunk[0].clone());
            } else {
                let entries = Self::internal_node_dir_entries(chunk);
                let first_key = chunk[0].first_key.clone();
                let count = chunk.iter().map(|child| child.count).sum();
                match self.tree.prepare_single_directory_node_owned(entries)? {
                    Ok((cid, hash, blob)) => {
                        blobs.push((hash, blob));
                        next_level.push(BuiltNode {
                            first_key,
                            cid,
                            count,
                        });
                    }
                    Err(entries) => {
                        let cid = self.tree.put_directory(entries).await?;
                        next_level.push(BuiltNode {
                            first_key,
                            cid,
                            count,
                        });
                    }
                }
            }
        }
        if !blobs.is_empty() {
            self.store
                .put_many(blobs)
                .await
                .map_err(|e| BTreeError::HashTree(HashTreeError::Store(e.to_string())))?;
        }
        Ok(next_level)
    }

    /// Apply a sorted batch of string insertions and deletions, reusing
    /// untouched subtrees. Repeated changes for one key use the last value;
    /// `None` deletes a key.
    pub async fn update<I>(&self, root: Option<&Cid>, changes: I) -> Result<Option<Cid>, BTreeError>
    where
        I: IntoIterator<Item = (String, Option<String>)>,
    {
        let changes = sort_and_dedup_last_wins(changes);
        if changes.is_empty() {
            return Ok(root.cloned());
        }

        let Some(root) = root else {
            return self
                .build(
                    changes
                        .into_iter()
                        .filter_map(|(key, value)| value.map(|value| (key, value))),
                )
                .await;
        };

        let nodes = self
            .update_string_node(root.clone(), &changes, true)
            .await?;
        self.finish_link_node_updates(nodes).await
    }

    fn update_string_node<'a>(
        &'a self,
        node: Cid,
        changes: &'a [(String, Option<String>)],
        parallel_children: bool,
    ) -> BTreeFuture<'a, Vec<BuiltNode>> {
        Box::pin(async move {
            let entries = sort_entries(self.tree.list_directory_required(&node).await?);
            if is_leaf_node(&entries) {
                return self.update_string_leaf(&node, entries, changes).await;
            }

            let mut work = Vec::with_capacity(entries.len());
            let mut original = Vec::with_capacity(entries.len());
            let mut change_start = 0usize;
            let mut iter = entries.into_iter().peekable();
            while let Some(entry) = iter.next() {
                let change_end = if change_start == changes.len() {
                    change_start
                } else if let Some(next) = iter.peek() {
                    let next_key = unescape_key_cow(&next.name);
                    change_start
                        + changes[change_start..]
                            .partition_point(|(key, _)| key.as_str() < next_key.as_ref())
                } else {
                    changes.len()
                };
                let cid = entry_cid(&entry);
                let count = stored_link_subtree_count(&entry);
                let built = BuiltNode {
                    first_key: unescape_key_owned(entry.name),
                    cid,
                    count,
                };
                original.push(built.clone());
                work.push((built, change_start, change_end));
                change_start = change_end;
            }

            let touched_children = work
                .iter()
                .filter(|(_, change_start, change_end)| change_start != change_end)
                .count();
            let children = if parallel_children
                && self.update_child_concurrency > 1
                && changes.len() >= PARALLEL_STRING_UPDATE_MIN_CHANGES
                && touched_children > 1
            {
                self.update_string_children_parallel(work, changes)?
            } else {
                let mut children = Vec::with_capacity(work.len());
                for (child, change_start, change_end) in work {
                    if change_start == change_end {
                        children.push(child);
                    } else {
                        children.extend(
                            self.update_string_node(
                                child.cid,
                                &changes[change_start..change_end],
                                parallel_children,
                            )
                            .await?,
                        );
                    }
                }
                children
            };

            if original.len() >= 2
                && original.len() <= self.max_keys
                && Self::children_unchanged(&original, &children)
            {
                let count = original.iter().map(|child| child.count).sum();
                return Ok(vec![BuiltNode {
                    first_key: original.into_iter().next().unwrap().first_key,
                    cid: node,
                    count,
                }]);
            }

            self.create_link_node_level(children).await
        })
    }

    fn update_string_children_parallel(
        &self,
        work: Vec<(BuiltNode, usize, usize)>,
        changes: &[(String, Option<String>)],
    ) -> Result<Vec<BuiltNode>, BTreeError> {
        // Store reads are intentionally synchronous behind the async trait on
        // local LMDB. Run independent immutable root branches on a small,
        // fixed number of scoped workers so the backend can issue real
        // parallel reads without multiplying memory at every tree depth.
        let worker_count = self.update_child_concurrency.min(work.len()).max(1);
        let work_per_worker = work.len().div_ceil(worker_count);
        std::thread::scope(|scope| {
            let handles = work
                .chunks(work_per_worker)
                .map(|work_chunk| {
                    scope.spawn(move || {
                        let mut children = Vec::new();
                        for (child, change_start, change_end) in work_chunk {
                            if change_start == change_end {
                                children.push(child.clone());
                            } else {
                                children.extend(futures::executor::block_on(
                                    self.update_string_node(
                                        child.cid.clone(),
                                        &changes[*change_start..*change_end],
                                        false,
                                    ),
                                )?);
                            }
                        }
                        Ok::<_, BTreeError>(children)
                    })
                })
                .collect::<Vec<_>>();
            let mut children = Vec::new();
            for handle in handles {
                children.extend(
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
                );
            }
            Ok(children)
        })
    }

    async fn verify_retained_blob(&self, entry: &TreeEntry) -> Result<(), BTreeError> {
        let cid = entry_cid(entry);
        if entry.size <= self.tree.chunk_size() as u64 {
            let exists = self
                .tree
                .get_store()
                .has(&cid.hash)
                .await
                .map_err(|err| HashTreeError::Store(err.to_string()))?;
            if !exists {
                return Err(HashTreeError::MissingChunk(hex::encode(cid.hash)).into());
            }
            return Ok(());
        }
        let _ = self
            .tree
            .get(&cid, None)
            .await?
            .ok_or_else(|| HashTreeError::MissingChunk(hex::encode(cid.hash)))?;
        Ok(())
    }

    async fn update_string_leaf(
        &self,
        node: &Cid,
        entries: Vec<TreeEntry>,
        changes: &[(String, Option<String>)],
    ) -> Result<Vec<BuiltNode>, BTreeError> {
        let mut final_entries: Vec<(String, DirEntry)> =
            Vec::with_capacity(entries.len() + changes.len());
        let mut existing = entries.into_iter().peekable();
        let mut change_idx = 0usize;
        let mut changed = false;

        while existing.peek().is_some() || change_idx < changes.len() {
            match (existing.peek(), changes.get(change_idx)) {
                (Some(entry), Some((change_key, change_value))) => {
                    if entry.link_type != LinkType::Blob {
                        let _ = existing.next();
                        changed = true;
                        continue;
                    }
                    let entry_key = unescape_key_cow(&entry.name);
                    match entry_key.as_ref().cmp(change_key.as_str()) {
                        Ordering::Less => {
                            let entry = existing.next().unwrap();
                            self.verify_retained_blob(&entry).await?;
                            let key = unescape_key(&entry.name);
                            final_entries.push((key, tree_entry_to_dir_entry(entry)));
                        }
                        Ordering::Equal => {
                            let entry = existing.next().unwrap();
                            match change_value {
                                Some(value) => {
                                    let (cid, size) = self.tree.put_file(value.as_bytes()).await?;
                                    if !cid_equals(&entry_cid(&entry), &cid) || entry.size != size {
                                        changed = true;
                                    }
                                    let dir_entry =
                                        DirEntry::from_cid(escape_key(change_key), &cid)
                                            .with_size(size)
                                            .with_link_type(LinkType::Blob);
                                    final_entries.push((change_key.clone(), dir_entry));
                                }
                                None => {
                                    changed = true;
                                }
                            }
                            change_idx += 1;
                        }
                        Ordering::Greater => {
                            if let Some(value) = change_value {
                                changed = true;
                                let (cid, size) = self.tree.put_file(value.as_bytes()).await?;
                                let dir_entry = DirEntry::from_cid(escape_key(change_key), &cid)
                                    .with_size(size)
                                    .with_link_type(LinkType::Blob);
                                final_entries.push((change_key.clone(), dir_entry));
                            }
                            change_idx += 1;
                        }
                    }
                }
                (Some(_), None) => {
                    let entry = existing.next().unwrap();
                    if entry.link_type != LinkType::Blob {
                        changed = true;
                        continue;
                    }
                    self.verify_retained_blob(&entry).await?;
                    let key = unescape_key(&entry.name);
                    final_entries.push((key, tree_entry_to_dir_entry(entry)));
                }
                (None, Some((change_key, change_value))) => {
                    if let Some(value) = change_value {
                        changed = true;
                        let (cid, size) = self.tree.put_file(value.as_bytes()).await?;
                        let dir_entry = DirEntry::from_cid(escape_key(change_key), &cid)
                            .with_size(size)
                            .with_link_type(LinkType::Blob);
                        final_entries.push((change_key.clone(), dir_entry));
                    }
                    change_idx += 1;
                }
                (None, None) => break,
            }
        }

        if final_entries.is_empty() {
            return Ok(Vec::new());
        }
        if !changed && final_entries.len() <= self.max_keys {
            let count = final_entries.len() as u64;
            let first_key = final_entries.into_iter().next().unwrap().0;
            return Ok(vec![BuiltNode {
                first_key,
                cid: node.clone(),
                count: Some(count),
            }]);
        }

        let ranges = balanced_chunk_ranges(final_entries.len(), self.max_keys);
        let mut nodes = Vec::with_capacity(ranges.len());
        let mut iter = final_entries.into_iter();
        for range in ranges {
            let chunk_len = range.end - range.start;
            let mut dir_entries = Vec::with_capacity(chunk_len);
            let mut first_key = None;
            for (key, dir_entry) in iter.by_ref().take(chunk_len) {
                if first_key.is_none() {
                    first_key = Some(key);
                }
                dir_entries.push(dir_entry);
            }
            let cid = self.tree.put_directory(dir_entries).await?;
            nodes.push(BuiltNode {
                first_key: first_key.expect("non-empty balanced range"),
                cid,
                count: Some(chunk_len as u64),
            });
        }
        Ok(nodes)
    }

    pub async fn build_links<I>(&self, items: I) -> Result<Option<Cid>, BTreeError>
    where
        I: IntoIterator<Item = (String, Cid)>,
    {
        let sorted = sort_and_dedup_last_wins(items);
        if sorted.is_empty() {
            return Ok(None);
        }

        let chunk_count = sorted.len().div_ceil(self.max_keys);
        let mut level = if self.update_child_concurrency > 1 && chunk_count >= 16 {
            let worker_count = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(self.update_child_concurrency)
                .min(chunk_count)
                .max(2);
            let chunks_per_worker = chunk_count.div_ceil(worker_count);
            let items_per_worker = chunks_per_worker * self.max_keys;
            let parts = std::thread::scope(|scope| {
                let handles = sorted
                    .chunks(items_per_worker)
                    .map(|slice| {
                        scope.spawn(move || {
                            let mut built = Vec::with_capacity(slice.len().div_ceil(self.max_keys));
                            let mut blobs = Vec::with_capacity(slice.len().div_ceil(self.max_keys));
                            let mut fallbacks: Vec<(usize, Vec<DirEntry>)> = Vec::new();
                            for chunk in slice.chunks(self.max_keys) {
                                let entries: Vec<DirEntry> = chunk
                                    .iter()
                                    .map(|(key, cid)| {
                                        DirEntry::from_cid(escape_key(key), cid)
                                            .with_link_type(LinkType::File)
                                    })
                                    .collect();
                                let first_key = chunk[0].0.clone();
                                let count = Some(chunk.len() as u64);
                                match self.tree.prepare_single_directory_node_owned(entries)? {
                                    Ok((cid, hash, blob)) => {
                                        blobs.push((hash, blob));
                                        built.push(BuiltNode {
                                            first_key,
                                            cid,
                                            count,
                                        });
                                    }
                                    Err(entries) => {
                                        let slot = built.len();
                                        built.push(BuiltNode {
                                            first_key,
                                            cid: Cid::public([0u8; 32]),
                                            count,
                                        });
                                        fallbacks.push((slot, entries));
                                    }
                                }
                            }
                            Ok::<_, BTreeError>((built, blobs, fallbacks))
                        })
                    })
                    .collect::<Vec<_>>();
                let mut results = Vec::with_capacity(handles.len());
                for handle in handles {
                    results.push(
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
                    );
                }
                Ok::<_, BTreeError>(results)
            })?;
            let mut level = Vec::with_capacity(chunk_count);
            let mut all_blobs = Vec::with_capacity(chunk_count);
            for (mut built, blobs, fallbacks) in parts {
                for (slot, entries) in fallbacks {
                    built[slot].cid = self.tree.put_directory(entries).await?;
                }
                level.extend(built);
                all_blobs.extend(blobs);
            }
            if !all_blobs.is_empty() {
                self.store
                    .put_many(all_blobs)
                    .await
                    .map_err(|e| BTreeError::HashTree(HashTreeError::Store(e.to_string())))?;
            }
            level
        } else {
            let mut level = Vec::with_capacity(chunk_count);
            let mut blobs = Vec::with_capacity(chunk_count);
            let mut iter = sorted.into_iter();
            loop {
                let mut entries = Vec::with_capacity(self.max_keys);
                let mut first_key = None;
                for (key, cid) in iter.by_ref().take(self.max_keys) {
                    if first_key.is_none() {
                        first_key = Some(key.clone());
                    }
                    entries.push(
                        DirEntry::from_cid(escape_key_owned(key), &cid)
                            .with_link_type(LinkType::File),
                    );
                }
                let Some(first_key) = first_key else {
                    break;
                };
                let count = entries.len() as u64;
                let cid = match self.tree.prepare_single_directory_node_owned(entries)? {
                    Ok((cid, hash, blob)) => {
                        blobs.push((hash, blob));
                        cid
                    }
                    Err(entries) => self.tree.put_directory(entries).await?,
                };
                level.push(BuiltNode {
                    first_key,
                    cid,
                    count: Some(count),
                });
            }
            if !blobs.is_empty() {
                self.store
                    .put_many(blobs)
                    .await
                    .map_err(|e| BTreeError::HashTree(HashTreeError::Store(e.to_string())))?;
            }
            level
        };

        while level.len() > 1 {
            level = self.build_internal_level(&level).await?;
        }

        Ok(level.pop().map(|node| node.cid))
    }

    /// Build a CID-link tree from entries already sorted by key.
    ///
    /// Unlike [`BTree::build_links`], this keeps only one leaf plus at most one
    /// node-sized frontier at each tree level in memory. Adjacent duplicate
    /// keys use the last value, matching the ordinary bulk builder. This is
    /// intended for disk-backed sorters whose output must not be collected into
    /// RAM again.
    pub async fn build_sorted_links<I>(&self, items: I) -> Result<Option<Cid>, BTreeError>
    where
        I: IntoIterator<Item = (String, Cid)>,
    {
        let mut builder = self.sorted_link_builder();
        for (key, cid) in items {
            builder.push(key, cid).await?;
        }
        builder.finish().await
    }

    pub fn sorted_link_builder(&self) -> BTreeLinkBulkBuilder<'_, S> {
        BTreeLinkBulkBuilder {
            index: self,
            levels: Vec::new(),
            leaf: Vec::with_capacity(self.max_keys),
            pending: None,
        }
    }
}

impl<S: Store> BTreeLinkBulkBuilder<'_, S> {
    pub async fn push(&mut self, key: String, cid: Cid) -> Result<(), BTreeError> {
        if let Some((previous_key, previous_cid)) = self.pending.as_mut() {
            match key.cmp(previous_key) {
                Ordering::Less => {
                    return Err(BTreeError::UnsortedInput {
                        previous: previous_key.clone(),
                        next: key,
                    });
                }
                Ordering::Equal => {
                    *previous_cid = cid;
                    return Ok(());
                }
                Ordering::Greater => self
                    .leaf
                    .push(self.pending.take().expect("pending sorted link")),
            }
        }
        self.pending = Some((key, cid));
        self.flush_full_leaf().await
    }

    pub async fn finish(mut self) -> Result<Option<Cid>, BTreeError> {
        if let Some(entry) = self.pending.take() {
            self.leaf.push(entry);
        }
        self.flush_leaf().await?;
        loop {
            let Some(lowest) = self.levels.iter().position(|level| !level.is_empty()) else {
                return Ok(None);
            };
            let highest = self
                .levels
                .iter()
                .rposition(|level| !level.is_empty())
                .expect("a lowest non-empty bulk-builder level exists");
            if lowest == highest && self.levels[lowest].len() == 1 {
                return Ok(self.levels[lowest].pop().map(|node| node.cid));
            }
            if self.index.max_keys >= 2 && self.levels[lowest].len() == 1 {
                let single = self.levels[lowest].pop().expect("single node");
                self.push_node(lowest + 1, single).await?;
                continue;
            }
            let parent = self.build_parent(&self.levels[lowest]).await?;
            self.levels[lowest].clear();
            self.push_node(lowest + 1, parent).await?;
        }
    }

    async fn flush_full_leaf(&mut self) -> Result<(), BTreeError> {
        if self.leaf.len() == self.index.max_keys {
            self.flush_leaf().await?;
        }
        Ok(())
    }

    async fn flush_leaf(&mut self) -> Result<(), BTreeError> {
        if self.leaf.is_empty() {
            return Ok(());
        }
        let count = self.leaf.len() as u64;
        let first_key = self.leaf[0].0.clone();
        let entries: Vec<DirEntry> = self
            .leaf
            .drain(..)
            .map(|(key, cid)| {
                DirEntry::from_cid(escape_key_owned(key), &cid).with_link_type(LinkType::File)
            })
            .collect();
        let cid = self.index.tree.put_directory(entries).await?;
        let node = BuiltNode {
            first_key,
            cid,
            count: Some(count),
        };
        self.push_node(0, node).await?;
        Ok(())
    }

    async fn push_node(
        &mut self,
        mut level_index: usize,
        mut node: BuiltNode,
    ) -> Result<(), BTreeError> {
        loop {
            if self.levels.len() <= level_index {
                self.levels.push(Vec::with_capacity(self.index.max_keys));
            }
            self.levels[level_index].push(node);
            if self.levels[level_index].len() < self.index.max_keys {
                return Ok(());
            }
            node = self.build_parent(&self.levels[level_index]).await?;
            self.levels[level_index].clear();
            level_index += 1;
        }
    }

    async fn build_parent(&self, children: &[BuiltNode]) -> Result<BuiltNode, BTreeError> {
        let cid = self.index.create_internal_node(children).await?;
        Ok(BuiltNode {
            first_key: children[0].first_key.clone(),
            cid,
            count: children.iter().map(|child| child.count).sum(),
        })
    }
}

impl<S: Store> BTree<S> {
    /// Apply a sorted batch of link insertions and deletions, reusing untouched
    /// subtrees. Repeated changes for one key use the last value; `None` deletes
    /// a key.
    pub async fn update_links<I>(
        &self,
        root: Option<&Cid>,
        changes: I,
    ) -> Result<Option<Cid>, BTreeError>
    where
        I: IntoIterator<Item = (String, Option<Cid>)>,
    {
        Ok(self.update_links_with_superseded(root, changes).await?.root)
    }

    /// Apply a sorted batch of link changes and report the old copy-on-write
    /// B-tree nodes made unreachable by the resulting root.
    pub async fn update_links_with_superseded<I>(
        &self,
        root: Option<&Cid>,
        changes: I,
    ) -> Result<BTreeLinkUpdate, BTreeError>
    where
        I: IntoIterator<Item = (String, Option<Cid>)>,
    {
        let changes = sort_and_dedup_last_wins(changes);
        if changes.is_empty() {
            return Ok(BTreeLinkUpdate {
                root: root.cloned(),
                superseded_nodes: Vec::new(),
            });
        }

        let Some(root) = root else {
            let root = self
                .build_links(
                    changes
                        .into_iter()
                        .filter_map(|(key, cid)| cid.map(|cid| (key, cid))),
                )
                .await?;
            return Ok(BTreeLinkUpdate {
                root,
                superseded_nodes: Vec::new(),
            });
        };

        let update = self.update_link_node(root.clone(), &changes, true).await?;
        let new_root = self.finish_link_node_updates(update.nodes).await?;
        Ok(BTreeLinkUpdate {
            root: new_root,
            superseded_nodes: update.superseded_nodes,
        })
    }

    fn update_link_node<'a>(
        &'a self,
        node: Cid,
        changes: &'a [(String, Option<Cid>)],
        parallel_children: bool,
    ) -> BTreeFuture<'a, LinkNodeUpdate> {
        Box::pin(async move {
            let entries = sort_entries(self.tree.list_directory_required(&node).await?);
            let mut update = if is_leaf_node(&entries) {
                LinkNodeUpdate {
                    nodes: self.update_link_leaf(&node, entries, changes).await?,
                    superseded_nodes: Vec::new(),
                }
            } else {
                let work = Self::link_child_work(entries, changes);
                let original: Vec<BuiltNode> =
                    work.iter().map(|(child, _, _)| child.clone()).collect();

                let touched_children = work
                    .iter()
                    .filter(|(_, change_start, change_end)| change_start != change_end)
                    .count();
                let children_update = if parallel_children
                    && self.update_child_concurrency > 1
                    && changes.len() >= PARALLEL_UPDATE_MIN_CHANGES
                    && touched_children > 1
                {
                    self.update_link_children_parallel(work, changes).await?
                } else {
                    let mut update = LinkNodeUpdate::default();
                    update.nodes.reserve(work.len());
                    for (child, change_start, change_end) in work {
                        if change_start == change_end {
                            update.nodes.push(child);
                        } else {
                            let child_update = self
                                .update_link_node(
                                    child.cid,
                                    &changes[change_start..change_end],
                                    parallel_children,
                                )
                                .await?;
                            update.nodes.extend(child_update.nodes);
                            update
                                .superseded_nodes
                                .extend(child_update.superseded_nodes);
                        }
                    }
                    update
                };

                let nodes = if original.len() >= 2
                    && original.len() <= self.max_keys
                    && Self::children_unchanged(&original, &children_update.nodes)
                {
                    let count = original.iter().map(|child| child.count).sum();
                    vec![BuiltNode {
                        first_key: original.into_iter().next().unwrap().first_key,
                        cid: node.clone(),
                        count,
                    }]
                } else {
                    self.create_link_node_level(children_update.nodes).await?
                };

                LinkNodeUpdate {
                    nodes,
                    superseded_nodes: children_update.superseded_nodes,
                }
            };

            Self::record_replaced_link_node(node, &mut update);
            Ok(update)
        })
    }

    pub(crate) fn prepare_update_link_leaf(
        &self,
        node: &Cid,
        entries: Vec<TreeEntry>,
        changes: &[(String, Option<Cid>)],
    ) -> Result<
        (
            Vec<BuiltNode>,
            Vec<(Hash, Vec<u8>)>,
            Vec<(usize, Vec<DirEntry>)>,
        ),
        BTreeError,
    > {
        let mut final_entries = Vec::with_capacity(entries.len() + changes.len());
        let mut existing = entries.into_iter().peekable();
        let mut change_idx = 0usize;
        let mut changed = false;
        while existing.peek().is_some() || change_idx < changes.len() {
            match (existing.peek(), changes.get(change_idx)) {
                (Some(entry), Some((change_key, change_cid))) => {
                    let entry_key = unescape_key_cow(&entry.name);
                    match entry_key.as_ref().cmp(change_key.as_str()) {
                        Ordering::Less => {
                            let entry = existing.next().unwrap();
                            if entry.link_type != LinkType::File {
                                changed = true;
                            }
                            let cid = entry_cid(&entry);
                            let key = unescape_key_owned(entry.name);
                            final_entries.push((key, cid));
                        }
                        Ordering::Equal => {
                            let entry = existing.next().unwrap();
                            if entry.link_type != LinkType::File {
                                changed = true;
                            }
                            if let Some(cid) = change_cid {
                                if !cid_equals(&entry_cid(&entry), cid) {
                                    changed = true;
                                }
                                final_entries.push((change_key.clone(), cid.clone()));
                            } else {
                                changed = true;
                            }
                            change_idx += 1;
                        }
                        Ordering::Greater => {
                            if let Some(cid) = change_cid {
                                changed = true;
                                final_entries.push((change_key.clone(), cid.clone()));
                            }
                            change_idx += 1;
                        }
                    }
                }
                (Some(_), None) => {
                    let entry = existing.next().unwrap();
                    if entry.link_type != LinkType::File {
                        changed = true;
                    }
                    let cid = entry_cid(&entry);
                    let key = unescape_key_owned(entry.name);
                    final_entries.push((key, cid));
                }
                (None, Some((change_key, change_cid))) => {
                    if let Some(cid) = change_cid {
                        changed = true;
                        final_entries.push((change_key.clone(), cid.clone()));
                    }
                    change_idx += 1;
                }
                (None, None) => break,
            }
        }

        if final_entries.is_empty() {
            return Ok((Vec::new(), Vec::new(), Vec::new()));
        }
        if !changed && final_entries.len() <= self.max_keys {
            let count = final_entries.len() as u64;
            let first_key = final_entries.into_iter().next().unwrap().0;
            return Ok((
                vec![BuiltNode {
                    first_key,
                    cid: node.clone(),
                    count: Some(count),
                }],
                Vec::new(),
                Vec::new(),
            ));
        }

        let ranges = balanced_chunk_ranges(final_entries.len(), self.max_keys);
        let mut nodes = Vec::with_capacity(ranges.len());
        let mut blobs = Vec::with_capacity(ranges.len());
        let mut fallbacks = Vec::new();
        let mut iter = final_entries.into_iter();
        for range in ranges {
            let chunk_len = range.end - range.start;
            let mut dir_entries = Vec::with_capacity(chunk_len);
            let mut first_key = None;
            for (key, cid) in iter.by_ref().take(chunk_len) {
                if first_key.is_none() {
                    first_key = Some(key.clone());
                }
                dir_entries.push(
                    DirEntry::from_cid(escape_key_owned(key), &cid).with_link_type(LinkType::File),
                );
            }
            let first_key = first_key.expect("non-empty balanced range");
            match self.tree.prepare_single_directory_node_owned(dir_entries)? {
                Ok((cid, hash, blob)) => {
                    blobs.push((hash, blob));
                    nodes.push(BuiltNode {
                        first_key,
                        cid,
                        count: Some(chunk_len as u64),
                    });
                }
                Err(dir_entries) => {
                    let slot = nodes.len();
                    nodes.push(BuiltNode {
                        first_key,
                        cid: Cid::public([0u8; 32]),
                        count: Some(chunk_len as u64),
                    });
                    fallbacks.push((slot, dir_entries));
                }
            }
        }
        Ok((nodes, blobs, fallbacks))
    }

    async fn update_link_leaf(
        &self,
        node: &Cid,
        entries: Vec<TreeEntry>,
        changes: &[(String, Option<Cid>)],
    ) -> Result<Vec<BuiltNode>, BTreeError> {
        let (mut nodes, blobs, fallbacks) =
            self.prepare_update_link_leaf(node, entries, changes)?;
        for (slot, dir_entries) in fallbacks {
            nodes[slot].cid = self.tree.put_directory(dir_entries).await?;
        }
        if !blobs.is_empty() {
            self.store
                .put_many(blobs)
                .await
                .map_err(|e| BTreeError::HashTree(HashTreeError::Store(e.to_string())))?;
        }
        Ok(nodes)
    }

    pub(crate) fn prepare_link_node_level(
        &self,
        children: Vec<BuiltNode>,
    ) -> Result<
        (
            Vec<BuiltNode>,
            Vec<(Hash, Vec<u8>)>,
            Vec<(usize, Vec<DirEntry>)>,
        ),
        BTreeError,
    > {
        if self.max_keys >= 2 && children.len() <= 1 {
            return Ok((children, Vec::new(), Vec::new()));
        }
        let ranges = balanced_chunk_ranges(children.len(), self.max_keys);
        let mut nodes = Vec::with_capacity(ranges.len());
        let mut blobs = Vec::with_capacity(ranges.len());
        let mut fallbacks = Vec::new();
        for range in ranges {
            let chunk = &children[range];
            if self.max_keys >= 2 && chunk.len() == 1 {
                nodes.push(chunk[0].clone());
            } else {
                let dir_entries = Self::internal_node_dir_entries(chunk);
                let first_key = chunk[0].first_key.clone();
                let count = chunk.iter().map(|child| child.count).sum();
                match self.tree.prepare_single_directory_node_owned(dir_entries)? {
                    Ok((cid, hash, blob)) => {
                        blobs.push((hash, blob));
                        nodes.push(BuiltNode {
                            first_key,
                            cid,
                            count,
                        });
                    }
                    Err(dir_entries) => {
                        let slot = nodes.len();
                        nodes.push(BuiltNode {
                            first_key,
                            cid: Cid::public([0u8; 32]),
                            count,
                        });
                        fallbacks.push((slot, dir_entries));
                    }
                }
            }
        }
        Ok((nodes, blobs, fallbacks))
    }

    async fn create_link_node_level(
        &self,
        children: Vec<BuiltNode>,
    ) -> Result<Vec<BuiltNode>, BTreeError> {
        let (mut nodes, blobs, fallbacks) = self.prepare_link_node_level(children)?;
        for (slot, dir_entries) in fallbacks {
            nodes[slot].cid = self.tree.put_directory(dir_entries).await?;
        }
        if !blobs.is_empty() {
            self.store
                .put_many(blobs)
                .await
                .map_err(|e| BTreeError::HashTree(HashTreeError::Store(e.to_string())))?;
        }
        Ok(nodes)
    }

    async fn finish_link_node_updates(
        &self,
        mut nodes: Vec<BuiltNode>,
    ) -> Result<Option<Cid>, BTreeError> {
        while nodes.len() > 1 {
            nodes = self.create_link_node_level(nodes).await?;
        }
        Ok(nodes.pop().map(|node| node.cid))
    }

    async fn finish_insert(&self, root: &Cid, result: InsertResult) -> Result<Cid, BTreeError> {
        if result.unchanged {
            return Ok(root.clone());
        }
        if let Some(split) = result.split {
            return self
                .create_internal_root(
                    &split.left_first_key,
                    &split.left,
                    split.left_count,
                    &split.right_first_key,
                    &split.right,
                    split.right_count,
                )
                .await;
        }
        Ok(result.cid)
    }

    fn insert_recursive<'a>(
        &'a self,
        node: Cid,
        key: &'a str,
        value: InsertValue<'a>,
        check_unchanged: bool,
    ) -> BTreeFuture<'a, InsertResult> {
        Box::pin(async move {
            let entries = self.tree.list_directory_required(&node).await?;
            if is_leaf_node(&entries) {
                return self
                    .insert_into_leaf(node, entries, key, value, check_unchanged)
                    .await;
            }
            self.insert_into_internal(node, entries, key, value, check_unchanged)
                .await
        })
    }

    fn insert_into_leaf<'a>(
        &'a self,
        node: Cid,
        mut entries: Vec<TreeEntry>,
        key: &'a str,
        value: InsertValue<'a>,
        check_unchanged: bool,
    ) -> BTreeFuture<'a, InsertResult> {
        Box::pin(async move {
            let escaped_key = escape_key_cow(key);
            let existing_pos = entries
                .iter()
                .position(|entry| entry.name == escaped_key.as_ref());

            if check_unchanged {
                if let Some(pos) = existing_pos {
                    let existing = &entries[pos];
                    match value {
                        InsertValue::Link(target_cid) => {
                            if existing.link_type == LinkType::File
                                && cid_equals(&entry_cid(existing), target_cid)
                            {
                                return Ok(InsertResult::unchanged(node));
                            }
                        }
                        InsertValue::String(val) => {
                            if existing.link_type == LinkType::Blob {
                                let cid = entry_cid(existing);
                                if let Some(data) = self.tree.get(&cid, None).await? {
                                    if data == val.as_bytes() {
                                        return Ok(InsertResult::unchanged(node));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let (entry_cid_val, size, link_type) = match value {
                InsertValue::String(value) => {
                    let (cid, size) = self.tree.put_file(value.as_bytes()).await?;
                    (cid, size, LinkType::Blob)
                }
                InsertValue::Link(cid) => (cid.clone(), 0, LinkType::File),
            };

            let new_entry = TreeEntry {
                name: escaped_key.into_owned(),
                hash: entry_cid_val.hash,
                size,
                link_type,
                key: entry_cid_val.key,
                meta: None,
            };
            if let Some(pos) = existing_pos {
                entries[pos] = new_entry;
            } else {
                entries.push(new_entry);
            }

            if entries.len() > self.max_keys {
                let split = self.split_leaf(entries).await?;
                return Ok(InsertResult {
                    cid: node,
                    count: split.left_count + split.right_count,
                    split: Some(split),
                    unchanged: false,
                });
            }

            let count = count_link_entries(&entries);
            let new_node = self.create_node_from_entries_owned(entries).await?;
            Ok(InsertResult {
                cid: new_node,
                count,
                split: None,
                unchanged: false,
            })
        })
    }

    fn insert_into_internal<'a>(
        &'a self,
        node: Cid,
        mut entries: Vec<TreeEntry>,
        key: &'a str,
        value: InsertValue<'a>,
        check_unchanged: bool,
    ) -> BTreeFuture<'a, InsertResult> {
        Box::pin(async move {
            let child_idx = find_child_index(&entries, key);
            let child_cid = entry_cid(&entries[child_idx]);
            let result = self
                .insert_recursive(child_cid, key, value, check_unchanged)
                .await?;
            if result.unchanged {
                return Ok(InsertResult::unchanged(node));
            }

            if let Some(split) = result.split {
                let left_name = escape_key(&split.left_first_key);
                let right_name = escape_key(&split.right_first_key);
                entries.swap_remove(child_idx);
                entries
                    .retain(|existing| existing.name != left_name && existing.name != right_name);
                entries.push(TreeEntry {
                    name: left_name,
                    hash: split.left.hash,
                    size: split.left_count,
                    link_type: LinkType::Dir,
                    key: split.left.key,
                    meta: None,
                });
                entries.push(TreeEntry {
                    name: right_name,
                    hash: split.right.hash,
                    size: split.right_count,
                    link_type: LinkType::Dir,
                    key: split.right.key,
                    meta: None,
                });
            } else {
                if self.max_keys >= 2 && entries.len() == 1 {
                    return Ok(InsertResult {
                        cid: result.cid,
                        count: result.count,
                        split: None,
                        unchanged: false,
                    });
                }
                let child = &mut entries[child_idx];
                child.hash = result.cid.hash;
                child.key = result.cid.key;
                child.size = result.count;
                child.link_type = LinkType::Dir;
                child.meta = None;
            }

            if entries.len() > self.max_keys {
                let split = self.split_internal(entries).await?;
                return Ok(InsertResult {
                    cid: node,
                    count: split.left_count + split.right_count,
                    split: Some(split),
                    unchanged: false,
                });
            }

            let count = count_link_entries_or_subtrees(self, &entries, true).await?;
            let new_node = self.create_node_from_entries_owned(entries).await?;
            Ok(InsertResult {
                cid: new_node,
                count,
                split: None,
                unchanged: false,
            })
        })
    }

    async fn split_leaf(&self, entries: Vec<TreeEntry>) -> Result<SplitResult, BTreeError> {
        let sorted = sort_entries(entries);
        let mid = sorted.len() / 2;
        let left_entries = &sorted[..mid];
        let right_entries = &sorted[mid..];

        let left = self.create_node_from_entries(left_entries).await?;
        let right = self.create_node_from_entries(right_entries).await?;

        Ok(SplitResult {
            left,
            right,
            left_first_key: unescape_key(&left_entries[0].name),
            right_first_key: unescape_key(&right_entries[0].name),
            left_count: count_link_entries(left_entries),
            right_count: count_link_entries(right_entries),
        })
    }

    async fn split_internal(&self, entries: Vec<TreeEntry>) -> Result<SplitResult, BTreeError> {
        let sorted = sort_entries(entries);
        let mid = sorted.len() / 2;
        let left_entries = &sorted[..mid];
        let right_entries = &sorted[mid..];

        let left = self.create_node_from_entries(left_entries).await?;
        let right = self.create_node_from_entries(right_entries).await?;

        Ok(SplitResult {
            left,
            right,
            left_first_key: unescape_key(&left_entries[0].name),
            right_first_key: unescape_key(&right_entries[0].name),
            left_count: count_link_entries_or_subtrees(self, left_entries, true).await?,
            right_count: count_link_entries_or_subtrees(self, right_entries, true).await?,
        })
    }

    async fn create_leaf(&self, items: &[(String, String)]) -> Result<Cid, BTreeError> {
        let mut entries = Vec::with_capacity(items.len());
        for (key, value) in items {
            let (cid, size) = self.tree.put_file(value.as_bytes()).await?;
            entries.push(
                DirEntry::from_cid(escape_key(key), &cid)
                    .with_size(size)
                    .with_link_type(LinkType::Blob),
            );
        }
        Ok(self.tree.put_directory(entries).await?)
    }

    async fn create_leaf_with_links(&self, items: &[(String, Cid)]) -> Result<Cid, BTreeError> {
        let entries: Vec<DirEntry> = items
            .iter()
            .map(|(key, cid)| {
                DirEntry::from_cid(escape_key(key), cid).with_link_type(LinkType::File)
            })
            .collect();
        Ok(self.tree.put_directory(entries).await?)
    }

    fn internal_node_dir_entries(children: &[BuiltNode]) -> Vec<DirEntry> {
        children
            .iter()
            .map(|child| {
                DirEntry::from_cid(escape_key(&child.first_key), &child.cid)
                    .with_size(child.count.unwrap_or(0))
                    .with_link_type(LinkType::Dir)
            })
            .collect()
    }

    async fn create_internal_node(&self, children: &[BuiltNode]) -> Result<Cid, BTreeError> {
        let entries = Self::internal_node_dir_entries(children);
        Ok(self.tree.put_directory(entries).await?)
    }

    async fn create_internal_root(
        &self,
        left_key: &str,
        left: &Cid,
        left_count: u64,
        right_key: &str,
        right: &Cid,
        right_count: u64,
    ) -> Result<Cid, BTreeError> {
        let entries = vec![
            DirEntry::from_cid(escape_key(left_key), left)
                .with_size(left_count)
                .with_link_type(LinkType::Dir),
            DirEntry::from_cid(escape_key(right_key), right)
                .with_size(right_count)
                .with_link_type(LinkType::Dir),
        ];
        Ok(self.tree.put_directory(entries).await?)
    }

    async fn create_node_from_entries(&self, entries: &[TreeEntry]) -> Result<Cid, BTreeError> {
        let dir_entries = entries
            .iter()
            .cloned()
            .map(tree_entry_to_dir_entry)
            .collect::<Vec<_>>();
        Ok(self.tree.put_directory(dir_entries).await?)
    }

    async fn create_node_from_entries_owned(
        &self,
        entries: Vec<TreeEntry>,
    ) -> Result<Cid, BTreeError> {
        let dir_entries = entries
            .into_iter()
            .map(tree_entry_to_dir_entry)
            .collect::<Vec<_>>();
        Ok(self.tree.put_directory(dir_entries).await?)
    }

    fn delete_recursive<'a>(&'a self, root: Cid, key: &'a str) -> BTreeFuture<'a, DeleteResult> {
        Box::pin(async move {
            let mut entries = self.tree.list_directory_required(&root).await?;
            if is_leaf_node(&entries) {
                let escaped = escape_key_cow(key);
                let Some(pos) = entries
                    .iter()
                    .position(|entry| entry.name == escaped.as_ref())
                else {
                    return Ok(DeleteResult::unchanged(root));
                };

                entries.swap_remove(pos);
                if entries.is_empty() {
                    return Ok(DeleteResult {
                        cid: None,
                        count: Some(0),
                        unchanged: false,
                    });
                }
                let count = count_link_entries(&entries);
                let new_root = self.create_node_from_entries_owned(entries).await?;
                return Ok(DeleteResult {
                    cid: Some(new_root),
                    count: Some(count),
                    unchanged: false,
                });
            }

            let child_idx = find_child_index(&entries, key);
            let child_cid = entry_cid(&entries[child_idx]);
            let child_result = self.delete_recursive(child_cid.clone(), key).await?;
            if child_result.unchanged {
                return Ok(DeleteResult::unchanged(root));
            }

            let Some(new_child) = child_result.cid else {
                entries.swap_remove(child_idx);
                if entries.is_empty() {
                    return Ok(DeleteResult {
                        cid: None,
                        count: Some(0),
                        unchanged: false,
                    });
                }
                if entries.len() == 1 && entries[0].link_type == LinkType::Dir {
                    return Ok(DeleteResult {
                        cid: Some(entry_cid(&entries[0])),
                        count: stored_link_subtree_count(&entries[0]),
                        unchanged: false,
                    });
                }
                let count = entries
                    .iter()
                    .map(stored_link_subtree_count)
                    .sum::<Option<u64>>();
                let new_root = self.create_node_from_entries_owned(entries).await?;
                return Ok(DeleteResult {
                    cid: Some(new_root),
                    count,
                    unchanged: false,
                });
            };

            if cid_equals(&new_child, &child_cid) {
                if self.max_keys >= 2 && entries.len() == 1 && entries[0].link_type == LinkType::Dir
                {
                    return Ok(DeleteResult {
                        cid: Some(new_child),
                        count: child_result
                            .count
                            .or_else(|| stored_link_subtree_count(&entries[0])),
                        unchanged: false,
                    });
                }
                return Ok(DeleteResult::unchanged(root));
            }

            let child_count = match child_result.count {
                Some(count) => count,
                None => {
                    count_link_entries_or_subtrees(
                        self,
                        &self.tree.list_directory_required(&new_child).await?,
                        true,
                    )
                    .await?
                }
            };
            if self.max_keys >= 2 && entries.len() == 1 {
                return Ok(DeleteResult {
                    cid: Some(new_child),
                    count: Some(child_count),
                    unchanged: false,
                });
            }
            let child = &mut entries[child_idx];
            child.hash = new_child.hash;
            child.key = new_child.key;
            child.size = child_count;
            child.link_type = LinkType::Dir;
            child.meta = None;

            let count = entries
                .iter()
                .map(stored_link_subtree_count)
                .sum::<Option<u64>>();
            let updated = self.create_node_from_entries_owned(entries).await?;
            Ok(DeleteResult {
                cid: Some(updated),
                count,
                unchanged: false,
            })
        })
    }

    fn traverse_in_order<'a>(
        &'a self,
        node: Cid,
        out: &'a mut Vec<(String, String)>,
    ) -> BTreeFuture<'a, ()> {
        Box::pin(async move {
            let entries = self.tree.list_directory(&node).await?;
            let sorted = sort_entries(entries);

            if is_leaf_node(&sorted) {
                for entry in sorted {
                    if entry.link_type != LinkType::Blob {
                        continue;
                    }
                    let cid = entry_cid(&entry);
                    if let Some(data) = self.tree.get(&cid, None).await? {
                        out.push((unescape_key_owned(entry.name), String::from_utf8(data)?));
                    }
                }
                return Ok(());
            }

            for child in sorted {
                self.traverse_in_order(entry_cid(&child), out).await?;
            }
            Ok(())
        })
    }

    fn traverse_links_in_order<'a>(
        &'a self,
        node: Cid,
        out: &'a mut Vec<(String, Cid)>,
    ) -> BTreeFuture<'a, ()> {
        Box::pin(async move {
            let entries = self.tree.list_directory(&node).await?;
            let sorted = sort_entries(entries);

            if is_leaf_node(&sorted) {
                for entry in sorted {
                    if entry.link_type == LinkType::File {
                        let cid = entry_cid(&entry);
                        out.push((unescape_key_owned(entry.name), cid));
                    }
                }
                return Ok(());
            }

            for child in sorted {
                self.traverse_links_in_order(entry_cid(&child), out).await?;
            }
            Ok(())
        })
    }

    fn range_traverse<'a>(
        &'a self,
        node: Cid,
        start: Option<&'a str>,
        end: Option<&'a str>,
        limit: Option<usize>,
        out: &'a mut Vec<(String, String)>,
    ) -> BTreeFuture<'a, ()> {
        Box::pin(async move {
            if limit.is_some_and(|limit| out.len() >= limit) {
                return Ok(());
            }
            let entries = self.tree.list_directory(&node).await?;
            let sorted = sort_entries(entries);

            if is_leaf_node(&sorted) {
                let first_idx = start.map_or(0, |start| {
                    sorted.partition_point(|entry| unescape_key_cow(&entry.name).as_ref() < start)
                });
                for entry in sorted.into_iter().skip(first_idx) {
                    if entry.link_type != LinkType::Blob {
                        continue;
                    }
                    if end.is_some_and(|end| unescape_key_cow(&entry.name).as_ref() >= end) {
                        return Ok(());
                    }

                    let cid = entry_cid(&entry);
                    if let Some(data) = self.tree.get(&cid, None).await? {
                        out.push((unescape_key_owned(entry.name), String::from_utf8(data)?));
                        if limit.is_some_and(|limit| out.len() >= limit) {
                            return Ok(());
                        }
                    }
                }
                return Ok(());
            }

            let first_child = range_first_child_index(&sorted, start);
            for child in &sorted[first_child..] {
                if end.is_some_and(|end| unescape_key_cow(&child.name).as_ref() >= end) {
                    return Ok(());
                }

                self.range_traverse(entry_cid(child), start, end, limit, out)
                    .await?;
                if limit.is_some_and(|limit| out.len() >= limit) {
                    return Ok(());
                }
            }

            Ok(())
        })
    }

    fn range_link_traverse<'a>(
        &'a self,
        node: Cid,
        start: Option<&'a str>,
        end: Option<&'a str>,
        out: &'a mut Vec<(String, Cid)>,
    ) -> BTreeFuture<'a, ()> {
        Box::pin(async move {
            let entries = self.tree.list_directory(&node).await?;
            let sorted = sort_entries(entries);

            if is_leaf_node(&sorted) {
                let first_idx = start.map_or(0, |start| {
                    sorted.partition_point(|entry| unescape_key_cow(&entry.name).as_ref() < start)
                });
                for entry in sorted.into_iter().skip(first_idx) {
                    if entry.link_type != LinkType::File {
                        continue;
                    }
                    if end.is_some_and(|end| unescape_key_cow(&entry.name).as_ref() >= end) {
                        return Ok(());
                    }
                    let cid = entry_cid(&entry);
                    out.push((unescape_key_owned(entry.name), cid));
                }
                return Ok(());
            }

            let first_child = range_first_child_index(&sorted, start);
            for child in &sorted[first_child..] {
                if end.is_some_and(|end| unescape_key_cow(&child.name).as_ref() >= end) {
                    return Ok(());
                }

                self.range_link_traverse(entry_cid(child), start, end, out)
                    .await?;
            }

            Ok(())
        })
    }

    fn range_link_traverse_limited<'a>(
        &'a self,
        node: Cid,
        start: Option<&'a str>,
        end: Option<&'a str>,
        limit: usize,
        required: bool,
        out: &'a mut Vec<(String, Cid)>,
    ) -> BTreeFuture<'a, ()> {
        Box::pin(async move {
            if out.len() >= limit {
                return Ok(());
            }
            let entries = if required {
                self.tree.list_directory_required(&node).await?
            } else {
                self.tree.list_directory(&node).await?
            };
            let sorted = sort_entries(entries);
            if required {
                validate_required_link_node(&sorted)?;
            }

            if is_leaf_node(&sorted) {
                let first_idx = start.map_or(0, |start| {
                    sorted.partition_point(|entry| unescape_key_cow(&entry.name).as_ref() < start)
                });
                for entry in sorted.into_iter().skip(first_idx) {
                    if entry.link_type != LinkType::File {
                        continue;
                    }
                    if end.is_some_and(|end| unescape_key_cow(&entry.name).as_ref() >= end) {
                        return Ok(());
                    }
                    let cid = entry_cid(&entry);
                    out.push((unescape_key_owned(entry.name), cid));
                    if out.len() >= limit {
                        return Ok(());
                    }
                }
                return Ok(());
            }

            let first_child = range_first_child_index(&sorted, start);
            for child in &sorted[first_child..] {
                if end.is_some_and(|end| unescape_key_cow(&child.name).as_ref() >= end) {
                    return Ok(());
                }

                self.range_link_traverse_limited(
                    entry_cid(child),
                    start,
                    end,
                    limit,
                    required,
                    out,
                )
                .await?;
                if out.len() >= limit {
                    return Ok(());
                }
            }

            Ok(())
        })
    }

    fn count_links_recursive<'a>(&'a self, node: Cid, required: bool) -> BTreeFuture<'a, u64> {
        Box::pin(async move {
            let entries = if required {
                self.tree.list_directory_required(&node).await?
            } else {
                self.tree.list_directory(&node).await?
            };
            count_link_entries_or_subtrees(self, &entries, required).await
        })
    }

    fn validate_link_tree_recursive<'a>(
        &'a self,
        node: Cid,
    ) -> BTreeFuture<'a, BTreeLinkValidation> {
        Box::pin(async move {
            let entries = sort_entries(self.tree.list_directory(&node).await?);
            if entries.is_empty() {
                return Err(BTreeError::InvalidLinkTree(format!(
                    "node {} is empty",
                    hex::encode(node.hash)
                )));
            }

            for pair in entries.windows(2) {
                let left = unescape_key_cow(&pair[0].name);
                let right = unescape_key_cow(&pair[1].name);
                if left.as_ref() >= right.as_ref() {
                    return Err(BTreeError::InvalidLinkTree(format!(
                        "node {} keys are not strictly ordered: `{left}` then `{right}`",
                        hex::encode(node.hash)
                    )));
                }
            }

            let all_directories = entries.iter().all(|entry| entry.link_type == LinkType::Dir);
            let all_links = entries
                .iter()
                .all(|entry| entry.link_type == LinkType::File);
            if !all_directories && !all_links {
                return Err(BTreeError::InvalidLinkTree(format!(
                    "node {} mixes internal and leaf link types",
                    hex::encode(node.hash)
                )));
            }

            if all_links {
                let first = entries.first().expect("non-empty leaf");
                let last = entries.last().expect("non-empty leaf");
                return Ok(BTreeLinkValidation {
                    nodes: 1,
                    links: entries.len() as u64,
                    first: Some((unescape_key(&first.name), entry_cid(first))),
                    last: Some((unescape_key(&last.name), entry_cid(last))),
                });
            }

            let mut report = BTreeLinkValidation {
                nodes: 1,
                ..BTreeLinkValidation::default()
            };
            for entry in entries {
                let separator = unescape_key(&entry.name);
                let child = self.validate_link_tree_recursive(entry_cid(&entry)).await?;
                let child_first = child.first.as_ref().ok_or_else(|| {
                    BTreeError::InvalidLinkTree(format!(
                        "internal child `{separator}` has no first leaf"
                    ))
                })?;
                if child_first.0 != separator {
                    return Err(BTreeError::InvalidLinkTree(format!(
                        "routing separator `{separator}` does not match child first key `{}`",
                        child_first.0
                    )));
                }
                if entry.size != child.links {
                    return Err(BTreeError::InvalidLinkTree(format!(
                        "routing separator `{separator}` stores {} links but child contains {}",
                        entry.size, child.links
                    )));
                }
                if let (Some((previous, _)), Some((next, _))) =
                    (report.last.as_ref(), child.first.as_ref())
                {
                    if previous >= next {
                        return Err(BTreeError::InvalidLinkTree(format!(
                            "child ranges overlap or move backwards: `{previous}` then `{next}`"
                        )));
                    }
                }
                report.nodes = report.nodes.checked_add(child.nodes).ok_or_else(|| {
                    BTreeError::InvalidLinkTree("node count overflow".to_string())
                })?;
                report.links = report.links.checked_add(child.links).ok_or_else(|| {
                    BTreeError::InvalidLinkTree("link count overflow".to_string())
                })?;
                if report.first.is_none() {
                    report.first = child.first.clone();
                }
                report.last = child.last;
            }
            Ok(report)
        })
    }

    fn validate_value_tree_recursive<'a>(
        &'a self,
        node: Cid,
    ) -> BTreeFuture<'a, BTreeValueValidation> {
        Box::pin(async move {
            let entries = sort_entries(self.tree.list_directory(&node).await?);
            if entries.is_empty() {
                return Err(BTreeError::InvalidValueTree(format!(
                    "node {} is empty",
                    hex::encode(node.hash)
                )));
            }

            for pair in entries.windows(2) {
                let left = unescape_key_cow(&pair[0].name);
                let right = unescape_key_cow(&pair[1].name);
                if left.as_ref() >= right.as_ref() {
                    return Err(BTreeError::InvalidValueTree(format!(
                        "node {} keys are not strictly ordered: `{left}` then `{right}`",
                        hex::encode(node.hash)
                    )));
                }
            }

            let all_directories = entries.iter().all(|entry| entry.link_type == LinkType::Dir);
            let all_values = entries
                .iter()
                .all(|entry| entry.link_type == LinkType::Blob);
            if !all_directories && !all_values {
                return Err(BTreeError::InvalidValueTree(format!(
                    "node {} mixes internal and leaf link types",
                    hex::encode(node.hash)
                )));
            }

            if all_values {
                let first = entries.first().expect("non-empty leaf");
                let last = entries.last().expect("non-empty leaf");
                return Ok(BTreeValueValidation {
                    nodes: 1,
                    entries: entries.len() as u64,
                    first: Some(unescape_key(&first.name)),
                    last: Some(unescape_key(&last.name)),
                });
            }

            let mut report = BTreeValueValidation {
                nodes: 1,
                ..BTreeValueValidation::default()
            };
            for entry in entries {
                let separator = unescape_key(&entry.name);
                let child = self
                    .validate_value_tree_recursive(entry_cid(&entry))
                    .await?;
                let child_first = child.first.as_ref().ok_or_else(|| {
                    BTreeError::InvalidValueTree(format!(
                        "internal child `{separator}` has no first leaf"
                    ))
                })?;
                if child_first != &separator {
                    return Err(BTreeError::InvalidValueTree(format!(
                        "routing separator `{separator}` does not match child first key `{child_first}`"
                    )));
                }
                if entry.size != child.entries {
                    return Err(BTreeError::InvalidValueTree(format!(
                        "routing separator `{separator}` stores {} entries but child contains {}",
                        entry.size, child.entries
                    )));
                }
                if let (Some(previous), Some(next)) = (report.last.as_ref(), child.first.as_ref()) {
                    if previous >= next {
                        return Err(BTreeError::InvalidValueTree(format!(
                            "child ranges overlap or move backwards: `{previous}` then `{next}`"
                        )));
                    }
                }
                report.nodes = report.nodes.checked_add(child.nodes).ok_or_else(|| {
                    BTreeError::InvalidValueTree("node count overflow".to_string())
                })?;
                report.entries = report.entries.checked_add(child.entries).ok_or_else(|| {
                    BTreeError::InvalidValueTree("entry count overflow".to_string())
                })?;
                if report.first.is_none() {
                    report.first = child.first.clone();
                }
                report.last = child.last;
            }
            Ok(report)
        })
    }
}

#[derive(Debug, Clone)]
struct InsertResult {
    cid: Cid,
    count: u64,
    split: Option<SplitResult>,
    unchanged: bool,
}

impl InsertResult {
    fn unchanged(cid: Cid) -> Self {
        Self {
            cid,
            count: 0,
            split: None,
            unchanged: true,
        }
    }
}

#[derive(Debug, Clone)]
struct DeleteResult {
    cid: Option<Cid>,
    count: Option<u64>,
    unchanged: bool,
}

impl DeleteResult {
    fn unchanged(cid: Cid) -> Self {
        Self {
            cid: Some(cid),
            count: None,
            unchanged: true,
        }
    }
}

fn sort_and_dedup_last_wins<T, I>(items: I) -> Vec<(String, T)>
where
    I: IntoIterator<Item = (String, T)>,
{
    let mut sorted: Vec<(String, T)> = items.into_iter().collect();
    if sorted.len() <= 1 {
        return sorted;
    }
    sorted.sort_by(|left, right| left.0.cmp(&right.0));
    let mut write = 0usize;
    for read in 1..sorted.len() {
        if sorted[write].0 == sorted[read].0 {
            sorted.swap(write, read);
        } else {
            write += 1;
            if write != read {
                sorted.swap(write, read);
            }
        }
    }
    sorted.truncate(write + 1);
    sorted
}

pub fn escape_key(key: &str) -> String {
    match escape_key_cow(key) {
        Cow::Borrowed(s) => s.to_owned(),
        Cow::Owned(s) => s,
    }
}

fn escape_key_owned(key: String) -> String {
    if !key.bytes().any(|b| b == b'%' || b == b'/' || b == 0) {
        return key;
    }
    escape_key(&key)
}

pub(crate) fn escape_key_cow(key: &str) -> Cow<'_, str> {
    if !key.bytes().any(|b| b == b'%' || b == b'/' || b == 0) {
        return Cow::Borrowed(key);
    }
    Cow::Owned(
        key.replace('%', "%25")
            .replace('/', "%2F")
            .replace('\0', "%00"),
    )
}

pub fn unescape_key(name: &str) -> String {
    match unescape_key_cow(name) {
        Cow::Borrowed(s) => s.to_owned(),
        Cow::Owned(s) => s,
    }
}

pub(crate) fn unescape_key_cow(name: &str) -> Cow<'_, str> {
    if !name.as_bytes().contains(&b'%') {
        return Cow::Borrowed(name);
    }
    Cow::Owned(
        name.replace("%2F", "/")
            .replace("%2f", "/")
            .replace("%00", "\0")
            .replace("%25", "%"),
    )
}

fn unescape_key_owned(name: String) -> String {
    if !name.as_bytes().contains(&b'%') {
        return name;
    }
    unescape_key(&name)
}

fn increment_prefix(value: &str) -> Option<String> {
    if value.is_empty() {
        return Some(String::new());
    }

    let mut chars: Vec<char> = value.chars().collect();
    let last = chars.pop()?;
    let next = char::from_u32(last as u32 + 1)?;
    chars.push(next);
    Some(chars.into_iter().collect())
}

fn balanced_chunk_ranges(len: usize, max_chunk: usize) -> Vec<std::ops::Range<usize>> {
    if len == 0 {
        return Vec::new();
    }
    let chunk_count = len.div_ceil(max_chunk);
    let base = len / chunk_count;
    let extra = len % chunk_count;
    let mut ranges = Vec::with_capacity(chunk_count);
    let mut start = 0;
    for index in 0..chunk_count {
        let size = base + usize::from(index < extra);
        ranges.push(start..start + size);
        start += size;
    }
    ranges
}

fn cid_equals(left: &Cid, right: &Cid) -> bool {
    left.hash == right.hash && left.key == right.key
}

fn validate_required_link_node(entries: &[TreeEntry]) -> Result<(), BTreeError> {
    let all_files = entries
        .iter()
        .all(|entry| entry.link_type == LinkType::File);
    let all_dirs = !all_files && entries.iter().all(|entry| entry.link_type == LinkType::Dir);
    if !all_files && !all_dirs {
        return Err(BTreeError::InvalidLinkTree(
            "invalid node in required link traversal".into(),
        ));
    }
    let has_percent = entries
        .iter()
        .any(|entry| entry.name.as_bytes().contains(&b'%'));
    let strictly_ordered = if !has_percent {
        entries.windows(2).all(|pair| pair[0].name < pair[1].name)
    } else {
        entries
            .windows(2)
            .all(|pair| compare_unescaped_names(&pair[0].name, &pair[1].name) == Ordering::Less)
    };
    if !strictly_ordered {
        return Err(BTreeError::InvalidLinkTree(
            "invalid node in required link traversal".into(),
        ));
    }
    Ok(())
}

fn is_leaf_node(entries: &[TreeEntry]) -> bool {
    entries.is_empty() || entries.iter().any(|entry| entry.link_type != LinkType::Dir)
}

fn sort_entries(mut entries: Vec<TreeEntry>) -> Vec<TreeEntry> {
    if entries.len() <= 1 {
        return entries;
    }
    let has_percent = entries
        .iter()
        .any(|entry| entry.name.as_bytes().contains(&b'%'));
    if !has_percent {
        if entries.windows(2).all(|pair| pair[0].name <= pair[1].name) {
            return entries;
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        return entries;
    }
    if entries
        .windows(2)
        .all(|pair| compare_unescaped_names(&pair[0].name, &pair[1].name) != Ordering::Greater)
    {
        return entries;
    }
    entries.sort_by_cached_key(|entry| unescape_key(&entry.name));
    entries
}

fn compare_unescaped_names(left: &str, right: &str) -> Ordering {
    if !left.as_bytes().contains(&b'%') && !right.as_bytes().contains(&b'%') {
        return left.cmp(right);
    }
    unescape_key_cow(left).cmp(&unescape_key_cow(right))
}

fn range_first_child_index(sorted: &[TreeEntry], start: Option<&str>) -> usize {
    let Some(start) = start else {
        return 0;
    };
    if sorted.len() <= 1 {
        return 0;
    }
    // Skip every child whose next sibling separator is <= `start`.
    sorted[1..].partition_point(|entry| unescape_key_cow(&entry.name).as_ref() <= start)
}

fn find_child_index(entries: &[TreeEntry], key: &str) -> usize {
    assert!(!entries.is_empty(), "internal nodes must have children");
    // Single allocation-free pass: find the largest unescaped separator <= `key`
    // (breaking ties by later index, matching stable sort + windows(2)), or fall
    // back to the smallest separator when `key` precedes all separators.
    let mut min_idx = 0usize;
    let mut min_key = unescape_key_cow(&entries[0].name);
    let mut best_le_idx: Option<usize> = (min_key.as_ref() <= key).then_some(0);
    let mut best_le_key: Option<Cow<'_, str>> = None;

    for (idx, entry) in entries.iter().enumerate().skip(1) {
        let entry_key = unescape_key_cow(&entry.name);
        if entry_key.as_ref() <= key {
            let is_better = match best_le_idx {
                None => true,
                Some(prev_idx) => {
                    let prev_key = best_le_key.as_deref().unwrap_or_else(|| {
                        debug_assert_eq!(prev_idx, min_idx);
                        min_key.as_ref()
                    });
                    entry_key.as_ref() >= prev_key
                }
            };
            if is_better {
                best_le_idx = Some(idx);
                best_le_key = Some(entry_key);
                continue;
            }
        }
        if best_le_idx.is_none() && entry_key.as_ref() < min_key.as_ref() {
            min_idx = idx;
            min_key = entry_key;
        }
    }

    best_le_idx.unwrap_or(min_idx)
}

fn entry_cid(entry: &TreeEntry) -> Cid {
    Cid {
        hash: entry.hash,
        key: entry.key,
    }
}

fn tree_entry_to_dir_entry(entry: TreeEntry) -> DirEntry {
    let cid = entry_cid(&entry);
    let mut out = DirEntry::from_cid(entry.name, &cid)
        .with_size(entry.size)
        .with_link_type(entry.link_type);
    if let Some(meta) = entry.meta {
        out = out.with_meta(meta);
    }
    out
}

fn count_link_entries(entries: &[TreeEntry]) -> u64 {
    entries
        .iter()
        .filter(|entry| entry.link_type == LinkType::File)
        .count() as u64
}

fn stored_link_subtree_count(entry: &TreeEntry) -> Option<u64> {
    if entry.link_type != LinkType::Dir || entry.size == 0 {
        return None;
    }
    Some(entry.size)
}

async fn count_link_entries_or_subtrees<S: Store>(
    btree: &BTree<S>,
    entries: &[TreeEntry],
    required: bool,
) -> Result<u64, BTreeError> {
    if is_leaf_node(entries) {
        return Ok(count_link_entries(entries));
    }

    let mut count = 0;
    for entry in entries {
        count += match stored_link_subtree_count(entry) {
            Some(child_count) => child_count,
            None => {
                btree
                    .count_links_recursive(entry_cid(entry), required)
                    .await?
            }
        };
    }
    Ok(count)
}
