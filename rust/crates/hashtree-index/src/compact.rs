//! Bounded, verifier-checked structural compaction for CID-link B-trees.
//!
//! Eliminates long unary chains and deeply skewed incremental-insert spines
//! while preserving lower subtrees opaquely (so compaction avoids scanning
//! millions of cold leaves) and proving exact logical equivalence with
//! [`LinkTreeVerifier`] before returning.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hashtree_core::{Hash, ObjectKey, StoreError};

use super::*;

const MAX_COMPACT_DEPTH: usize = 512;
const PROBE_QUANTILES: usize = 16;
const WAVE_READ_CHUNK: usize = 524_288;
const VERIFY_CACHE_SHARDS: usize = 64;
const VERIFY_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024 * 1024;
const VERIFY_CACHE_ENTRY_OVERHEAD_BYTES: usize = 64;

/// Scoped, sharded read cache retained only for the duration of one tree's
/// compaction + [`LinkTreeVerifier`] pass so verification reuses every old-tree
/// node blob already fetched during BFS without hitting cold disk again.
struct CompactVerifyCache<S: Store> {
    base: Arc<S>,
    shards: [Mutex<HashMap<Hash, Box<[u8]>>>; VERIFY_CACHE_SHARDS],
    bytes: AtomicUsize,
    max_bytes: usize,
    recording: AtomicBool,
}

impl<S: Store> CompactVerifyCache<S> {
    fn new(base: Arc<S>, max_bytes: usize) -> Self {
        Self {
            base,
            shards: std::array::from_fn(|_| Mutex::new(HashMap::new())),
            bytes: AtomicUsize::new(0),
            max_bytes,
            recording: AtomicBool::new(true),
        }
    }

    fn stop_recording(&self) {
        self.recording.store(false, AtomicOrdering::Relaxed);
    }

    fn shard_for(&self, hash: &Hash) -> &Mutex<HashMap<Hash, Box<[u8]>>> {
        &self.shards[(hash[0] as usize) & (VERIFY_CACHE_SHARDS - 1)]
    }
}

