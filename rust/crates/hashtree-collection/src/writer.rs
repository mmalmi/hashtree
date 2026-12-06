use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use hashtree_core::{Cid, DirEntry, HashTree, HashTreeConfig, LinkType, Store};
use hashtree_index::{BTree, BTreeOptions, SearchIndex};

use crate::helpers::merge_search_index_options;
use crate::manifest::write_collection_manifest_metadata;
use crate::schema::normalize_typed_collection_item;
use crate::{
    create_empty_collection_state, default_search_prefix, load_collection_state,
    CollectionBatchObserver, CollectionBatchPhase, CollectionDefinition, CollectionEntryContext,
    CollectionError, CollectionOptions, CollectionState, CollectionWriteContext,
    COLLECTION_MANIFEST_METADATA_FILE, MANIFEST_BY_ID,
};

pub struct CollectionWriter<S: Store, T> {
    store: Arc<S>,
    tree: HashTree<S>,
    index: BTree<S>,
    search_indexes: BTreeMap<String, SearchIndex<S>>,
    definition: CollectionDefinition<T>,
    state: CollectionState,
    superseded_index_nodes: Vec<Cid>,
}

impl<S: Store, T> CollectionWriter<S, T> {
    pub fn new(store: Arc<S>, definition: CollectionDefinition<T>) -> Self {
        Self::with_options(store, definition, CollectionOptions::default())
    }

    pub fn with_options(
        store: Arc<S>,
        definition: CollectionDefinition<T>,
        options: CollectionOptions,
    ) -> Self {
        let state = create_empty_collection_state(&definition);
        Self::with_state_and_options(store, definition, state, options)
    }

    pub fn with_state(
        store: Arc<S>,
        definition: CollectionDefinition<T>,
        state: CollectionState,
    ) -> Self {
        Self::with_state_and_options(store, definition, state, CollectionOptions::default())
    }

    pub fn with_state_and_options(
        store: Arc<S>,
        definition: CollectionDefinition<T>,
        state: CollectionState,
        options: CollectionOptions,
    ) -> Self {
        let search_indexes = definition
            .search_indexes()
            .iter()
            .map(|index| {
                (
                    index.name().to_string(),
                    SearchIndex::new(
                        Arc::clone(&store),
                        merge_search_index_options(index.options().clone(), &options),
                    ),
                )
            })
            .collect();
        let mut index = BTree::new(
            Arc::clone(&store),
            BTreeOptions {
                order: options.btree_order,
            },
        );
        if let Some(concurrency) = options.btree_update_concurrency {
            index = index.with_update_concurrency(concurrency);
        }

        Self {
            store: Arc::clone(&store),
            tree: HashTree::new(HashTreeConfig::new(Arc::clone(&store))),
            index,
            search_indexes,
            definition,
            state,
            superseded_index_nodes: Vec::new(),
        }
    }

    /// Opt into scoped bulk-read workers for synchronous local stores.
    pub fn with_read_concurrency(mut self, concurrency: usize) -> Self {
        self.index = self.index.with_read_concurrency(concurrency);
        self
    }

    pub async fn from_root(
        store: Arc<S>,
        definition: CollectionDefinition<T>,
        root: Option<&Cid>,
        options: CollectionOptions,
    ) -> Result<Self, CollectionError> {
        let state = load_collection_state(Arc::clone(&store), &definition, root).await?;
        Ok(Self::with_state_and_options(
            store, definition, state, options,
        ))
    }

    pub fn snapshot(&self) -> CollectionState {
        self.state.clone()
    }

    pub fn state(&self) -> &CollectionState {
        &self.state
    }

    /// Drain the copy-on-write B-tree nodes superseded by batch updates.
    ///
    /// Callers must not delete these nodes until a root containing the current
    /// collection state has been made durable.
    pub fn take_superseded_index_nodes(&mut self) -> Vec<Cid> {
        std::mem::take(&mut self.superseded_index_nodes)
    }

