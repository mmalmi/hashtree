//! Required multi-key lookup: visit each relevant immutable branch once.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const PARALLEL_READ_MIN_KEYS: usize = 2;

enum LookupStep {
    Found(BTreeMap<String, Cid>),
    Children(Vec<(Cid, usize, usize)>),
}

impl<S: Store> BTree<S> {
    async fn lookup_step(
        &self,
        root: &Cid,
        keys: &[String],
        required: bool,
    ) -> Result<LookupStep, BTreeError> {
        let entries = sort_entries(if required {
            self.tree.list_directory_required(root).await?
        } else {
            self.tree.list_directory(root).await?
        });
        if required {
            validate_required_link_node(&entries)?;
        }
        if is_leaf_node(&entries) {
            let mut found = BTreeMap::new();
            collect_leaf_links(&entries, keys, &mut found);
            return Ok(LookupStep::Found(found));
        }
        Ok(LookupStep::Children(partition_lookup_children(
            &entries, keys,
        )))
    }

    pub(super) fn get_links_recursive<'a>(
        &'a self,
        root: Cid,
        keys: &'a [String],
        required: bool,
        parallel: bool,
    ) -> BTreeFuture<'a, BTreeMap<String, Cid>> {
        Box::pin(async move {
            let mut found = BTreeMap::new();
            self.get_links_into(root, keys, required, parallel, &mut found)
                .await?;
            Ok(found)
        })
    }

    fn get_links_into<'a>(
        &'a self,
        root: Cid,
        keys: &'a [String],
        required: bool,
        parallel: bool,
        found: &'a mut BTreeMap<String, Cid>,
    ) -> BTreeFuture<'a, ()> {
        Box::pin(async move {
            let entries = sort_entries(if required {
                self.tree.list_directory_required(&root).await?
            } else {
                self.tree.list_directory(&root).await?
            });
            if required {
                validate_required_link_node(&entries)?;
            }
            if is_leaf_node(&entries) {
                collect_leaf_links(&entries, keys, found);
                return Ok(());
            }
            let work = partition_lookup_children(&entries, keys);
            if parallel
                && self.read_child_concurrency > 1
                && keys.len() >= PARALLEL_READ_MIN_KEYS
                && work.len() > 1
            {
                let parallel_found = self.lookup_children_parallel(work, keys, required).await?;
                found.extend(parallel_found);
                return Ok(());
            }
            for (cid, start, end) in work {
                self.get_links_into(cid, &keys[start..end], required, parallel, found)
                    .await?;
            }
            Ok(())
        })
    }

    /// Look up sorted keys across multiple independent B-tree roots in unified
    /// depth-by-depth BFS waves (`list_directories_batch`), minimizing backing
    /// store sweeps across queries such as `by-id` + `replaceable` + `parameterized`.
    pub async fn get_many_tree_links(
        &self,
        queries: Vec<(Option<Cid>, Vec<String>)>,
        required: bool,
    ) -> Result<Vec<BTreeMap<String, Cid>>, BTreeError> {
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        let normalized: Vec<(Option<Cid>, Vec<String>)> = queries
            .into_iter()
            .map(|(root, mut keys)| {
                if keys.len() > 1 {
                    if !keys.windows(2).all(|w| w[0] < w[1]) {
                        keys.sort_unstable();
                        keys.dedup();
                    }
                }
                (root, keys)
            })
            .collect();

        if !self.tree.supports_batch_get() {
            let mut out = Vec::with_capacity(normalized.len());
            for (root, keys) in normalized {
                let map = if let Some(root_cid) = root {
                    if keys.is_empty() {
                        BTreeMap::new()
                    } else {
                        self.get_links_recursive(root_cid, &keys, required, true)
                            .await?
                    }
                } else {
                    BTreeMap::new()
                };
                out.push(map);
            }
            return Ok(out);
        }

        const MAX_BATCH_WAVE_NODES: usize = 65_536;
        let mut results: Vec<BTreeMap<String, Cid>> =
            (0..normalized.len()).map(|_| BTreeMap::new()).collect();
        let mut work: Vec<(usize, Cid, usize, usize)> = Vec::new();
        for (q_idx, (root, keys)) in normalized.iter().enumerate() {
            if let Some(root_cid) = root {
                if !keys.is_empty() {
                    work.push((q_idx, root_cid.clone(), 0, keys.len()));
                }
            }
        }
        while !work.is_empty() {
            let wave = std::mem::take(&mut work);
            for chunk in wave.chunks(MAX_BATCH_WAVE_NODES) {
                let cids: Vec<Cid> = chunk.iter().map(|(_, cid, _, _)| cid.clone()).collect();
                let batch_entries = self.tree.list_directories_batch(&cids, required).await?;
                for ((q_idx, _, start, end), raw_entries) in chunk.iter().zip(batch_entries) {
                    let entries = sort_entries(raw_entries);
                    if required {
                        validate_required_link_node(&entries)?;
                    }
                    let keys = &normalized[*q_idx].1[*start..*end];
                    if is_leaf_node(&entries) {
                        collect_leaf_links(&entries, keys, &mut results[*q_idx]);
                    } else {
                        for (child_cid, begin, finish) in partition_lookup_children(&entries, keys)
                        {
                            work.push((*q_idx, child_cid, start + begin, start + finish));
                        }
                    }
                }
            }
        }
        Ok(results)
    }

    async fn lookup_children_parallel(
        &self,
        mut work: Vec<(Cid, usize, usize)>,
        keys: &[String],
        required: bool,
    ) -> Result<BTreeMap<String, Cid>, BTreeError> {
        if self.tree.supports_batch_get() {
            const MAX_BATCH_WAVE_NODES: usize = 65_536;
            let mut found = BTreeMap::new();
            while !work.is_empty() {
                let wave = std::mem::take(&mut work);
                for chunk in wave.chunks(MAX_BATCH_WAVE_NODES) {
                    let cids: Vec<Cid> = chunk.iter().map(|(cid, _, _)| cid.clone()).collect();
                    let batch_entries = self.tree.list_directories_batch(&cids, required).await?;
                    for ((_, start, end), raw_entries) in chunk.iter().zip(batch_entries) {
                        let entries = sort_entries(raw_entries);
                        if required {
                            validate_required_link_node(&entries)?;
                        }
                        if is_leaf_node(&entries) {
                            collect_leaf_links(&entries, &keys[*start..*end], &mut found);
                        } else {
                            for (child_cid, begin, finish) in
                                partition_lookup_children(&entries, &keys[*start..*end])
                            {
                                work.push((child_cid, start + begin, start + finish));
                            }
                        }
                    }
                }
            }
            return Ok(found);
        }

        // Split oversized ranges in parallel waves before assigning workers so
        // skewed subtrees (e.g. a two-child root) saturate all workers without
        // tail stragglers. Each expanded node is removed so none is read twice.
        let target_keys = keys
            .len()
            .div_ceil(self.read_child_concurrency.saturating_mul(4))
            .max(1);
        let mut found = BTreeMap::new();
        loop {
            let mut expand = Vec::new();
            let mut idx = 0;
            while idx < work.len() {
                let (_, start, end) = work[idx];
                if end - start > target_keys {
                    expand.push(work.swap_remove(idx));
                } else {
                    idx += 1;
                }
            }
            if expand.is_empty() {
                break;
            }
            let wave_steps: Vec<(usize, LookupStep)> = if expand.len() == 1 {
                let (cid, start, end) = &expand[0];
                vec![(
                    *start,
                    self.lookup_step(cid, &keys[*start..*end], required).await?,
                )]
            } else {
                // Walk key-ordered stores (e.g. LMDB) monotonically by content hash.
                expand.sort_unstable_by_key(|(cid, _, _)| cid.hash);
                let next_expand = AtomicUsize::new(0);
                std::thread::scope(|scope| {
                    let handles = (0..self.read_child_concurrency.min(expand.len()))
                        .map(|_| {
                            let next_expand = &next_expand;
                            let expand = &expand;
                            scope.spawn(move || {
                                let mut local = Vec::new();
                                while let Some((cid, start, end)) =
                                    expand.get(next_expand.fetch_add(1, Ordering::Relaxed))
                                {
                                    let step = futures::executor::block_on(self.lookup_step(
                                        cid,
                                        &keys[*start..*end],
                                        required,
                                    ))?;
                                    local.push((*start, step));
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
                    let mut all = Vec::with_capacity(expand.len());
                    for result in results {
                        all.extend(result?);
                    }
                    Ok::<_, BTreeError>(all)
                })?
            };
            for (start, step) in wave_steps {
                match step {
                    LookupStep::Found(links) => found.extend(links),
                    LookupStep::Children(children) => work.extend(
                        children
                            .into_iter()
                            .map(|(cid, begin, end)| (cid, start + begin, start + end)),
                    ),
                }
            }
        }
        // Dispatch largest remaining subtrees first so tiny leaves fill the tail,
        // and order equal-size subtrees by content hash for LMDB locality.
        work.sort_unstable_by_key(|(cid, start, end)| (std::cmp::Reverse(end - start), cid.hash));
        // Local Store futures perform blocking reads. Scoped OS workers overlap
        // those reads; async-only fanout on one executor cannot. Queue only
        // relevant branches and disable recursive fanout inside each worker.
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let handles = (0..self.read_child_concurrency.min(work.len()))
                .map(|_| {
                    let next = &next;
                    let work = &work;
                    scope.spawn(move || {
                        let mut found = BTreeMap::new();
                        while let Some((cid, start, end)) =
                            work.get(next.fetch_add(1, Ordering::Relaxed))
                        {
                            futures::executor::block_on(self.get_links_into(
                                cid.clone(),
                                &keys[*start..*end],
                                required,
                                false,
                                &mut found,
                            ))?;
                        }
                        Ok::<_, BTreeError>(found)
                    })
                })
                .collect::<Vec<_>>();
            // Join on success and error: a failed branch must never return a
            // partial map or leave detached reads behind.
            let results = handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect::<Vec<_>>();
            for result in results {
                found.extend(result?);
            }
            Ok(found)
        })
    }

    /// Collect which sorted keys exist in a string-value tree without reading
    /// any value blobs.
    pub(super) fn existing_blob_keys_into<'a>(
        &'a self,
        root: Cid,
        keys: &'a [String],
        found: &'a mut BTreeSet<String>,
    ) -> BTreeFuture<'a, ()> {
        Box::pin(async move {
            let entries = sort_entries(self.tree.list_directory(&root).await?);
            if is_leaf_node(&entries) {
                let mut entry_idx = 0usize;
                for key in keys {
                    while entry_idx < entries.len() {
                        let entry_key = unescape_key_cow(&entries[entry_idx].name);
                        match entry_key.as_ref().cmp(key.as_str()) {
                            std::cmp::Ordering::Less => entry_idx += 1,
                            std::cmp::Ordering::Equal => {
                                if entries[entry_idx].link_type == LinkType::Blob {
                                    found.insert(key.clone());
                                }
                                entry_idx += 1;
                                break;
                            }
                            std::cmp::Ordering::Greater => break,
                        }
                    }
                }
                return Ok(());
            }
            for (cid, start, end) in partition_lookup_children(&entries, keys) {
                self.existing_blob_keys_into(cid, &keys[start..end], found)
                    .await?;
            }
            Ok(())
        })
    }
}