#[async_trait]
impl<S: Store> Store for CompactVerifyCache<S> {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.base.put(hash, data).await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        {
            let shard = self.shard_for(hash).lock().unwrap();
            if let Some(bytes) = shard.get(hash) {
                return Ok(Some(bytes.to_vec()));
            }
        }
        let result = self.base.get(hash).await?;
        if let Some(bytes) = &result {
            if self.recording.load(AtomicOrdering::Relaxed) {
                let entry_bytes = bytes
                    .len()
                    .saturating_add(VERIFY_CACHE_ENTRY_OVERHEAD_BYTES);
                let prev = self.bytes.load(AtomicOrdering::Relaxed);
                if prev.saturating_add(entry_bytes) <= self.max_bytes {
                    let mut shard = self.shard_for(hash).lock().unwrap();
                    if !shard.contains_key(hash) {
                        shard.insert(*hash, bytes.as_slice().into());
                        self.bytes.fetch_add(entry_bytes, AtomicOrdering::Relaxed);
                    }
                }
            }
        }
        Ok(result)
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        {
            let shard = self.shard_for(hash).lock().unwrap();
            if shard.contains_key(hash) {
                return Ok(true);
            }
        }
        self.base.has(hash).await
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        {
            let mut shard = self.shard_for(hash).lock().unwrap();
            if let Some(removed) = shard.remove(hash) {
                let entry_bytes = removed
                    .len()
                    .saturating_add(VERIFY_CACHE_ENTRY_OVERHEAD_BYTES);
                self.bytes.fetch_sub(entry_bytes, AtomicOrdering::Relaxed);
            }
        }
        self.base.delete(hash).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactLinksOptions {
    /// Target B-tree order for rebuilt internal levels. Defaults to this `BTree`'s order.
    pub target_order: Option<usize>,
    /// Compact when probed max depth exceeds this threshold (`0` disables threshold check).
    pub min_depth_to_compact: usize,
    /// Compact when any probed path has at least this many consecutive unary internal nodes
    /// (`0` disables unary threshold check).
    pub min_consecutive_unary_to_compact: usize,
    /// Number of levels from the bottom to preserve without reading children (`1` keeps leaves
    /// untouched; `2` keeps parents of leaves untouched). Values `< 1` are clamped to `1`.
    pub preserve_height: usize,
    /// Verify exact logical equivalence with [`LinkTreeVerifier`] before returning.
    pub verify: bool,
    /// Depth limit passed to [`LinkTreeVerifier`] (always at least `before_depth + 16`).
    pub verify_max_depth: usize,
}

impl Default for CompactLinksOptions {
    fn default() -> Self {
        Self {
            target_order: None,
            min_depth_to_compact: 0,
            min_consecutive_unary_to_compact: 0,
            preserve_height: 1,
            verify: true,
            verify_max_depth: 256,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkTreeDepthProbe {
    pub min_depth: usize,
    pub max_depth: usize,
    pub max_consecutive_unary: usize,
    pub total_entries: Option<u64>,
    pub nodes_read: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactWaveProgress {
    pub wave: usize,
    pub expanded_in_wave: usize,
    pub total_nodes_read: usize,
    pub kept_so_far: usize,
    pub next_expand: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BTreeCompactReport {
    pub root: Cid,
    pub before_depth: usize,
    pub after_depth: usize,
    pub before_max_consecutive_unary: usize,
    pub after_max_consecutive_unary: usize,
    pub entry_count: u64,
    pub nodes_read: usize,
    pub kept_subtrees: usize,
    pub nodes_written: usize,
    pub opaque_verified_subtrees: usize,
    pub compacted: bool,
}

enum FrontierItem {
    Kept(BuiltNode),
    Expand { node: BuiltNode, level: usize },
}

enum PendingStep {
    Kept(BuiltNode),
    BatchSlot(usize),
}

fn entry_to_built_node(entry: &TreeEntry) -> BuiltNode {
    BuiltNode {
        first_key: unescape_key(&entry.name),
        cid: entry_cid(entry),
        count: stored_link_subtree_count(entry),
    }
}

fn sum_positive_counts(entries: &[TreeEntry]) -> Option<u64> {
    if entries.is_empty() {
        return Some(0);
    }
    if is_leaf_node(entries) {
        return Some(entries.len() as u64);
    }
    let mut total = 0u64;
    for entry in entries {
        if entry.size == 0 {
            return None;
        }
        total = total.checked_add(entry.size)?;
    }
    Some(total)
}

impl<S: Store> BTree<S> {
    /// Sample leftmost, rightmost, middle, and evenly-spaced weighted paths to
    /// estimate depth and consecutive unary internal runs with bounded reads.
    pub async fn probe_link_tree_depth(
        &self,
        root: &Cid,
    ) -> Result<LinkTreeDepthProbe, BTreeError> {
        let mut cache: HashMap<(Hash, Option<ObjectKey>), Vec<TreeEntry>> = HashMap::new();
        let root_entries = self.read_sorted_cached(root, &mut cache).await?;
        let total_entries = sum_positive_counts(&root_entries);
        if is_leaf_node(&root_entries) {
            return Ok(LinkTreeDepthProbe {
                min_depth: 1,
                max_depth: 1,
                max_consecutive_unary: 0,
                total_entries,
                nodes_read: cache.len(),
            });
        }

        // Deterministic path selectors: leftmost (0/1), rightmost (1/1), middle, and quantiles.
        let mut targets: Vec<(u64, u64)> = Vec::with_capacity(PROBE_QUANTILES + 3);
        targets.push((0, 1));
        targets.push((1, 1));
        for i in 1..PROBE_QUANTILES {
            targets.push((i as u64, PROBE_QUANTILES as u64));
        }

        // Walk all quantile paths in lockstep level-by-level so each depth
        // issues one batched `get_many` wave across distinct uncached nodes
        // instead of ~100 serial single-node disk reads per tree.
        struct ProbeCursor {
            cur: Cid,
            depth: usize,
            cur_unary: usize,
            best_unary: usize,
            weighted_target: Option<u64>,
            num: u64,
            den: u64,
            done: bool,
        }

        let mut cursors: Vec<ProbeCursor> = targets
            .into_iter()
            .map(|(num, den)| ProbeCursor {
                cur: root.clone(),
                depth: 0,
                cur_unary: 0,
                best_unary: 0,
                weighted_target: total_entries.map(|total| {
                    if total == 0 {
                        0
                    } else if num >= den {
                        total - 1
                    } else {
                        ((total as u128 * num as u128) / den as u128) as u64
                    }
                }),
                num,
                den,
                done: false,
            })
            .collect();

        let mut min_depth = usize::MAX;
        let mut max_depth = 0usize;
        let mut max_consecutive_unary = 0usize;

        while cursors.iter().any(|cursor| !cursor.done) {
            let mut to_fetch: Vec<Cid> = Vec::new();
            let mut seen_wave: std::collections::HashSet<(Hash, Option<ObjectKey>)> =
                std::collections::HashSet::new();
            for cursor in &cursors {
                if cursor.done {
                    continue;
                }
                if cursor.depth >= MAX_COMPACT_DEPTH {
                    return Err(BTreeError::InvalidLinkTree(format!(
                        "probed link tree exceeds maximum depth {MAX_COMPACT_DEPTH}"
                    )));
                }
                let key = (cursor.cur.hash, cursor.cur.key);
                if !cache.contains_key(&key) && seen_wave.insert(key) {
                    to_fetch.push(cursor.cur.clone());
                }
            }

            if !to_fetch.is_empty() {
                let raw_batch = self.tree.list_directories_batch(&to_fetch, true).await?;
                for (cid, raw_entries) in to_fetch.into_iter().zip(raw_batch) {
                    let entries = sort_entries(raw_entries);
                    validate_required_link_node(&entries)?;
                    cache.insert((cid.hash, cid.key), entries);
                }
            }

            for cursor in &mut cursors {
                if cursor.done {
                    continue;
                }
                cursor.depth += 1;
                let entries = cache
                    .get(&(cursor.cur.hash, cursor.cur.key))
                    .expect("probed node populated in wave cache");
                if is_leaf_node(entries) {
                    cursor.done = true;
                    min_depth = min_depth.min(cursor.depth);
                    max_depth = max_depth.max(cursor.depth);
                    max_consecutive_unary = max_consecutive_unary.max(cursor.best_unary);
                    continue;
                }
                if entries.len() == 1 {
                    cursor.cur_unary += 1;
                    cursor.best_unary = cursor.best_unary.max(cursor.cur_unary);
                    cursor.cur = entry_cid(&entries[0]);
                    continue;
                }
                cursor.cur_unary = 0;

                let child_index = if let Some(mut remaining) = cursor.weighted_target {
                    if entries.iter().all(|entry| entry.size > 0) {
                        let mut chosen = entries.len() - 1;
                        for (idx, entry) in entries.iter().enumerate() {
                            if remaining < entry.size {
                                chosen = idx;
                                break;
                            }
                            remaining -= entry.size;
                        }
                        cursor.weighted_target = Some(remaining);
                        chosen
                    } else {
                        cursor.weighted_target = None;
                        if cursor.num >= cursor.den {
                            entries.len() - 1
                        } else {
                            ((entries.len() - 1) as u128 * cursor.num as u128 / cursor.den as u128)
                                as usize
                        }
                    }
                } else if cursor.num >= cursor.den {
                    entries.len() - 1
                } else {
                    ((entries.len() - 1) as u128 * cursor.num as u128 / cursor.den as u128) as usize
                };
                cursor.cur = entry_cid(&entries[child_index]);
            }
        }

        Ok(LinkTreeDepthProbe {
            min_depth,
            max_depth,
            max_consecutive_unary,
            total_entries,
            nodes_read: cache.len(),
        })
    }

    async fn read_sorted_cached(
        &self,
        cid: &Cid,
        cache: &mut HashMap<(Hash, Option<ObjectKey>), Vec<TreeEntry>>,
    ) -> Result<Vec<TreeEntry>, BTreeError> {
        let key = (cid.hash, cid.key);
        if let Some(entries) = cache.get(&key) {
            return Ok(entries.clone());
        }
        let entries = sort_entries(self.tree.list_directory_required(cid).await?);
        validate_required_link_node(&entries)?;
        cache.insert(key, entries.clone());
        Ok(entries)
    }

    async fn read_expand_batch_from_tree<R: Store>(
        &self,
        tree: &HashTree<R>,
        batch: &[(BuiltNode, usize)],
    ) -> Result<Vec<Vec<TreeEntry>>, BTreeError> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        // Sort lookups by 32-byte content hash so LMDB/key-ordered blob stores
        // walk leaf pages monotonically instead of seeking randomly per node,
        // while preserving original B-tree key order in the returned vector.
        let mut order: Vec<usize> = (0..batch.len()).collect();
        if order.len() > 1 {
            order.sort_unstable_by_key(|&pos| batch[pos].0.cid.hash);
        }
        if self.read_child_concurrency <= 1 || batch.len() == 1 {
            let mut by_pos: Vec<Option<Vec<TreeEntry>>> = vec![None; batch.len()];
            for pos in order {
                let entries = sort_entries(tree.list_directory_required(&batch[pos].0.cid).await?);
                validate_required_link_node(&entries)?;
                by_pos[pos] = Some(entries);
            }
            return Ok(by_pos
                .into_iter()
                .map(|entries| entries.expect("expanded batch entries"))
                .collect());
        }

        let next_idx = AtomicUsize::new(0);
        let workers = self.read_child_concurrency.min(batch.len());
        std::thread::scope(|scope| {
            let handles = (0..workers)
                .map(|_| {
                    let next_idx = &next_idx;
                    let order = &order;
                    scope.spawn(move || {
                        let mut local = Vec::new();
                        while let Some(&pos) =
                            order.get(next_idx.fetch_add(1, AtomicOrdering::Relaxed))
                        {
                            let entries = sort_entries(futures::executor::block_on(
                                tree.list_directory_required(&batch[pos].0.cid),
                            )?);
                            validate_required_link_node(&entries)?;
                            local.push((pos, entries));
                        }
                        Ok::<_, BTreeError>(local)
                    })
                })
                .collect::<Vec<_>>();

            let mut by_pos: Vec<Option<Vec<TreeEntry>>> = vec![None; batch.len()];
            for handle in handles {
                let rows = handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
                for (pos, entries) in rows {
                    by_pos[pos] = Some(entries);
                }
            }
            Ok(by_pos
                .into_iter()
                .map(|entries| entries.expect("expanded batch entries"))
                .collect())
        })
    }

    /// Rebalance a CID-link B-tree by collapsing unary internal nodes and rebuilding
    /// skewed upper levels bottom-up, reusing lower subtrees opaquely when configured
    /// and optionally proving exact logical equivalence with [`LinkTreeVerifier`].
    pub async fn compact_links(
        &self,
        root: &Cid,
        options: CompactLinksOptions,
    ) -> Result<BTreeCompactReport, BTreeError> {
        self.compact_links_with_progress(root, options, None).await
    }

    pub async fn compact_links_with_progress(
        &self,
        root: &Cid,
        options: CompactLinksOptions,
        on_wave: Option<&dyn Fn(CompactWaveProgress)>,
    ) -> Result<BTreeCompactReport, BTreeError> {
        let probe = self.probe_link_tree_depth(root).await?;
        let mut nodes_read = probe.nodes_read;

        if probe.max_depth <= 1 {
            return Ok(BTreeCompactReport {
                root: root.clone(),
                before_depth: probe.max_depth,
                after_depth: probe.max_depth,
                before_max_consecutive_unary: 0,
                after_max_consecutive_unary: 0,
                entry_count: probe.total_entries.unwrap_or(0),
                nodes_read,
                kept_subtrees: 1,
                nodes_written: 0,
                opaque_verified_subtrees: 0,
                compacted: false,
            });
        }

        let has_threshold =
            options.min_depth_to_compact > 0 || options.min_consecutive_unary_to_compact > 0;
        if has_threshold {
            let depth_exceeded =
                options.min_depth_to_compact > 0 && probe.max_depth > options.min_depth_to_compact;
            let unary_exceeded = options.min_consecutive_unary_to_compact > 0
                && probe.max_consecutive_unary >= options.min_consecutive_unary_to_compact;
            if !depth_exceeded && !unary_exceeded {
                return Ok(BTreeCompactReport {
                    root: root.clone(),
                    before_depth: probe.max_depth,
                    after_depth: probe.max_depth,
                    before_max_consecutive_unary: probe.max_consecutive_unary,
                    after_max_consecutive_unary: probe.max_consecutive_unary,
                    entry_count: probe.total_entries.unwrap_or(0),
                    nodes_read,
                    kept_subtrees: 0,
                    nodes_written: 0,
                    opaque_verified_subtrees: 0,
                    compacted: false,
                });
            }
        }

        let preserve_height = options.preserve_height.max(1);
        let stop_level = probe.max_depth.saturating_sub(preserve_height).max(1);
        let verify_cache = options.verify.then(|| {
            Arc::new(CompactVerifyCache::new(
                self.tree.get_store(),
                VERIFY_CACHE_MAX_BYTES,
            ))
        });
        let verify_read_tree = verify_cache
            .as_ref()
            .map(|store| HashTree::new(HashTreeConfig::new(Arc::clone(store))));

        let mut frontier = vec![FrontierItem::Expand {
            node: BuiltNode {
                first_key: String::new(),
                cid: root.clone(),
                count: probe.total_entries,
            },
            level: 1,
        }];

        let mut wave = 0usize;
        loop {
            let expanded_in_wave = frontier
                .iter()
                .filter(|item| matches!(item, FrontierItem::Expand { .. }))
                .count();
            if expanded_in_wave == 0 {
                break;
            }
            wave += 1;

            let mut next_frontier = Vec::with_capacity(frontier.len());
            let mut batch: Vec<(BuiltNode, usize)> = Vec::new();
            let mut pending: Vec<PendingStep> = Vec::new();

            let flush_chunk = |batch: &mut Vec<(BuiltNode, usize)>,
                               pending: &mut Vec<PendingStep>,
                               fetched: Vec<Vec<TreeEntry>>,
                               next_frontier: &mut Vec<FrontierItem>|
             -> Result<(), BTreeError> {
                let mut slots: Vec<Option<((BuiltNode, usize), Vec<TreeEntry>)>> =
                    batch.drain(..).zip(fetched).map(Some).collect();
                for step in pending.drain(..) {
                    match step {
                        PendingStep::Kept(node) => next_frontier.push(FrontierItem::Kept(node)),
                        PendingStep::BatchSlot(idx) => {
                            let ((node, level), entries) = slots[idx].take().expect("slot entry");
                            if level > MAX_COMPACT_DEPTH {
                                return Err(BTreeError::InvalidLinkTree(format!(
                                    "link tree depth exceeded {MAX_COMPACT_DEPTH} during compaction"
                                )));
                            }
                            if is_leaf_node(&entries) {
                                if entries.is_empty() && level > 1 {
                                    return Err(BTreeError::InvalidLinkTree(
                                        "empty non-root leaf during compaction".into(),
                                    ));
                                }
                                let count = entries.len() as u64;
                                let first_key = entries
                                    .first()
                                    .map(|entry| unescape_key(&entry.name))
                                    .unwrap_or(node.first_key);
                                next_frontier.push(FrontierItem::Kept(BuiltNode {
                                    first_key,
                                    cid: node.cid,
                                    count: Some(count),
                                }));
                            } else if entries.len() == 1 {
                                // Always unwrap unary internal nodes, even past stop_level.
                                next_frontier.push(FrontierItem::Expand {
                                    node: entry_to_built_node(&entries[0]),
                                    level: level + 1,
                                });
                            } else if level > stop_level
                                && (node.count.is_some() || sum_positive_counts(&entries).is_some())
                            {
                                // Already past stop_level (via unary unwrapping) and non-unary:
                                // keep this subtree itself instead of exploding its children.
                                let count = node.count.or_else(|| sum_positive_counts(&entries));
                                let first_key = unescape_key(&entries[0].name);
                                next_frontier.push(FrontierItem::Kept(BuiltNode {
                                    first_key,
                                    cid: node.cid,
                                    count,
                                }));
                            } else if level >= stop_level
                                && entries.iter().all(|entry| entry.size > 0)
                            {
                                for entry in entries {
                                    next_frontier
                                        .push(FrontierItem::Kept(entry_to_built_node(&entry)));
                                }
                            } else {
                                for entry in entries {
                                    next_frontier.push(FrontierItem::Expand {
                                        node: entry_to_built_node(&entry),
                                        level: level + 1,
                                    });
                                }
                            }
                        }
                    }
                }
                Ok(())
            };

            for item in frontier {
                match item {
                    FrontierItem::Kept(node) => {
                        if batch.is_empty() {
                            next_frontier.push(FrontierItem::Kept(node));
                        } else {
                            pending.push(PendingStep::Kept(node));
                        }
                    }
                    FrontierItem::Expand { node, level } => {
                        let slot = batch.len();
                        batch.push((node, level));
                        pending.push(PendingStep::BatchSlot(slot));
                        if batch.len() >= WAVE_READ_CHUNK {
                            let fetched = match verify_read_tree.as_ref() {
                                Some(tree) => {
                                    self.read_expand_batch_from_tree(tree, &batch).await?
                                }
                                None => {
                                    self.read_expand_batch_from_tree(&self.tree, &batch).await?
                                }
                            };
                            nodes_read += fetched.len();
                            flush_chunk(&mut batch, &mut pending, fetched, &mut next_frontier)?;
                        }
                    }
                }
            }
            if !batch.is_empty() {
                let fetched = match verify_read_tree.as_ref() {
                    Some(tree) => self.read_expand_batch_from_tree(tree, &batch).await?,
                    None => self.read_expand_batch_from_tree(&self.tree, &batch).await?,
                };
                nodes_read += fetched.len();
                flush_chunk(&mut batch, &mut pending, fetched, &mut next_frontier)?;
            }

            if let Some(callback) = on_wave {
                let next_expand = next_frontier
                    .iter()
                    .filter(|item| matches!(item, FrontierItem::Expand { .. }))
                    .count();
                callback(CompactWaveProgress {
                    wave,
                    expanded_in_wave,
                    total_nodes_read: nodes_read,
                    kept_so_far: next_frontier.len() - next_expand,
                    next_expand,
                });
            }

            frontier = next_frontier;
        }

        let mut kept: Vec<BuiltNode> = frontier
            .into_iter()
            .map(|item| match item {
                FrontierItem::Kept(node) => node,
                FrontierItem::Expand { .. } => unreachable!("frontier fully expanded"),
            })
            .collect();
        if kept.is_empty() {
            return Err(BTreeError::InvalidLinkTree(
                "compaction produced empty frontier for nonempty tree".into(),
            ));
        }
        if kept
            .windows(2)
            .any(|pair| pair[0].first_key >= pair[1].first_key)
        {
            return Err(BTreeError::InvalidLinkTree(
                "compaction frontier keys are not strictly increasing".into(),
            ));
        }

        let kept_subtrees = kept.len();
        let mut entry_count: u64 = kept.iter().map(|node| node.count.unwrap_or(0)).sum();
        let target_order = options
            .target_order
            .unwrap_or(self.max_keys.saturating_add(1))
            .max(3);
        let target_tree = BTree::new(
            self.tree.get_store(),
            BTreeOptions {
                order: Some(target_order),
            },
        )
        .with_update_concurrency(self.update_child_concurrency);

        let mut nodes_written = 0usize;
        while kept.len() > 1 {
            kept = target_tree.create_link_node_level(kept).await?;
            nodes_written += kept.len();
        }
        let new_root = kept.pop().expect("nonempty compacted frontier").cid;

        drop(verify_read_tree);
        let opaque_verified_subtrees = if options.verify {
            let verify_store = verify_cache.expect("verify cache initialized when verify enabled");
            verify_store.stop_recording();
            let mut verifier = LinkTreeVerifier::new(
                verify_store,
                LinkComparisonLimits {
                    nodes: usize::MAX,
                    bytes: usize::MAX,
                    block_bytes: 8 * 1024 * 1024,
                    depth: options.verify_max_depth.max(probe.max_depth + 16),
                    links_per_node: 4096,
                    expanded_links: usize::MAX,
                },
            );
            let verified = verifier.compare(root, &new_root, None).await?;
            entry_count = verified.after_count;
            verified.opaque_subtrees
        } else {
            0
        };

        let after_probe = self.probe_link_tree_depth(&new_root).await?;
        Ok(BTreeCompactReport {
            root: new_root,
            before_depth: probe.max_depth,
            after_depth: after_probe.max_depth,
            before_max_consecutive_unary: probe.max_consecutive_unary,
            after_max_consecutive_unary: after_probe.max_consecutive_unary,
            entry_count,
            nodes_read,
            kept_subtrees,
            nodes_written,
            opaque_verified_subtrees,
            compacted: true,
        })
    }
}

#[cfg(test)]
mod probe_batch_tests {
    use super::*;
    use hashtree_core::MemoryStore;
    use std::sync::atomic::AtomicUsize;

    struct CountingStore {
        inner: MemoryStore,
        get_calls: AtomicUsize,
        get_many_calls: AtomicUsize,
    }

    #[async_trait]
    impl Store for CountingStore {
        async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
            self.inner.put(hash, data).await
        }
        async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
            self.get_calls.fetch_add(1, AtomicOrdering::Relaxed);
            self.inner.get(hash).await
        }
        fn supports_batch_get(&self) -> bool {
            true
        }
        async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
            self.get_many_calls.fetch_add(1, AtomicOrdering::Relaxed);
            let mut out = Vec::with_capacity(hashes.len());
            for h in hashes {
                out.push(self.inner.get(h).await?);
            }
            Ok(out)
        }
        async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
            self.inner.has(hash).await
        }
        async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
            self.inner.delete(hash).await
        }
    }