    pub async fn write_root(&self) -> Result<Option<Cid>, CollectionError> {
        let mut entries = Vec::new();
        if let Some(cid) = self.state.by_id_root.as_ref() {
            entries.push(DirEntry::from_cid(MANIFEST_BY_ID, cid).with_link_type(LinkType::Dir));
        }
        for index in self.definition.key_indexes() {
            if let Some(cid) = self.state.key_root(index.name()) {
                entries.push(DirEntry::from_cid(index.name(), cid).with_link_type(LinkType::Dir));
            }
        }
        for index in self.definition.search_indexes() {
            if let Some(cid) = self.state.search_root(index.name()) {
                entries.push(DirEntry::from_cid(index.name(), cid).with_link_type(LinkType::Dir));
            }
        }
        if let Some((cid, size)) =
            write_collection_manifest_metadata(&self.tree, &self.definition).await?
        {
            entries.push(
                DirEntry::from_cid(COLLECTION_MANIFEST_METADATA_FILE, &cid)
                    .with_size(size)
                    .with_link_type(LinkType::File),
            );
        }

        if entries.is_empty() {
            return Ok(None);
        }

        Ok(Some(self.tree.put_directory(entries).await?))
    }

    fn read_search_root_group(&self, root_name: &str) -> Option<Cid> {
        for index in self.definition.search_indexes() {
            if index.root_name().unwrap_or(index.name()) == root_name {
                return self.state.search_root(index.name()).cloned();
            }
        }
        None
    }

    fn assign_search_root_groups(&mut self, groups: &BTreeMap<String, Option<Cid>>) {
        for index in self.definition.search_indexes() {
            let root_name = index.root_name().unwrap_or(index.name());
            if let Some(root) = groups.get(root_name) {
                self.state
                    .search_roots
                    .insert(index.name().to_string(), root.clone());
            }
        }
    }

    fn has_derived_indexes(&self) -> bool {
        !self.definition.key_indexes().is_empty() || !self.definition.search_indexes().is_empty()
    }
}

impl<S: Store, T: Clone> CollectionWriter<S, T> {
    pub fn normalize(&self, item: &T) -> Result<T, CollectionError> {
        normalize_typed_collection_item(&self.definition, item)
    }

    pub async fn put(
        &mut self,
        item: &T,
        cid: &Cid,
        previous: Option<&T>,
    ) -> Result<CollectionState, CollectionError> {
        self.put_with_context(item, cid, previous, None, None).await
    }

    pub async fn replace(
        &mut self,
        item: &T,
        cid: &Cid,
        previous: &T,
    ) -> Result<CollectionState, CollectionError> {
        self.replace_with_context(item, cid, previous, None, None)
            .await
    }

    pub async fn put_with_context(
        &mut self,
        item: &T,
        cid: &Cid,
        previous: Option<&T>,
        context: Option<&CollectionWriteContext>,
        previous_context: Option<&CollectionWriteContext>,
    ) -> Result<CollectionState, CollectionError> {
        let next_item = self.normalize(item)?;
        let id = self.definition.item_id(&next_item)?;
        let previous_item = previous
            .map(|previous| self.normalize(previous))
            .transpose()?;

        if previous_item.is_none() && self.has_derived_indexes() {
            let existing = if let Some(root) = self.state.by_id_root.as_ref() {
                self.index.get_link(Some(root), &id).await?
            } else {
                None
            };
            if existing.is_some() {
                return Err(CollectionError::MissingPreviousForOverwrite { id });
            }
        }

        if let Some(previous_item) = previous_item.as_ref() {
            self.delete_normalized_with_context(previous_item, previous_context.or(context))
                .await?;
        }

        self.put_normalized_with_context(&next_item, cid, context)
            .await
    }

    pub async fn replace_with_context(
        &mut self,
        item: &T,
        cid: &Cid,
        previous: &T,
        context: Option<&CollectionWriteContext>,
        previous_context: Option<&CollectionWriteContext>,
    ) -> Result<CollectionState, CollectionError> {
        self.put_with_context(item, cid, Some(previous), context, previous_context)
            .await
    }

