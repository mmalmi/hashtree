//! One bounded worker queue for independent copy-on-write subtrees, plus
//! unified cross-tree level-wise BFS waves and parallel lock-free node encoding.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const MAX_BATCH_WAVE_NODES: usize = 65_536;

enum UpdatePlan {
    Ready(LinkNodeUpdate),
    Task(BuiltNode, usize, usize),
    Branch(Cid, Vec<BuiltNode>, Vec<usize>),
}

fn is_strictly_sorted_changes(changes: &[(String, Option<Cid>)]) -> bool {
    changes.windows(2).all(|pair| pair[0].0 < pair[1].0)
}

impl<S: Store> BTree<S> {
    pub(super) fn link_child_work(
        entries: Vec<TreeEntry>,
        changes: &[(String, Option<Cid>)],
    ) -> Vec<(BuiltNode, usize, usize)> {
        let len = entries.len();
        let mut work = Vec::with_capacity(len);
        let mut start = 0usize;
        let mut iter = entries.into_iter().peekable();
        while let Some(entry) = iter.next() {
            let end = if start == changes.len() {
                start
            } else if let Some(next) = iter.peek() {
                let key = unescape_key_cow(&next.name);
                start
                    + changes[start..]
                        .partition_point(|(candidate, _)| candidate.as_str() < key.as_ref())
            } else {
                changes.len()
            };
            let cid = entry_cid(&entry);
            let count = stored_link_subtree_count(&entry);
            let first_key = unescape_key_owned(entry.name);
            work.push((
                BuiltNode {
                    first_key,
                    cid,
                    count,
                },
                start,
                end,
            ));
            start = end;
        }
        work
    }

    pub(super) fn children_unchanged(original: &[BuiltNode], updated: &[BuiltNode]) -> bool {
        original.len() == updated.len()
            && original.iter().zip(updated).all(|(old, new)| {
                cid_equals(&old.cid, &new.cid)
                    && old.count == new.count
                    && old.first_key == new.first_key
            })
    }

    pub(super) fn record_replaced_link_node(node: Cid, update: &mut LinkNodeUpdate) {
        // A split can retain the old node verbatim; it must not be reclaimed.
        if !update
            .nodes
            .iter()
            .any(|replacement| replacement.cid == node)
        {
            update.superseded_nodes.push(node);
        }
    }

