//! Structural compaction for all B-tree projections in a Nostr event index.
use std::sync::Arc;
use std::time::Instant;

use hashtree_core::{BufferedStore, Cid, HashTreeError, Store};
use hashtree_index::{
    BTree, BTreeCompactReport, BTreeOptions, CompactLinksOptions, CompactWaveProgress,
};

use crate::{NostrEventIndex, NostrEventManifest, NostrEventStore, NostrEventStoreError};

const SMALL_TREE_FULL_LEAF_PRESERVE_THRESHOLD: u64 = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NostrIndexCompactOptions {
    /// Target B-tree order for rebuilt internal levels (default: 64).
    pub target_order: usize,
    /// Compact any index tree whose probed depth exceeds this threshold (`0` compacts all).
    pub max_depth: usize,
    /// Also compact any index tree whose probed path has at least this many consecutive
    /// unary internal nodes (`0` disables; default: 2).
    pub max_consecutive_unary: usize,
    /// Height from bottom to preserve without reading children on large trees (`2` keeps
    /// parents of leaves untouched; `1` keeps leaves untouched). Small trees (<= 100k entries)
    /// always use `1`.
    pub preserve_height: usize,
    /// Verify exact logical equivalence with `LinkTreeVerifier` for every compacted tree.
    pub verify: bool,
}