    pub async fn delete(&mut self, item: &T) -> Result<CollectionState, CollectionError> {
        self.delete_with_context(item, None).await
    }

    pub async fn delete_with_context(
        &mut self,
        item: &T,
        context: Option<&CollectionWriteContext>,
    ) -> Result<CollectionState, CollectionError> {
        let next_item = self.normalize(item)?;
        self.delete_normalized_with_context(&next_item, context)
            .await
    }
}

impl<S: Store, T: Clone + Sync> CollectionWriter<S, T> {
    /// Apply a batch to the id and derived key indexes in one pass per B-tree.
    ///
    /// Callers must provide the previous item for every replacement, just as
    /// with [`CollectionWriter::put`]. Search-indexed definitions are rejected
    /// because their compound term updates require separate handling.
    pub async fn put_batch<I>(&mut self, entries: I) -> Result<CollectionState, CollectionError>
    where
        I: IntoIterator<Item = (T, Cid, Option<T>)>,
    {
        self.put_batch_with_known_absent_ids(entries, std::iter::empty())
            .await
    }

    /// Apply a batch while skipping duplicate lookups for item ids the caller
    /// already proved absent from the current by-id root.
    ///
    /// Ids not included in `known_absent_ids` retain the ordinary overwrite
    /// validation performed by [`CollectionWriter::put_batch`].
    pub async fn put_batch_with_known_absent_ids<I, K>(
        &mut self,
        entries: I,
        known_absent_ids: K,
    ) -> Result<CollectionState, CollectionError>
    where
        I: IntoIterator<Item = (T, Cid, Option<T>)>,
        K: IntoIterator<Item = String>,
    {
        self.put_batch_with_known_absent_ids_and_observer(entries, known_absent_ids, None)
            .await
    }

