//! One bounded worker queue for independent copy-on-write subtrees.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

enum UpdatePlan {
    Ready(LinkNodeUpdate),
    Task(BuiltNode, usize, usize),
    Branch(Cid, Vec<BuiltNode>, Vec<usize>),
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
        // Expand oversized ranges in parallel waves, remembering their original
        // boundaries so rebuilding preserves exact nodes, roots and superseded-node order.
        loop {
            let mut expand = Vec::new();
            for (index, slot) in plans.iter_mut().enumerate() {
                if matches!(slot, Some(UpdatePlan::Task(_, start, end)) if *end - *start > target) {
                    let Some(UpdatePlan::Task(node, start, end)) = slot.take() else {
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
                    const MAX_BATCH_WAVE_NODES: usize = 8192;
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
            let mut leaf_tasks = Vec::new();
            for (index, node, start, end, entries) in wave_entries {
                if is_leaf_node(&entries) {
                    leaf_tasks.push((index, node, start, end, entries));
                } else {
                    let child_work = Self::link_child_work(entries, &changes[start..end]);
                    let mut original = Vec::with_capacity(child_work.len());
                    let mut children = Vec::with_capacity(child_work.len());
                    for (child, begin, finish) in child_work {
                        original.push(child.clone());
                        children.push(plans.len());
                        plans.push(Some(plan(child, start + begin, start + finish)));
                    }
                    plans[index] = Some(UpdatePlan::Branch(node.cid, original, children));
                }
            }
            if leaf_tasks.len() >= 16 && self.update_child_concurrency > 1 {
                let workers = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
                    .min(self.update_child_concurrency)
                    .min(leaf_tasks.len())
                    .max(2);
                let next_leaf = AtomicUsize::new(0);
                let leaf_results: Vec<Result<Vec<(usize, LinkNodeUpdate)>, BTreeError>> =
                    std::thread::scope(|scope| {
                        let next_leaf = &next_leaf;
                        let leaf_tasks = &leaf_tasks;
                        let handles = (0..workers)
                            .map(|_| {
                                scope.spawn(move || {
                                    let mut local = Vec::new();
                                    while let Some((index, node, start, end, entries)) =
                                        leaf_tasks.get(next_leaf.fetch_add(1, Ordering::Relaxed))
                                    {
                                        let mut result = LinkNodeUpdate {
                                            nodes: futures::executor::block_on(
                                                self.update_link_leaf(
                                                    &node.cid,
                                                    entries.clone(),
                                                    &changes[*start..*end],
                                                ),
                                            )?,
                                            superseded_nodes: Vec::new(),
                                        };
                                        Self::record_replaced_link_node(
                                            node.cid.clone(),
                                            &mut result,
                                        );
                                        local.push((*index, result));
                                    }
                                    Ok(local)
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
                    for (index, result) in part? {
                        plans[index] = Some(UpdatePlan::Ready(result));
                    }
                }
            } else {
                for (index, node, start, end, entries) in leaf_tasks {
                    let mut result = LinkNodeUpdate {
                        nodes: self
                            .update_link_leaf(&node.cid, entries, &changes[start..end])
                            .await?,
                        superseded_nodes: Vec::new(),
                    };
                    Self::record_replaced_link_node(node.cid, &mut result);
                    plans[index] = Some(UpdatePlan::Ready(result));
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
        fn take_ready(plan: &mut Option<UpdatePlan>) -> LinkNodeUpdate {
            match plan.take() {
                Some(UpdatePlan::Ready(update)) => update,
                _ => unreachable!(),
            }
        }
        // Descendants are appended after parents. Rebuild bottom-up, but merge
        // each parent's children in their original order, exactly as serial.
        for index in (0..plans.len()).rev() {
            if matches!(plans[index], Some(UpdatePlan::Branch(_, _, _))) {
                let Some(UpdatePlan::Branch(node, original, children)) = plans[index].take() else {
                    unreachable!()
                };
                let mut update = LinkNodeUpdate::default();
                for child in children {
                    let result = take_ready(&mut plans[child]);
                    update.nodes.extend(result.nodes);
                    update.superseded_nodes.extend(result.superseded_nodes);
                }
                update.nodes = if original.len() >= 2
                    && original.len() <= self.max_keys
                    && Self::children_unchanged(&original, &update.nodes)
                {
                    let count = original.iter().map(|child| child.count).sum();
                    vec![BuiltNode {
                        first_key: original.into_iter().next().unwrap().first_key,
                        cid: node.clone(),
                        count,
                    }]
                } else {
                    self.create_link_node_level(update.nodes).await?
                };
                Self::record_replaced_link_node(node, &mut update);
                plans[index] = Some(UpdatePlan::Ready(update));
            }
        }
        let mut update = LinkNodeUpdate::default();
        for plan in &mut plans[..root_count] {
            let result = take_ready(plan);
            update.nodes.extend(result.nodes);
            update.superseded_nodes.extend(result.superseded_nodes);
        }
        Ok(update)
    }
}