impl Default for NostrIndexCompactOptions {
    fn default() -> Self {
        Self {
            target_order: 64,
            max_depth: 8,
            max_consecutive_unary: 3,
            preserve_height: 3,
            verify: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NostrIndexTreeCompactReport {
    pub index: NostrEventIndex,
    pub report: BTreeCompactReport,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NostrIndexCompactReport {
    pub root: Cid,
    pub compacted_any: bool,
    pub trees: Vec<NostrIndexTreeCompactReport>,
}

fn manifest_index_root(manifest: &NostrEventManifest, index: NostrEventIndex) -> Option<&Cid> {
    match index {
        NostrEventIndex::ById => manifest.by_id.as_ref(),
        NostrEventIndex::ByAuthorTime => manifest.by_author_time.as_ref(),
        NostrEventIndex::ByAuthorKindTime => manifest.by_author_kind_time.as_ref(),
        NostrEventIndex::ByKindTime => manifest.by_kind_time.as_ref(),
        NostrEventIndex::ByKindTimeAuthor => manifest.by_kind_time_author.as_ref(),
        NostrEventIndex::ByTime => manifest.by_time.as_ref(),
        NostrEventIndex::ByTag => manifest.by_tag.as_ref(),
        NostrEventIndex::Replaceable => manifest.replaceable.as_ref(),
        NostrEventIndex::ParameterizedReplaceable => manifest.parameterized_replaceable.as_ref(),
    }
}

fn set_manifest_index_root(manifest: &mut NostrEventManifest, index: NostrEventIndex, cid: Cid) {
    match index {
        NostrEventIndex::ById => manifest.by_id = Some(cid),
        NostrEventIndex::ByAuthorTime => manifest.by_author_time = Some(cid),
        NostrEventIndex::ByAuthorKindTime => manifest.by_author_kind_time = Some(cid),
        NostrEventIndex::ByKindTime => manifest.by_kind_time = Some(cid),
        NostrEventIndex::ByKindTimeAuthor => manifest.by_kind_time_author = Some(cid),
        NostrEventIndex::ByTime => manifest.by_time = Some(cid),
        NostrEventIndex::ByTag => manifest.by_tag = Some(cid),
        NostrEventIndex::Replaceable => manifest.replaceable = Some(cid),
        NostrEventIndex::ParameterizedReplaceable => {
            manifest.parameterized_replaceable = Some(cid);
        }
    }
}

impl<S: Store> NostrEventStore<S> {
    /// Compact any imbalanced index B-trees under `root`, proving exact logical
    /// equivalence per tree and preserving the canonical collection manifest
    /// schema seal before flushing newly created blocks to the backing store.
    pub async fn compact_index_trees(
        &self,
        root: &Cid,
        options: NostrIndexCompactOptions,
    ) -> Result<NostrIndexCompactReport, NostrEventStoreError> {
        self.compact_index_trees_with_observer(root, options, None)
            .await
    }

    pub async fn compact_index_trees_with_observer(
        &self,
        root: &Cid,
        options: NostrIndexCompactOptions,
        on_tree: Option<&dyn Fn(&NostrIndexTreeCompactReport)>,
    ) -> Result<NostrIndexCompactReport, NostrEventStoreError> {
        self.compact_index_trees_with_observers(root, options, on_tree, None)
            .await
    }

    pub async fn compact_index_trees_with_observers(
        &self,
        root: &Cid,
        options: NostrIndexCompactOptions,
        on_tree: Option<&dyn Fn(&NostrIndexTreeCompactReport)>,
        on_wave: Option<&dyn Fn(NostrEventIndex, CompactWaveProgress)>,
    ) -> Result<NostrIndexCompactReport, NostrEventStoreError> {
        self.validate_index_root(Some(root)).await?;
        let canonical_metadata_cid = self
            .get_canonical_manifest(root)
            .await
            .ok()
            .map(|canonical| canonical.metadata_cid);
        let before_manifest = self.get_manifest(Some(root)).await?;
        let mut next_manifest = before_manifest.clone();

        let buffered_store = Arc::new(
            BufferedStore::new_optimistic(Arc::clone(&self.store))
                .with_flush_threshold(self.index_write_buffer_bytes),
        );
        let mut btree = BTree::new(
            Arc::clone(&buffered_store),
            BTreeOptions {
                order: self.options.btree_order,
            },
        )
        .with_read_concurrency(self.index_read_concurrency);
        if let Some(concurrency) = self.options.btree_update_concurrency {
            btree = btree.with_update_concurrency(concurrency);
        }

        let present_trees: Vec<(NostrEventIndex, Cid)> = NostrEventIndex::ALL
            .into_iter()
            .filter_map(|index| {
                manifest_index_root(&before_manifest, index).map(|cid| (index, cid.clone()))
            })
            .collect();

        // Probe all present index trees concurrently when local parallel reads
        // are enabled so startup no-op compaction checks run in ~1 tree latency
        // instead of 9 sequential scans.
        let probed_trees: Vec<(
            NostrEventIndex,
            Cid,
            hashtree_index::LinkTreeDepthProbe,
            u128,
        )> = if self.index_read_concurrency > 1 && present_trees.len() > 1 {
            let per_tree_concurrency = (self.index_read_concurrency / present_trees.len()).max(1);
            let store_ref = &self.store;
            let btree_order = self.options.btree_order;
            let probe_results = std::thread::scope(|scope| {
                let handles = present_trees
                    .into_iter()
                    .map(|(index, tree_root)| {
                        scope.spawn(move || -> Result<_, NostrEventStoreError> {
                            let started = Instant::now();
                            let probe_btree = BTree::new(
                                Arc::clone(store_ref),
                                BTreeOptions { order: btree_order },
                            )
                            .with_read_concurrency(per_tree_concurrency);
                            let probe = futures::executor::block_on(
                                probe_btree.probe_link_tree_depth(&tree_root),
                            )?;
                            Ok((index, tree_root, probe, started.elapsed().as_millis()))
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
                    .collect::<Vec<_>>()
            });
            let mut out = Vec::with_capacity(probe_results.len());
            for res in probe_results {
                out.push(res?);
            }
            out
        } else {
            let mut out = Vec::with_capacity(present_trees.len());
            for (index, tree_root) in present_trees {
                let started = Instant::now();
                let probe = btree.probe_link_tree_depth(&tree_root).await?;
                out.push((index, tree_root, probe, started.elapsed().as_millis()));
            }
            out
        };

        let mut compacted_any = false;
        let mut trees = Vec::with_capacity(probed_trees.len());

        for (index, tree_root, probe, probe_elapsed_ms) in probed_trees {
            // Small trees (<= 100k entries) compact down to leaves quickly; large trees
            // use the configured preserve_height so compaction avoids cold leaf scans.
            let is_small = probe
                .total_entries
                .is_some_and(|count| count <= SMALL_TREE_FULL_LEAF_PRESERVE_THRESHOLD);
            let preserve_height = if is_small {
                1
            } else {
                options.preserve_height.max(1)
            };
            let min_consecutive_unary = if options.max_consecutive_unary == 0 {
                0
            } else if is_small {
                options.max_consecutive_unary.min(2)
            } else {
                options.max_consecutive_unary.max(preserve_height)
            };

            let compact_options = CompactLinksOptions {
                target_order: Some(options.target_order.max(3)),
                min_depth_to_compact: options.max_depth,
                min_consecutive_unary_to_compact: min_consecutive_unary,
                preserve_height,
                verify: options.verify,
                verify_max_depth: 256,
            };

            let report_if_noop = if probe.max_depth <= 1 {
                Some(BTreeCompactReport {
                    root: tree_root.clone(),
                    before_depth: probe.max_depth,
                    after_depth: probe.max_depth,
                    before_max_consecutive_unary: 0,
                    after_max_consecutive_unary: 0,
                    entry_count: probe.total_entries.unwrap_or(0),
                    nodes_read: probe.nodes_read,
                    kept_subtrees: 1,
                    nodes_written: 0,
                    opaque_verified_subtrees: 0,
                    compacted: false,
                })
            } else {
                let has_threshold = compact_options.min_depth_to_compact > 0
                    || compact_options.min_consecutive_unary_to_compact > 0;
                let depth_exceeded = compact_options.min_depth_to_compact > 0
                    && probe.max_depth > compact_options.min_depth_to_compact;
                let unary_exceeded = compact_options.min_consecutive_unary_to_compact > 0
                    && probe.max_consecutive_unary
                        >= compact_options.min_consecutive_unary_to_compact;
                (has_threshold && !depth_exceeded && !unary_exceeded).then(|| BTreeCompactReport {
                    root: tree_root.clone(),
                    before_depth: probe.max_depth,
                    after_depth: probe.max_depth,
                    before_max_consecutive_unary: probe.max_consecutive_unary,
                    after_max_consecutive_unary: probe.max_consecutive_unary,
                    entry_count: probe.total_entries.unwrap_or(0),
                    nodes_read: probe.nodes_read,
                    kept_subtrees: 0,
                    nodes_written: 0,
                    opaque_verified_subtrees: 0,
                    compacted: false,
                })
            };

            let (report, elapsed_ms) = if let Some(report) = report_if_noop {
                (report, probe_elapsed_ms)
            } else {
                let started = Instant::now();
                let wave_observer = |progress: CompactWaveProgress| {
                    if let Some(callback) = on_wave {
                        callback(index, progress);
                    }
                };
                let report = btree
                    .compact_links_with_progress(
                        &tree_root,
                        compact_options,
                        on_wave.map(|_| &wave_observer as &dyn Fn(CompactWaveProgress)),
                    )
                    .await?;
                (report, probe_elapsed_ms + started.elapsed().as_millis())
            };
            if report.compacted {
                compacted_any = true;
                set_manifest_index_root(&mut next_manifest, index, report.root.clone());
            }
            let entry = NostrIndexTreeCompactReport {
                index,
                report,
                elapsed_ms,
            };
            if let Some(callback) = on_tree {
                callback(&entry);
            }
            trees.push(entry);
        }

        if !compacted_any {
            return Ok(NostrIndexCompactReport {
                root: root.clone(),
                compacted_any: false,
                trees,
            });
        }

        let buffered_writer =
            NostrEventStore::with_options(Arc::clone(&buffered_store), self.options.clone())
                .with_index_read_concurrency(self.index_read_concurrency);
        let new_root = buffered_writer
            .write_manifest(&next_manifest)
            .await?
            .ok_or_else(|| {
                NostrEventStoreError::Validation(
                    "compaction produced empty manifest for non-empty Nostr archive".into(),
                )
            })?;
        buffered_writer.validate_index_root(Some(&new_root)).await?;
        if let Some(expected_metadata_cid) = canonical_metadata_cid {
            let after = buffered_writer.get_canonical_manifest(&new_root).await?;
            if after.metadata_cid != expected_metadata_cid {
                return Err(NostrEventStoreError::Validation(
                    "compaction changed canonical Nostr manifest metadata seal".into(),
                ));
            }
        }

        buffered_store
            .flush()
            .await
            .map_err(|err| NostrEventStoreError::HashTree(HashTreeError::Store(err.to_string())))?;

        Ok(NostrIndexCompactReport {
            root: new_root,
            compacted_any: true,
            trees,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::{DirEntry, HashTree, HashTreeConfig, LinkType, MemoryStore};
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    use crate::{stored_event_from_nostr_sdk_event, ListEventsOptions};

    #[tokio::test]
    async fn compact_index_trees_rebalances_unary_wrapped_manifest_preserving_events_and_seal() {
        let store = Arc::new(MemoryStore::new());
        let events_store = NostrEventStore::new(Arc::clone(&store)).with_index_read_concurrency(4);
        let keys = Keys::generate();

        let mut events = Vec::new();
        // Include kind 0 (replaceable), kind 30023 (parameterized replaceable), and kind 1 with tags
        // so all 9 canonical manifest indexes are populated.
        let e0 = EventBuilder::new(Kind::Metadata, r#"{"name":"alice"}"#)
            .custom_created_at(Timestamp::from(1_700_000_000))
            .sign_with_keys(&keys)
            .unwrap();
        events.push(stored_event_from_nostr_sdk_event(&e0));

        let e_param = EventBuilder::new(Kind::Custom(30023), "article")
            .tag(Tag::identifier("slug-1"))
            .custom_created_at(Timestamp::from(1_700_000_001))
            .sign_with_keys(&keys)
            .unwrap();
        events.push(stored_event_from_nostr_sdk_event(&e_param));

        for i in 0..40u64 {
            let note = EventBuilder::text_note(format!("note {i}"))
                .tag(Tag::hashtag(format!("topic-{i}")))
                .custom_created_at(Timestamp::from(1_700_000_010 + i))
                .sign_with_keys(&keys)
                .unwrap();
            events.push(stored_event_from_nostr_sdk_event(&note));
        }

        let built_root = events_store
            .build(None, events.clone())
            .await
            .unwrap()
            .unwrap();
        let before_canonical = events_store
            .get_canonical_manifest(&built_root)
            .await
            .unwrap();
        let mut skewed_manifest = before_canonical.manifest.clone();

        // Wrap by-time and by-tag in 14 unary internal nodes to mimic historical archive imbalance.
        let ht = HashTree::new(HashTreeConfig::new(Arc::clone(&store)));
        let btree = BTree::new(Arc::clone(&store), BTreeOptions::default());
        for idx in [NostrEventIndex::ByTime, NostrEventIndex::ByTag] {
            let orig = manifest_index_root(&skewed_manifest, idx).unwrap().clone();
            let entries = btree.links_entries(Some(&orig)).await.unwrap();
            let first_escaped = hashtree_index::escape_key(&entries[0].0);
            let count = entries.len() as u64;
            let mut wrapped = orig;
            for _ in 0..14 {
                wrapped = ht
                    .put_directory(vec![DirEntry::from_cid(first_escaped.clone(), &wrapped)
                        .with_size(count)
                        .with_link_type(LinkType::Dir)])
                    .await
                    .unwrap();
            }
            set_manifest_index_root(&mut skewed_manifest, idx, wrapped);
        }
        let skewed_root = events_store
            .write_manifest(&skewed_manifest)
            .await
            .unwrap()
            .unwrap();
        let skewed_canonical = events_store
            .get_canonical_manifest(&skewed_root)
            .await
            .unwrap();
        assert_eq!(skewed_canonical.metadata_cid, before_canonical.metadata_cid);

        let report = events_store
            .compact_index_trees(&skewed_root, NostrIndexCompactOptions::default())
            .await
            .unwrap();
        assert!(report.compacted_any);

        let by_time_report = report
            .trees
            .iter()
            .find(|t| t.index == NostrEventIndex::ByTime)
            .unwrap();
        assert!(by_time_report.report.compacted);
        assert!(by_time_report.report.before_depth >= 15);
        assert!(by_time_report.report.after_depth <= 2);

        let by_tag_report = report
            .trees
            .iter()
            .find(|t| t.index == NostrEventIndex::ByTag)
            .unwrap();
        assert!(by_tag_report.report.compacted);
        assert!(by_tag_report.report.after_depth <= 2);

        let after_canonical = events_store
            .get_canonical_manifest(&report.root)
            .await
            .unwrap();
        assert_eq!(after_canonical.metadata_cid, before_canonical.metadata_cid);

        let listed = events_store
            .list_recent(
                Some(&report.root),
                ListEventsOptions {
                    limit: Some(100),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(listed.len(), events.len());

        // Second run must be a no-op.
        let second = events_store
            .compact_index_trees(&report.root, NostrIndexCompactOptions::default())
            .await
            .unwrap();
        assert!(!second.compacted_any);
        assert_eq!(second.root, report.root);
    }
}