    #[test]
    fn probe_link_tree_depth_batches_reads_level_by_level() {
        futures::executor::block_on(async {
            let store = Arc::new(CountingStore {
                inner: MemoryStore::new(),
                get_calls: AtomicUsize::new(0),
                get_many_calls: AtomicUsize::new(0),
            });
            let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(4) });
            let entries: Vec<(String, Cid)> = (0..500u32)
                .map(|i| {
                    let mut hash = [0u8; 32];
                    hash[..4].copy_from_slice(&i.to_be_bytes());
                    (format!("k-{i:06}"), Cid::public(hash))
                })
                .collect();
            let root = btree.build_links(entries).await.unwrap().unwrap();
            store.get_calls.store(0, AtomicOrdering::Relaxed);
            store.get_many_calls.store(0, AtomicOrdering::Relaxed);

            let probe = btree.probe_link_tree_depth(&root).await.unwrap();
            assert_eq!(probe.total_entries, Some(500));
            assert!(probe.min_depth >= 4 && probe.min_depth <= probe.max_depth);
            assert!(probe.nodes_read > 20);
            // Root uses 1 single read; every lower level with >1 distinct node uses 1 batched get_many wave.
            assert!(
                store.get_calls.load(AtomicOrdering::Relaxed) <= 2,
                "expected at most 2 single-node get calls, got {}",
                store.get_calls.load(AtomicOrdering::Relaxed)
            );
            assert!(
                store.get_many_calls.load(AtomicOrdering::Relaxed) <= probe.max_depth,
                "expected <= {} batched waves, got {}",
                probe.max_depth,
                store.get_many_calls.load(AtomicOrdering::Relaxed)
            );
        });
    }
}