fn collect_leaf_links(entries: &[TreeEntry], keys: &[String], found: &mut BTreeMap<String, Cid>) {
    if entries.is_empty() || keys.is_empty() {
        return;
    }
    if keys.len() * 4 < entries.len() {
        for key in keys {
            let idx = entries
                .partition_point(|entry| unescape_key_cow(&entry.name).as_ref() < key.as_str());
            if let Some(entry) = entries.get(idx) {
                if unescape_key_cow(&entry.name).as_ref() == key.as_str() {
                    found.insert(key.clone(), entry_cid(entry));
                }
            }
        }
        return;
    }
    let mut entry_idx = 0usize;
    for key in keys {
        while entry_idx < entries.len() {
            let entry_key = unescape_key_cow(&entries[entry_idx].name);
            match entry_key.as_ref().cmp(key.as_str()) {
                std::cmp::Ordering::Less => entry_idx += 1,
                std::cmp::Ordering::Equal => {
                    found.insert(key.clone(), entry_cid(&entries[entry_idx]));
                    entry_idx += 1;
                    break;
                }
                std::cmp::Ordering::Greater => break,
            }
        }
    }
}

fn partition_lookup_children(entries: &[TreeEntry], keys: &[String]) -> Vec<(Cid, usize, usize)> {
    if entries.is_empty() || keys.is_empty() {
        return Vec::new();
    }
    let mut work = Vec::with_capacity(entries.len().min(keys.len()));
    let mut start = 0usize;
    let mut child_idx = 0usize;
    while start < keys.len() && child_idx < entries.len() {
        // When only a few keys remain compared to remaining children, binary
        // search for the child covering `keys[start]` instead of scanning.
        if keys.len() - start < entries.len() - child_idx {
            let next_rel = entries[child_idx + 1..].partition_point(|entry| {
                unescape_key_cow(&entry.name).as_ref() <= keys[start].as_str()
            });
            child_idx += next_rel;
        }
        let end = entries
            .get(child_idx + 1)
            .map(|next| {
                let next_key = unescape_key_cow(&next.name);
                start + keys[start..].partition_point(|key| key.as_str() < next_key.as_ref())
            })
            .unwrap_or(keys.len());
        if start < end {
            work.push((entry_cid(&entries[child_idx]), start, end));
        }
        start = end;
        child_idx += 1;
    }
    work
}