    /// Apply batches of link changes across multiple independent B-trees in
    /// unified depth-by-depth BFS waves, parallel leaf/internal encoding, and
    /// batched `Store::put_many` flushes.
    ///
    /// Produces bit-for-bit identical roots and deterministic `superseded_nodes`
    /// compared to calling [`Self::update_links_with_superseded`] on each tree.
    pub async fn update_many_links_with_superseded(
        &self,
        jobs: Vec<(Option<Cid>, Vec<(String, Option<Cid>)>)>,
    ) -> Result<Vec<BTreeLinkUpdate>, BTreeError> {
        if jobs.is_empty() {
            return Ok(Vec::new());
        }
        if jobs.len() == 1 || !self.tree.supports_batch_get() {
            let mut out = Vec::with_capacity(jobs.len());
            for (root, changes) in jobs {
                out.push(
                    self.update_links_with_superseded(root.as_ref(), changes)
                        .await?,
                );
            }
            return Ok(out);
        }

        // Normalize/sort only if a caller passed unsorted or duplicate keys.
        let mut normalized_jobs: Vec<(Option<Cid>, Vec<(String, Option<Cid>)>)> = jobs
            .into_iter()
            .map(|(root, changes)| {
                let sorted = if is_strictly_sorted_changes(&changes) {
                    changes
                } else {
                    sort_and_dedup_last_wins(changes)
                };
                (root, sorted)
            })
            .collect();

        let job_count = normalized_jobs.len();
        let mut results: Vec<Option<BTreeLinkUpdate>> = (0..job_count).map(|_| None).collect();
        let mut active_indices: Vec<usize> = Vec::with_capacity(job_count);

        for (idx, (root, changes)) in normalized_jobs.iter_mut().enumerate() {
            if changes.is_empty() {
                results[idx] = Some(BTreeLinkUpdate {
                    root: root.clone(),
                    superseded_nodes: Vec::new(),
                });
            } else if root.is_none() {
                let owned = std::mem::take(changes);
                let built = self
                    .build_links(
                        owned
                            .into_iter()
                            .filter_map(|(key, cid)| cid.map(|cid| (key, cid))),
                    )
                    .await?;
                results[idx] = Some(BTreeLinkUpdate {
                    root: built,
                    superseded_nodes: Vec::new(),
                });
            } else {
                active_indices.push(idx);
            }
        }

        if active_indices.is_empty() {
            return Ok(results
                .into_iter()
                .map(|r| r.expect("job result"))
                .collect());
        }

        // Each active tree owns its own `plans` arena starting with slot 0 = root task.
        let mut tree_plans: Vec<Vec<Option<UpdatePlan>>> = active_indices
            .iter()
            .map(|&job_idx| {
                let (root, changes) = &normalized_jobs[job_idx];
                let root_cid = root.as_ref().expect("active root").clone();
                vec![Some(UpdatePlan::Task(
                    BuiltNode {
                        first_key: String::new(),
                        cid: root_cid,
                        count: None,
                    },
                    0,
                    changes.len(),
                ))]
            })
            .collect();

        let mut branch_levels: Vec<Vec<(usize, usize)>> = Vec::new();
        let mut current_frontier: Vec<(usize, usize)> =
            (0..active_indices.len()).map(|t| (t, 0usize)).collect();

        while !current_frontier.is_empty() {
            let mut expand: Vec<(usize, usize, BuiltNode, usize, usize)> =
                Vec::with_capacity(current_frontier.len());
            for (t, plan_idx) in std::mem::take(&mut current_frontier) {
                if let Some(UpdatePlan::Task(node, start, end)) = tree_plans[t][plan_idx].take() {
                    expand.push((t, plan_idx, node, start, end));
                }
            }
            if expand.is_empty() {
                break;
            }

            let mut wave_entries: Vec<(usize, usize, BuiltNode, usize, usize, Vec<TreeEntry>)> =
                Vec::with_capacity(expand.len());
            if expand.len() == 1 {
                let (t, plan_idx, node, start, end) = expand.pop().unwrap();
                let entries = sort_entries(self.tree.list_directory_required(&node.cid).await?);
                wave_entries.push((t, plan_idx, node, start, end, entries));
            } else {
                let mut iter = expand.into_iter();
                loop {
                    let chunk: Vec<_> = iter.by_ref().take(MAX_BATCH_WAVE_NODES).collect();
                    if chunk.is_empty() {
                        break;
                    }
                    let cids: Vec<Cid> = chunk
                        .iter()
                        .map(|(_, _, node, _, _)| node.cid.clone())
                        .collect();
                    let fetched = self.tree.list_directories_batch(&cids, true).await?;
                    let sorted_batch: Vec<Vec<TreeEntry>> =
                        if fetched.len() >= 32 && self.update_child_concurrency > 1 {
                            let workers = std::thread::available_parallelism()
                                .map(|n| n.get())
                                .unwrap_or(4)
                                .min(self.update_child_concurrency)
                                .min(fetched.len() / 16)
                                .max(1);
                            if workers > 1 {
                                let mut slots: Vec<Option<Vec<TreeEntry>>> =
                                    fetched.into_iter().map(Some).collect();
                                let chunk_len = slots.len().div_ceil(workers);
                                std::thread::scope(|scope| {
                                    for slice in slots.chunks_mut(chunk_len) {
                                        scope.spawn(move || {
                                            for slot in slice.iter_mut() {
                                                if let Some(entries) = slot.take() {
                                                    *slot = Some(sort_entries(entries));
                                                }
                                            }
                                        });
                                    }
                                });
                                slots.into_iter().map(|s| s.unwrap()).collect()
                            } else {
                                fetched.into_iter().map(sort_entries).collect()
                            }
                        } else {
                            fetched.into_iter().map(sort_entries).collect()
                        };
                    for ((t, plan_idx, node, start, end), entries) in
                        chunk.into_iter().zip(sorted_batch)
                    {
                        wave_entries.push((t, plan_idx, node, start, end, entries));
                    }
                }
            }

            let mut level_branches: Vec<(usize, usize)> = Vec::new();
            let mut leaf_tasks: Vec<
                Option<(usize, usize, BuiltNode, usize, usize, Vec<TreeEntry>)>,
            > = Vec::new();

            for (t, plan_idx, node, start, end, entries) in wave_entries {
                if is_leaf_node(&entries) {
                    leaf_tasks.push(Some((t, plan_idx, node, start, end, entries)));
                } else {
                    let changes = &normalized_jobs[active_indices[t]].1;
                    let child_work = Self::link_child_work(entries, &changes[start..end]);
                    let mut original = Vec::with_capacity(child_work.len());
                    let mut children = Vec::with_capacity(child_work.len());
                    for (child, begin, finish) in child_work {
                        original.push(child.clone());
                        let child_idx = tree_plans[t].len();
                        children.push(child_idx);
                        if begin == finish {
                            tree_plans[t].push(Some(UpdatePlan::Ready(LinkNodeUpdate {
                                nodes: vec![child],
                                superseded_nodes: Vec::new(),
                            })));
                        } else {
                            tree_plans[t].push(Some(UpdatePlan::Task(
                                child,
                                start + begin,
                                start + finish,
                            )));
                            current_frontier.push((t, child_idx));
                        }
                    }
                    tree_plans[t][plan_idx] =
                        Some(UpdatePlan::Branch(node.cid, original, children));
                    level_branches.push((t, plan_idx));
                }
            }
            if !level_branches.is_empty() {
                branch_levels.push(level_branches);
            }

            if !leaf_tasks.is_empty() {
                self.execute_multi_tree_leaf_tasks(
                    &normalized_jobs,
                    &active_indices,
                    &mut tree_plans,
                    leaf_tasks,
                )
                .await?;
            }
        }

        // Rebuild internal nodes bottom-up level by level in parallel across all trees.
        for level_branches in branch_levels.into_iter().rev() {
            self.execute_multi_tree_branch_level(&mut tree_plans, level_branches)
                .await?;
        }

        for (t, &job_idx) in active_indices.iter().enumerate() {
            let Some(UpdatePlan::Ready(update)) = tree_plans[t][0].take() else {
                unreachable!("root plan must be ready");
            };
            let new_root = self.finish_link_node_updates(update.nodes).await?;
            results[job_idx] = Some(BTreeLinkUpdate {
                root: new_root,
                superseded_nodes: update.superseded_nodes,
            });
        }

        Ok(results
            .into_iter()
            .map(|r| r.expect("job result"))
            .collect())
    }