    /// Observe phases before their work without additional index or store reads.
    pub async fn put_batch_with_known_absent_ids_and_observer<I, K>(
        &mut self,
        entries: I,
        known_absent_ids: K,
        observer: Option<&CollectionBatchObserver<'_>>,
    ) -> Result<CollectionState, CollectionError>
    where
        I: IntoIterator<Item = (T, Cid, Option<T>)>,
        K: IntoIterator<Item = String>,
    {
        fn sort_and_dedup_changes(
            mut changes: Vec<(String, Option<Cid>)>,
        ) -> Vec<(String, Option<Cid>)> {
            if changes.len() <= 1 {
                return changes;
            }
            changes.sort_by(|left, right| left.0.cmp(&right.0));
            let mut write = 0usize;
            for read in 1..changes.len() {
                if changes[write].0 == changes[read].0 {
                    changes.swap(write, read);
                } else {
                    write += 1;
                    if write != read {
                        changes.swap(write, read);
                    }
                }
            }
            changes.truncate(write + 1);
            changes
        }

        let observe = |phase| {
            if let Some(observer) = observer {
                observer(phase);
            }
        };
        observe(CollectionBatchPhase::Prepare);
        if !self.definition.search_indexes().is_empty() {
            return Err(CollectionError::Validation(
                "batch collection updates do not support search indexes".to_string(),
            ));
        }

        let known_absent_ids = known_absent_ids.into_iter().collect::<HashSet<_>>();
        let iter = entries.into_iter();
        let (lower_hint, _) = iter.size_hint();
        let mut normalized_entries = Vec::with_capacity(lower_hint);
        let mut ids_without_previous = Vec::new();
        let mut seen_ids = HashSet::with_capacity(lower_hint);
        for (item, cid, previous) in iter {
            let item = self.normalize(&item)?;
            let id = self.definition.item_id(&item)?;
            if !seen_ids.insert(id.clone()) {
                return Err(CollectionError::Validation(format!(
                    "batch collection update contains duplicate id `{id}`"
                )));
            }
            let previous = previous
                .map(|previous| {
                    let previous = self.normalize(&previous)?;
                    let previous_id = self.definition.item_id(&previous)?;
                    Ok::<_, CollectionError>((previous_id, previous))
                })
                .transpose()?;
            if previous.is_none() && !known_absent_ids.contains(&id) {
                ids_without_previous.push(id.clone());
            }
            normalized_entries.push((id, item, cid, previous));
        }
        normalized_entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));

        observe(CollectionBatchPhase::LookupExistingIds);
        if !ids_without_previous.is_empty() {
            let existing_without_previous = self
                .index
                .get_links(self.state.by_id_root.as_ref(), ids_without_previous)
                .await?;
            if let Some(id) = existing_without_previous.keys().next() {
                return Err(CollectionError::MissingPreviousForOverwrite { id: id.clone() });
            }
        }

        let key_indexes = self.definition.key_indexes();
        let mut index_jobs: Vec<(usize, Option<Cid>, Vec<(String, Option<Cid>)>)> =
            Vec::with_capacity(1 + key_indexes.len());

        let parallelize_prepare =
            normalized_entries.len() >= 128 && self.index.update_concurrency() > 1;
        if parallelize_prepare {
            for ordinal in 0..=key_indexes.len() {
                observe(CollectionBatchPhase::PrepareIndex { index: ordinal });
            }
            let entries_ref = &normalized_entries;
            let mut prepared: Vec<(usize, Vec<(String, Option<Cid>)>)> =
                std::thread::scope(|scope| {
                    let by_id_handle = scope.spawn(move || {
                        let mut changes = Vec::with_capacity(entries_ref.len());
                        for (_, _, _, previous) in entries_ref {
                            if let Some((previous_id, _)) = previous {
                                changes.push((previous_id.clone(), None));
                            }
                        }
                        for (id, _, cid, _) in entries_ref {
                            changes.push((id.clone(), Some(cid.clone())));
                        }
                        (0usize, sort_and_dedup_changes(changes))
                    });
                    let key_handles: Vec<_> = key_indexes
                        .iter()
                        .enumerate()
                        .map(|(ordinal, index)| {
                            scope.spawn(move || {
                                let mut changes = Vec::with_capacity(entries_ref.len());
                                for (_, _, _, previous) in entries_ref {
                                    if let Some((_, previous)) = previous {
                                        for key in index.materialize_keys(previous) {
                                            changes.push((key, None));
                                        }
                                    }
                                }
                                for (_, item, cid, _) in entries_ref {
                                    for key in index.materialize_keys(item) {
                                        changes.push((key, Some(cid.clone())));
                                    }
                                }
                                (ordinal + 1, sort_and_dedup_changes(changes))
                            })
                        })
                        .collect();
                    let mut out = Vec::with_capacity(1 + key_handles.len());
                    out.push(
                        by_id_handle
                            .join()
                            .unwrap_or_else(|p| std::panic::resume_unwind(p)),
                    );
                    for h in key_handles {
                        out.push(h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
                    }
                    out
                });
            prepared.sort_unstable_by_key(|(ord, _)| *ord);
            for (ordinal, changes) in prepared {
                let root = if ordinal == 0 {
                    self.state.by_id_root.clone()
                } else {
                    self.state
                        .key_root(key_indexes[ordinal - 1].name())
                        .cloned()
                };
                index_jobs.push((ordinal, root, changes));
            }
        } else {
            observe(CollectionBatchPhase::PrepareIndex { index: 0 });
            let mut by_id_changes = Vec::with_capacity(normalized_entries.len());
            for (_, _, _, previous) in &normalized_entries {
                if let Some((previous_id, _)) = previous {
                    by_id_changes.push((previous_id.clone(), None));
                }
            }
            for (id, _, cid, _) in &normalized_entries {
                by_id_changes.push((id.clone(), Some(cid.clone())));
            }
            index_jobs.push((
                0,
                self.state.by_id_root.clone(),
                sort_and_dedup_changes(by_id_changes),
            ));

            for (ordinal, index) in key_indexes.iter().enumerate() {
                observe(CollectionBatchPhase::PrepareIndex { index: ordinal + 1 });
                let mut changes = Vec::with_capacity(normalized_entries.len());
                for (_, _, _, previous) in &normalized_entries {
                    if let Some((_, previous)) = previous {
                        for key in index.materialize_keys(previous) {
                            changes.push((key, None));
                        }
                    }
                }
                for (_, item, cid, _) in &normalized_entries {
                    for key in index.materialize_keys(item) {
                        changes.push((key, Some(cid.clone())));
                    }
                }
                index_jobs.push((
                    ordinal + 1,
                    self.state.key_root(index.name()).cloned(),
                    sort_and_dedup_changes(changes),
                ));
            }
        }

        if self.store.supports_batch_get() && index_jobs.len() > 1 {
            for (index_ordinal, _, changes) in &index_jobs {
                observe(CollectionBatchPhase::UpdateIndex {
                    index: *index_ordinal,
                    changes: changes.len(),
                });
            }
            let ordinals: Vec<usize> = index_jobs.iter().map(|(ord, _, _)| *ord).collect();
            let batch_jobs: Vec<(Option<Cid>, Vec<(String, Option<Cid>)>)> = index_jobs
                .into_iter()
                .map(|(_, root, changes)| (root, changes))
                .collect();
            let updates = self
                .index
                .update_many_links_with_superseded(batch_jobs)
                .await?;
            for (index_ordinal, update) in ordinals.into_iter().zip(updates) {
                if index_ordinal == 0 {
                    self.state.by_id_root = update.root;
                } else {
                    let name = key_indexes[index_ordinal - 1].name().to_string();
                    self.state.key_roots.insert(name, update.root);
                }
                self.superseded_index_nodes.extend(update.superseded_nodes);
                observe(CollectionBatchPhase::FlushIndex {
                    index: index_ordinal,
                });
            }
            self.flush_index_writes().await?;
        } else {
            let max_changes = index_jobs
                .iter()
                .map(|(_, _, c)| c.len())
                .max()
                .unwrap_or(0);
            let parallel_indexes = self.index.read_concurrency() > 1
                && self.index.update_concurrency() > 1
                && index_jobs.len() > 1
                && (!self.store.supports_batch_get() || max_changes < 256);
            if parallel_indexes {
                for (index_ordinal, _, changes) in &index_jobs {
                    observe(CollectionBatchPhase::UpdateIndex {
                        index: *index_ordinal,
                        changes: changes.len(),
                    });
                }
                let total_budget = self.index.update_concurrency();
                let active_trees = index_jobs
                    .iter()
                    .filter(|(_, _, c)| !c.is_empty())
                    .count()
                    .max(1);
                let total_changes: usize = index_jobs
                    .iter()
                    .map(|(_, _, c)| c.len())
                    .sum::<usize>()
                    .max(1);
                let order = Some(self.index.order());
                let read_conc = (self.index.read_concurrency() / active_trees).max(1);
                let store_ref = &self.store;
                let update_results: Vec<
                    Result<(usize, hashtree_index::BTreeLinkUpdate), CollectionError>,
                > = std::thread::scope(|scope| {
                    let handles = index_jobs
                        .into_iter()
                        .map(|(index_ordinal, root, changes)| {
                            let per_tree_update = if changes.is_empty() {
                                1
                            } else {
                                ((total_budget.saturating_mul(changes.len()) + total_changes - 1)
                                    / total_changes)
                                    .clamp(1, total_budget)
                            };
                            scope.spawn(move || {
                                let btree =
                                    BTree::new(Arc::clone(store_ref), BTreeOptions { order })
                                        .with_read_concurrency(read_conc)
                                        .with_update_concurrency(per_tree_update);
                                let update = futures::executor::block_on(
                                    btree.update_links_with_superseded(root.as_ref(), changes),
                                )?;
                                Ok::<_, CollectionError>((index_ordinal, update))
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
                        .collect()
                });
                for result in update_results {
                    let (index_ordinal, update) = result?;
                    if index_ordinal == 0 {
                        self.state.by_id_root = update.root;
                    } else {
                        let name = key_indexes[index_ordinal - 1].name().to_string();
                        self.state.key_roots.insert(name, update.root);
                    }
                    self.superseded_index_nodes.extend(update.superseded_nodes);
                    observe(CollectionBatchPhase::FlushIndex {
                        index: index_ordinal,
                    });
                }
                self.flush_index_writes().await?;
            } else {
                for (index_ordinal, root, changes) in index_jobs {
                    observe(CollectionBatchPhase::UpdateIndex {
                        index: index_ordinal,
                        changes: changes.len(),
                    });
                    let update = self
                        .index
                        .update_links_with_superseded(root.as_ref(), changes)
                        .await?;
                    if index_ordinal == 0 {
                        self.state.by_id_root = update.root;
                    } else {
                        let name = key_indexes[index_ordinal - 1].name().to_string();
                        self.state.key_roots.insert(name, update.root);
                    }
                    self.superseded_index_nodes.extend(update.superseded_nodes);
                    observe(CollectionBatchPhase::FlushIndex {
                        index: index_ordinal,
                    });
                    self.flush_index_writes().await?;
                }
            }
        }

        Ok(self.snapshot())
    }
}

impl<S: Store, T: Clone> CollectionWriter<S, T> {
    async fn flush_index_writes(&self) -> Result<(), CollectionError> {
        self.store.flush_pending_if_needed().await.map_err(|err| {
            CollectionError::HashTree(hashtree_core::HashTreeError::Store(err.to_string()))
        })?;
        Ok(())
    }

    pub async fn rebuild<I>(&mut self, entries: I) -> Result<CollectionState, CollectionError>
    where
        I: IntoIterator<Item = (T, Cid)>,
    {
        let mut final_entries = BTreeMap::<String, (T, Cid, Option<CollectionWriteContext>)>::new();
        for (item, cid) in entries {
            let next_item = self.normalize(&item)?;
            let id = self.definition.item_id(&next_item)?;
            final_entries.insert(id, (next_item, cid, None));
        }

        self.rebuild_from_final_entries(final_entries).await
    }

    pub async fn reindex<I>(&mut self, entries: I) -> Result<CollectionState, CollectionError>
    where
        I: IntoIterator<Item = (T, Cid)>,
    {
        self.rebuild(entries).await
    }

    pub async fn rebuild_with_context<I>(
        &mut self,
        entries: I,
    ) -> Result<CollectionState, CollectionError>
    where
        I: IntoIterator<Item = (T, Cid, Option<CollectionWriteContext>)>,
    {
        let mut final_entries = BTreeMap::<String, (T, Cid, Option<CollectionWriteContext>)>::new();
        for (item, cid, context) in entries {
            let next_item = self.normalize(&item)?;
            let id = self.definition.item_id(&next_item)?;
            final_entries.insert(id, (next_item, cid, context));
        }

        self.rebuild_from_final_entries(final_entries).await
    }

    pub async fn reindex_with_context<I>(
        &mut self,
        entries: I,
    ) -> Result<CollectionState, CollectionError>
    where
        I: IntoIterator<Item = (T, Cid, Option<CollectionWriteContext>)>,
    {
        self.rebuild_with_context(entries).await
    }

    async fn put_normalized_with_context(
        &mut self,
        item: &T,
        cid: &Cid,
        context: Option<&CollectionWriteContext>,
    ) -> Result<CollectionState, CollectionError> {
        let id = self.definition.item_id(item)?;
        self.state.by_id_root = Some(
            self.index
                .insert_link(self.state.by_id_root.as_ref(), &id, cid)
                .await?,
        );

        for index in self.definition.key_indexes() {
            let mut root = self.state.key_root(index.name()).cloned();
            for key in index.materialize_keys(item) {
                root = Some(self.index.insert_link(root.as_ref(), &key, cid).await?);
            }
            self.state.key_roots.insert(index.name().to_string(), root);
        }

        let mut search_root_groups = BTreeMap::<String, Option<Cid>>::new();
        let entry_context = CollectionEntryContext {
            id: &id,
            cid: Some(cid),
            write_context: context,
        };
        for index in self.definition.search_indexes() {
            let Some(search_index) = self.search_indexes.get(index.name()) else {
                continue;
            };

            let root_name = index.root_name().unwrap_or(index.name()).to_string();
            let mut root = search_root_groups
                .get(&root_name)
                .cloned()
                .unwrap_or_else(|| self.read_search_root_group(&root_name));

            for entry in index.materialize_entries(item, &entry_context) {
                let terms = search_index.parse_keywords(&entry.text);
                if terms.is_empty() {
                    continue;
                }
                let entry_id = entry.id.as_deref().unwrap_or(&id);
                let Some(entry_cid) = entry.cid.as_ref().or(Some(cid)) else {
                    continue;
                };
                let default_prefix = default_search_prefix(index.name());
                root = Some(
                    search_index
                        .index_link(
                            root.as_ref(),
                            entry
                                .prefix
                                .as_deref()
                                .or_else(|| index.prefix())
                                .unwrap_or(&default_prefix),
                            &terms,
                            entry_id,
                            entry_cid,
                        )
                        .await?,
                );
            }

            search_root_groups.insert(root_name, root);
        }

        if !search_root_groups.is_empty() {
            self.assign_search_root_groups(&search_root_groups);
        }

        Ok(self.snapshot())
    }

    async fn delete_normalized_with_context(
        &mut self,
        item: &T,
        context: Option<&CollectionWriteContext>,
    ) -> Result<CollectionState, CollectionError> {
        let id = self.definition.item_id(item)?;
        if let Some(root) = self.state.by_id_root.as_ref() {
            self.state.by_id_root = self.index.delete(root, &id).await?;
        }

        for index in self.definition.key_indexes() {
            let mut root = self.state.key_root(index.name()).cloned();
            for key in index.materialize_keys(item) {
                let Some(active_root) = root.as_ref() else {
                    break;
                };
                root = self.index.delete(active_root, &key).await?;
            }
            self.state.key_roots.insert(index.name().to_string(), root);
        }

        let mut search_root_groups = BTreeMap::<String, Option<Cid>>::new();
        let entry_context = CollectionEntryContext {
            id: &id,
            cid: None,
            write_context: context,
        };
        for index in self.definition.search_indexes() {
            let Some(search_index) = self.search_indexes.get(index.name()) else {
                continue;
            };

            let root_name = index.root_name().unwrap_or(index.name()).to_string();
            let mut root = search_root_groups
                .get(&root_name)
                .cloned()
                .unwrap_or_else(|| self.read_search_root_group(&root_name));
            let Some(existing_root) = root.clone() else {
                continue;
            };
            root = Some(existing_root);

            for entry in index.materialize_entries(item, &entry_context) {
                let terms = search_index.parse_keywords(&entry.text);
                if terms.is_empty() {
                    continue;
                }
                let entry_id = entry.id.as_deref().unwrap_or(&id);
                let Some(active_root) = root.as_ref() else {
                    break;
                };
                let default_prefix = default_search_prefix(index.name());
                root = search_index
                    .remove_link(
                        active_root,
                        entry
                            .prefix
                            .as_deref()
                            .or_else(|| index.prefix())
                            .unwrap_or(&default_prefix),
                        &terms,
                        entry_id,
                    )
                    .await?;
            }

            search_root_groups.insert(root_name, root);
        }

        if !search_root_groups.is_empty() {
            self.assign_search_root_groups(&search_root_groups);
        } else {
            for index in self.definition.search_indexes() {
                let root_name = index.root_name().unwrap_or(index.name()).to_string();
                self.state.search_roots.insert(
                    index.name().to_string(),
                    self.read_search_root_group(&root_name),
                );
            }
        }

        Ok(self.snapshot())
    }

    async fn rebuild_without_search(
        &mut self,
        final_entries: BTreeMap<String, (T, Cid, Option<CollectionWriteContext>)>,
    ) -> Result<CollectionState, CollectionError> {
        let mut by_id = BTreeMap::<String, Cid>::new();
        let mut key_roots = self
            .definition
            .key_indexes()
            .iter()
            .map(|index| (index.name().to_string(), BTreeMap::<String, Cid>::new()))
            .collect::<BTreeMap<_, _>>();

        for (id, (item, cid, _context)) in final_entries {
            by_id.insert(id, cid.clone());
            for index in self.definition.key_indexes() {
                let root = key_roots
                    .get_mut(index.name())
                    .expect("collection key root must exist");
                for key in index.materialize_keys(&item) {
                    root.insert(key, cid.clone());
                }
            }
        }

        self.state = create_empty_collection_state(&self.definition);
        self.state.by_id_root = self.index.build_links(by_id).await?;
        for index in self.definition.key_indexes() {
            let root = self
                .index
                .build_links(key_roots.remove(index.name()).unwrap_or_default())
                .await?;
            self.state.key_roots.insert(index.name().to_string(), root);
        }

        Ok(self.snapshot())
    }

    async fn rebuild_from_final_entries(
        &mut self,
        final_entries: BTreeMap<String, (T, Cid, Option<CollectionWriteContext>)>,
    ) -> Result<CollectionState, CollectionError> {
        if self.definition.search_indexes().is_empty() {
            return self.rebuild_without_search(final_entries).await;
        }

        let mut by_id = BTreeMap::<String, Cid>::new();
        let mut key_roots = self
            .definition
            .key_indexes()
            .iter()
            .map(|index| (index.name().to_string(), BTreeMap::<String, Cid>::new()))
            .collect::<BTreeMap<_, _>>();
        let mut search_root_entries = BTreeMap::<String, BTreeMap<String, Cid>>::new();

        for (id, (item, cid, context)) in final_entries {
            by_id.insert(id.clone(), cid.clone());

            for index in self.definition.key_indexes() {
                let root = key_roots
                    .get_mut(index.name())
                    .expect("collection key root must exist");
                for key in index.materialize_keys(&item) {
                    root.insert(key, cid.clone());
                }
            }

            let entry_context = CollectionEntryContext {
                id: &id,
                cid: Some(&cid),
                write_context: context.as_ref(),
            };

            for index in self.definition.search_indexes() {
                let Some(search_index) = self.search_indexes.get(index.name()) else {
                    continue;
                };

                let root_name = index.root_name().unwrap_or(index.name()).to_string();
                let root_entries = search_root_entries.entry(root_name).or_default();

                for entry in index.materialize_entries(&item, &entry_context) {
                    let terms = search_index.parse_keywords(&entry.text);
                    if terms.is_empty() {
                        continue;
                    }

                    let entry_id = entry.id.as_deref().unwrap_or(&id);
                    let Some(entry_cid) = entry.cid.as_ref().or(Some(&cid)) else {
                        continue;
                    };
                    let default_prefix = default_search_prefix(index.name());
                    let prefix = entry
                        .prefix
                        .as_deref()
                        .or_else(|| index.prefix())
                        .unwrap_or(&default_prefix);

                    for term in terms {
                        root_entries
                            .insert(format!("{prefix}{term}:{entry_id}"), entry_cid.clone());
                    }
                }
            }
        }

        self.state = create_empty_collection_state(&self.definition);
        self.state.by_id_root = self.index.build_links(by_id).await?;
        for index in self.definition.key_indexes() {
            let root = self
                .index
                .build_links(key_roots.remove(index.name()).unwrap_or_default())
                .await?;
            self.state.key_roots.insert(index.name().to_string(), root);
        }

        let mut search_root_groups = BTreeMap::<String, Option<Cid>>::new();
        for (root_name, root_entries) in search_root_entries {
            let Some(search_index) = self.definition.search_indexes().iter().find_map(|index| {
                ((index.root_name().unwrap_or(index.name())) == root_name)
                    .then(|| self.search_indexes.get(index.name()))
                    .flatten()
            }) else {
                continue;
            };

            search_root_groups.insert(root_name, search_index.build_links(root_entries).await?);
        }

        if !search_root_groups.is_empty() {
            self.assign_search_root_groups(&search_root_groups);
        }

        Ok(self.snapshot())
    }
}