    async fn execute_multi_tree_leaf_tasks(
        &self,
        normalized_jobs: &[(Option<Cid>, Vec<(String, Option<Cid>)>)],
        active_indices: &[usize],
        tree_plans: &mut [Vec<Option<UpdatePlan>>],
        mut leaf_tasks: Vec<Option<(usize, usize, BuiltNode, usize, usize, Vec<TreeEntry>)>>,
    ) -> Result<(), BTreeError> {
        type LeafBatchOutput = (
            Vec<(usize, usize, LinkNodeUpdate, Vec<(usize, Vec<DirEntry>)>)>,
            Vec<(Hash, Vec<u8>)>,
        );
        let run_one = |task: (usize, usize, BuiltNode, usize, usize, Vec<TreeEntry>)| -> Result<
            (
                usize,
                usize,
                LinkNodeUpdate,
                Vec<(Hash, Vec<u8>)>,
                Vec<(usize, Vec<DirEntry>)>,
            ),
            BTreeError,
        > {
            let (t, plan_idx, node, start, end, entries) = task;
            let changes = &normalized_jobs[active_indices[t]].1;
            let (nodes, blobs, fallbacks) =
                self.prepare_update_link_leaf(&node.cid, entries, &changes[start..end])?;
            let mut update = LinkNodeUpdate {
                nodes,
                superseded_nodes: Vec::new(),
            };
            if fallbacks.is_empty() {
                Self::record_replaced_link_node(node.cid, &mut update);
            } else {
                // Defer replaced check until fallback CIDs are resolved below.
                update.superseded_nodes.push(node.cid);
            }
            Ok((t, plan_idx, update, blobs, fallbacks))
        };

        let mut all_blobs: Vec<(Hash, Vec<u8>)> = Vec::with_capacity(leaf_tasks.len());
        if leaf_tasks.len() >= 16 && self.update_child_concurrency > 1 {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(self.update_child_concurrency)
                .min(leaf_tasks.len())
                .max(2);
            let chunk_len = leaf_tasks.len().div_ceil(workers);
            let parts: Vec<Result<LeafBatchOutput, BTreeError>> = std::thread::scope(|scope| {
                let handles: Vec<_> = leaf_tasks
                    .chunks_mut(chunk_len)
                    .map(|slice| {
                        scope.spawn(move || {
                            let mut local_updates = Vec::with_capacity(slice.len());
                            let mut local_blobs = Vec::with_capacity(slice.len());
                            for slot in slice.iter_mut() {
                                if let Some(task) = slot.take() {
                                    let (t, plan_idx, update, blobs, fallbacks) = run_one(task)?;
                                    local_blobs.extend(blobs);
                                    local_updates.push((t, plan_idx, update, fallbacks));
                                }
                            }
                            Ok::<_, BTreeError>((local_updates, local_blobs))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                    .collect()
            });
            for part in parts {
                let (updates, blobs) = part?;
                all_blobs.extend(blobs);
                for (t, plan_idx, mut update, fallbacks) in updates {
                    if !fallbacks.is_empty() {
                        let old_cid = update.superseded_nodes.pop().expect("deferred old cid");
                        for (slot, dir_entries) in fallbacks {
                            update.nodes[slot].cid = self.tree.put_directory(dir_entries).await?;
                        }
                        Self::record_replaced_link_node(old_cid, &mut update);
                    }
                    tree_plans[t][plan_idx] = Some(UpdatePlan::Ready(update));
                }
            }
        } else {
            for slot in leaf_tasks.iter_mut() {
                if let Some(task) = slot.take() {
                    let (t, plan_idx, mut update, blobs, fallbacks) = run_one(task)?;
                    all_blobs.extend(blobs);
                    if !fallbacks.is_empty() {
                        let old_cid = update.superseded_nodes.pop().expect("deferred old cid");
                        for (slot_idx, dir_entries) in fallbacks {
                            update.nodes[slot_idx].cid =
                                self.tree.put_directory(dir_entries).await?;
                        }
                        Self::record_replaced_link_node(old_cid, &mut update);
                    }
                    tree_plans[t][plan_idx] = Some(UpdatePlan::Ready(update));
                }
            }
        }
        if !all_blobs.is_empty() {
            self.store
                .put_many(all_blobs)
                .await
                .map_err(|e| BTreeError::HashTree(HashTreeError::Store(e.to_string())))?;
        }
        Ok(())
    }

    async fn execute_multi_tree_branch_level(
        &self,
        tree_plans: &mut [Vec<Option<UpdatePlan>>],
        level_branches: Vec<(usize, usize)>,
    ) -> Result<(), BTreeError> {
        let mut work: Vec<Option<(usize, usize, Cid, Vec<BuiltNode>, LinkNodeUpdate)>> =
            Vec::with_capacity(level_branches.len());

        for (t, plan_idx) in level_branches {
            let Some(UpdatePlan::Branch(node_cid, original, children)) =
                tree_plans[t][plan_idx].take()
            else {
                unreachable!("expected Branch plan");
            };
            let mut assembled = LinkNodeUpdate::default();
            for child_idx in children {
                let Some(UpdatePlan::Ready(result)) = tree_plans[t][child_idx].take() else {
                    unreachable!("child plan must be ready before parent");
                };
                assembled.nodes.extend(result.nodes);
                assembled.superseded_nodes.extend(result.superseded_nodes);
            }
            if original.len() >= 2
                && original.len() <= self.max_keys
                && Self::children_unchanged(&original, &assembled.nodes)
            {
                let count = original.iter().map(|child| child.count).sum();
                assembled.nodes = vec![BuiltNode {
                    first_key: original.into_iter().next().unwrap().first_key,
                    cid: node_cid.clone(),
                    count,
                }];
                Self::record_replaced_link_node(node_cid, &mut assembled);
                tree_plans[t][plan_idx] = Some(UpdatePlan::Ready(assembled));
            } else {
                work.push(Some((t, plan_idx, node_cid, original, assembled)));
            }
        }

        if work.is_empty() {
            return Ok(());
        }

        let mut all_blobs: Vec<(Hash, Vec<u8>)> = Vec::with_capacity(work.len());
        if work.len() >= 16 && self.update_child_concurrency > 1 {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(self.update_child_concurrency)
                .min(work.len())
                .max(2);
            let chunk_len = work.len().div_ceil(workers);
            type BranchBatchOutput = (
                Vec<(
                    usize,
                    usize,
                    Cid,
                    LinkNodeUpdate,
                    Vec<(usize, Vec<DirEntry>)>,
                )>,
                Vec<(Hash, Vec<u8>)>,
            );
            let parts: Vec<Result<BranchBatchOutput, BTreeError>> = std::thread::scope(|scope| {
                let handles: Vec<_> = work
                    .chunks_mut(chunk_len)
                    .map(|slice| {
                        scope.spawn(move || {
                            let mut local_updates = Vec::with_capacity(slice.len());
                            let mut local_blobs = Vec::with_capacity(slice.len());
                            for slot in slice.iter_mut() {
                                if let Some((t, plan_idx, node_cid, _original, mut assembled)) =
                                    slot.take()
                                {
                                    let child_nodes = std::mem::take(&mut assembled.nodes);
                                    let (nodes, blobs, fallbacks) =
                                        self.prepare_link_node_level(child_nodes)?;
                                    assembled.nodes = nodes;
                                    local_blobs.extend(blobs);
                                    local_updates
                                        .push((t, plan_idx, node_cid, assembled, fallbacks));
                                }
                            }
                            Ok::<_, BTreeError>((local_updates, local_blobs))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                    .collect()
            });
            for part in parts {
                let (updates, blobs) = part?;
                all_blobs.extend(blobs);
                for (t, plan_idx, node_cid, mut assembled, fallbacks) in updates {
                    for (slot_idx, dir_entries) in fallbacks {
                        assembled.nodes[slot_idx].cid =
                            self.tree.put_directory(dir_entries).await?;
                    }
                    Self::record_replaced_link_node(node_cid, &mut assembled);
                    tree_plans[t][plan_idx] = Some(UpdatePlan::Ready(assembled));
                }
            }
        } else {
            for slot in work.iter_mut() {
                if let Some((t, plan_idx, node_cid, _original, mut assembled)) = slot.take() {
                    let child_nodes = std::mem::take(&mut assembled.nodes);
                    let (nodes, blobs, fallbacks) = self.prepare_link_node_level(child_nodes)?;
                    assembled.nodes = nodes;
                    all_blobs.extend(blobs);
                    for (slot_idx, dir_entries) in fallbacks {
                        assembled.nodes[slot_idx].cid =
                            self.tree.put_directory(dir_entries).await?;
                    }
                    Self::record_replaced_link_node(node_cid, &mut assembled);
                    tree_plans[t][plan_idx] = Some(UpdatePlan::Ready(assembled));
                }
            }
        }

        if !all_blobs.is_empty() {
            self.store
                .put_many(all_blobs)
                .await
                .map_err(|e| BTreeError::HashTree(HashTreeError::Store(e.to_string())))?;
        }
        Ok(())
    }

    pub(super) async fn update_link_children_parallel(
        &self,
        work: Vec<(BuiltNode, usize, usize)>,
        changes: &[(String, Option<Cid>)],
    ) -> Result<LinkNodeUpdate, BTreeError> {
        fn plan(node: BuiltNode, start: usize, end: usize) -> UpdatePlan {
            if start == end {
                UpdatePlan::Ready(LinkNodeUpdate {
                    nodes: vec![node],
                    superseded_nodes: Vec::new(),
                })
            } else {
                UpdatePlan::Task(node, start, end)
            }
        }
        let root_count = work.len();
        let mut plans = work
            .into_iter()
            .map(|(node, start, end)| Some(plan(node, start, end)))
            .collect::<Vec<_>>();
        let batch_get = self.tree.supports_batch_get();
        let target = if batch_get {
            0
        } else {
            changes
                .len()
                .div_ceil(self.update_child_concurrency.saturating_mul(4))
                .max(1)
        };
        let mut branch_levels: Vec<Vec<usize>> = Vec::new();
        let mut current_frontier: Vec<usize> = (0..plans.len()).collect();
        // Expand oversized ranges in parallel waves, remembering their original
        // boundaries and depth levels so rebuilding preserves exact nodes, roots
        // and superseded-node order while parallelizing bottom-up rebuilds.
        loop {
            let mut expand = Vec::new();
            for index in std::mem::take(&mut current_frontier) {
                if matches!(plans[index], Some(UpdatePlan::Task(_, start, end)) if end - start > target)
                {
                    let Some(UpdatePlan::Task(node, start, end)) = plans[index].take() else {
                        unreachable!()
                    };
                    expand.push((index, node, start, end));
                }
            }
            if expand.is_empty() {
                break;
            }
            let wave_entries: Vec<(usize, BuiltNode, usize, usize, Vec<TreeEntry>)> =
                if expand.len() == 1 {
                    let (index, node, start, end) = expand.pop().unwrap();
                    let entries = sort_entries(self.tree.list_directory_required(&node.cid).await?);
                    vec![(index, node, start, end, entries)]
                } else if batch_get {
                    let mut out = Vec::with_capacity(expand.len());
                    let mut iter = expand.into_iter();
                    loop {
                        let chunk: Vec<_> = iter.by_ref().take(MAX_BATCH_WAVE_NODES).collect();
                        if chunk.is_empty() {
                            break;
                        }
                        let cids: Vec<Cid> = chunk
                            .iter()
                            .map(|(_, node, _, _)| node.cid.clone())
                            .collect();
                        let fetched = self.tree.list_directories_batch(&cids, true).await?;
                        for ((index, node, start, end), entries) in chunk.into_iter().zip(fetched) {
                            out.push((index, node, start, end, sort_entries(entries)));
                        }
                    }
                    out
                } else {
                    // Dispatch wave reads in ascending content-hash order for LMDB locality,
                    // while placing decoded entries back at their original wave positions.
                    let mut order: Vec<usize> = (0..expand.len()).collect();
                    order.sort_unstable_by_key(|&pos| expand[pos].1.cid.hash);
                    let next_expand = AtomicUsize::new(0);
                    let fetched = std::thread::scope(|scope| {
                        let handles = (0..self.update_child_concurrency.min(expand.len()))
                            .map(|_| {
                                let next_expand = &next_expand;
                                let expand = &expand;
                                let order = &order;
                                scope.spawn(move || {
                                    let mut local = Vec::new();
                                    while let Some(&pos) =
                                        order.get(next_expand.fetch_add(1, Ordering::Relaxed))
                                    {
                                        let entries = sort_entries(futures::executor::block_on(
                                            self.tree.list_directory_required(&expand[pos].1.cid),
                                        )?);
                                        local.push((pos, entries));
                                    }
                                    Ok::<_, BTreeError>(local)
                                })
                            })
                            .collect::<Vec<_>>();
                        let results = handles
                            .into_iter()
                            .map(|handle| {
                                handle
                                    .join()
                                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                            })
                            .collect::<Vec<_>>();
                        let mut by_pos: Vec<Option<Vec<TreeEntry>>> = vec![None; expand.len()];
                        for result in results {
                            for (pos, entries) in result? {
                                by_pos[pos] = Some(entries);
                            }
                        }
                        Ok::<_, BTreeError>(by_pos)
                    })?;
                    expand
                        .into_iter()
                        .zip(fetched)
                        .map(|((index, node, start, end), entries)| {
                            (index, node, start, end, entries.expect("expanded entries"))
                        })
                        .collect()
                };
            let mut leaf_tasks: Vec<Option<(usize, BuiltNode, usize, usize, Vec<TreeEntry>)>> =
                Vec::new();
            let mut level_branches: Vec<usize> = Vec::new();
            for (index, node, start, end, entries) in wave_entries {
                if is_leaf_node(&entries) {
                    leaf_tasks.push(Some((index, node, start, end, entries)));
                } else {
                    let child_work = Self::link_child_work(entries, &changes[start..end]);
                    let mut original = Vec::with_capacity(child_work.len());
                    let mut children = Vec::with_capacity(child_work.len());
                    for (child, begin, finish) in child_work {
                        original.push(child.clone());
                        let child_idx = plans.len();
                        children.push(child_idx);
                        let p = plan(child, start + begin, start + finish);
                        let is_task = matches!(p, UpdatePlan::Task(_, _, _));
                        plans.push(Some(p));
                        if is_task {
                            current_frontier.push(child_idx);
                        }
                    }
                    plans[index] = Some(UpdatePlan::Branch(node.cid, original, children));
                    level_branches.push(index);
                }
            }
            if !level_branches.is_empty() {
                branch_levels.push(level_branches);
            }
            if !leaf_tasks.is_empty() {
                let mut all_blobs: Vec<(Hash, Vec<u8>)> = Vec::with_capacity(leaf_tasks.len());
                if leaf_tasks.len() >= 16 && self.update_child_concurrency > 1 {
                    let workers = std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(4)
                        .min(self.update_child_concurrency)
                        .min(leaf_tasks.len())
                        .max(2);
                    let chunk_len = leaf_tasks.len().div_ceil(workers);
                    type SingleLeafOut = (
                        Vec<(usize, Cid, LinkNodeUpdate, Vec<(usize, Vec<DirEntry>)>)>,
                        Vec<(Hash, Vec<u8>)>,
                    );
                    let leaf_results: Vec<Result<SingleLeafOut, BTreeError>> =
                        std::thread::scope(|scope| {
                            let handles = leaf_tasks
                                .chunks_mut(chunk_len)
                                .map(|slice| {
                                    scope.spawn(move || {
                                        let mut local = Vec::with_capacity(slice.len());
                                        let mut local_blobs = Vec::with_capacity(slice.len());
                                        for slot in slice.iter_mut() {
                                            if let Some((index, node, start, end, entries)) =
                                                slot.take()
                                            {
                                                let (nodes, blobs, fallbacks) = self
                                                    .prepare_update_link_leaf(
                                                        &node.cid,
                                                        entries,
                                                        &changes[start..end],
                                                    )?;
                                                local_blobs.extend(blobs);
                                                let result = LinkNodeUpdate {
                                                    nodes,
                                                    superseded_nodes: Vec::new(),
                                                };
                                                local.push((index, node.cid, result, fallbacks));
                                            }
                                        }
                                        Ok::<_, BTreeError>((local, local_blobs))
                                    })
                                })
                                .collect::<Vec<_>>();
                            handles
                                .into_iter()
                                .map(|h| {
                                    h.join()
                                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                                })
                                .collect()
                        });
                    for part in leaf_results {
                        let (updates, blobs) = part?;
                        all_blobs.extend(blobs);
                        for (index, old_cid, mut result, fallbacks) in updates {
                            for (slot_idx, dir_entries) in fallbacks {
                                result.nodes[slot_idx].cid =
                                    self.tree.put_directory(dir_entries).await?;
                            }
                            Self::record_replaced_link_node(old_cid, &mut result);
                            plans[index] = Some(UpdatePlan::Ready(result));
                        }
                    }
                } else {
                    for slot in leaf_tasks.iter_mut() {
                        if let Some((index, node, start, end, entries)) = slot.take() {
                            let (nodes, blobs, fallbacks) = self.prepare_update_link_leaf(
                                &node.cid,
                                entries,
                                &changes[start..end],
                            )?;
                            all_blobs.extend(blobs);
                            let mut result = LinkNodeUpdate {
                                nodes,
                                superseded_nodes: Vec::new(),
                            };
                            for (slot_idx, dir_entries) in fallbacks {
                                result.nodes[slot_idx].cid =
                                    self.tree.put_directory(dir_entries).await?;
                            }
                            Self::record_replaced_link_node(node.cid, &mut result);
                            plans[index] = Some(UpdatePlan::Ready(result));
                        }
                    }
                }
                if !all_blobs.is_empty() {
                    self.store
                        .put_many(all_blobs)
                        .await
                        .map_err(|e| BTreeError::HashTree(HashTreeError::Store(e.to_string())))?;
                }
            }
        }
        let mut jobs = plans
            .iter()
            .enumerate()
            .filter_map(|(index, plan)| match plan {
                Some(UpdatePlan::Task(node, start, end)) => {
                    Some((index, node.cid.clone(), *start, *end))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if !jobs.is_empty() {
            // Start largest subtrees first so small tasks fill the tail cleanly,
            // and sweep equal-size subtrees in ascending content-hash order for LMDB locality.
            jobs.sort_unstable_by_key(|(_, cid, start, end)| {
                (std::cmp::Reverse(end - start), cid.hash)
            });
            let next = AtomicUsize::new(0);
            let results = std::thread::scope(|scope| {
                let handles = (0..self.update_child_concurrency.min(jobs.len()))
                    .map(|_| {
                        let jobs = &jobs;
                        let next = &next;
                        scope.spawn(move || {
                            let mut results = Vec::new();
                            while let Some((index, node, start, end)) =
                                jobs.get(next.fetch_add(1, Ordering::Relaxed))
                            {
                                let result = futures::executor::block_on(self.update_link_node(
                                    node.clone(),
                                    &changes[*start..*end],
                                    false,
                                ))?;
                                results.push((*index, result));
                            }
                            Ok::<_, BTreeError>(results)
                        })
                    })
                    .collect::<Vec<_>>();
                // Join every worker even on a missing node or other error.
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
                    .collect::<Vec<_>>()
            });
            for result in results {
                for (index, update) in result? {
                    plans[index] = Some(UpdatePlan::Ready(update));
                }
            }
        }
        // Rebuild internal nodes bottom-up one depth level at a time in parallel,
        // preserving exact child merge order and deterministic superseded-node order.
        let mut wrapped = vec![plans];
        for level in branch_levels.into_iter().rev() {
            let level_pairs: Vec<(usize, usize)> = level.into_iter().map(|idx| (0, idx)).collect();
            self.execute_multi_tree_branch_level(&mut wrapped, level_pairs)
                .await?;
        }
        let mut plans = wrapped.pop().unwrap();
        let mut update = LinkNodeUpdate::default();
        for plan in &mut plans[..root_count] {
            let Some(UpdatePlan::Ready(result)) = plan.take() else {
                unreachable!();
            };
            update.nodes.extend(result.nodes);
            update.superseded_nodes.extend(result.superseded_nodes);
        }
        Ok(update)
    }
}
