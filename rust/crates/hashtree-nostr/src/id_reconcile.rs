//! Repair an encountered author's legacy missing ID links without rewriting events.
use super::*;

#[derive(Debug)]
pub struct NostrIdReconciliation {
    pub root: Cid,
    pub entries_scanned: u64,
    pub ids_restored: u64,
}

impl<S: Store> NostrEventStore<S> {
    /// Audit every ordinary note already retained by the author projection.
    /// `page_size` bounds each read, not the total work for the author.
    /// All prior immutable roots are retained.
    /// The caller must force-sync before committing the returned root/frontier.
    pub async fn reconcile_author_note_ids(
        &self,
        root: &Cid,
        author: &str,
        page_size: usize,
    ) -> Result<NostrIdReconciliation, NostrEventStoreError> {
        validate_lower_hex(author, 64, "pubkey")?;
        if !(1..=1024).contains(&page_size) {
            return Err(NostrEventStoreError::Validation(
                "ID reconciliation page size must be between 1 and 1024".into(),
            ));
        }
        let mut manifest = self.get_manifest(Some(root)).await?;
        let author_root = manifest.by_author_kind_time.clone().ok_or_else(|| {
            NostrEventStoreError::Validation(
                "ID reconciliation needs an author-kind-time index".into(),
            )
        })?;
        if manifest.by_id.is_none() {
            return Err(NostrEventStoreError::Validation(
                "ID reconciliation needs an existing by-ID index".into(),
            ));
        }
        let prefix = format!("{author}:{}:", pad_kind(1));
        // ':' is the last byte of the fixed prefix, so ';' bounds exactly this author/kind.
        let end = format!("{author}:{};", pad_kind(1));
        let mut start = prefix.clone();
        let mut after = false;
        let mut entries_scanned = 0u64;
        let mut ids_restored = 0u64;
        loop {
            let page = self
                .index
                .range_links_required(&author_root, &start, &end, page_size, after)
                .await?;
            if page.is_empty() {
                break;
            }
            ids_restored += self
                .reconcile_note_id_entries(&mut manifest, author, &page)
                .await?;
            entries_scanned += page.len() as u64;
            start = page.last().expect("nonempty page").0.clone();
            after = true;
            if page.len() < page_size {
                break;
            }
        }
        let next = if ids_restored == 0 {
            root.clone()
        } else {
            self.write_manifest(&manifest).await?.ok_or_else(|| {
                NostrEventStoreError::Validation("ID reconciliation discarded nonempty root".into())
            })?
        };
        Ok(NostrIdReconciliation {
            root: next,
            entries_scanned,
            ids_restored,
        })
    }

    /// Reconcile the bounded retention sample needed by an append publication.
    ///
    /// The publisher checks the newest three ordinary notes before and after an
    /// append, without a time cutoff. The latter are a subset of the former plus
    /// incoming notes. Also repair existing projections for incoming notes before
    /// normal ingestion, preserving their original CID and collection counts.
    /// Older unsampled/unfetched gaps remain for the explicit full-history audit.
    pub async fn reconcile_author_note_ids_for_append(
        &self,
        root: &Cid,
        author: &str,
        incoming: &[StoredNostrEvent],
    ) -> Result<NostrIdReconciliation, NostrEventStoreError> {
        validate_lower_hex(author, 64, "pubkey")?;
        let mut manifest = self.get_manifest(Some(root)).await?;
        let author_root = manifest.by_author_kind_time.clone().ok_or_else(|| {
            NostrEventStoreError::Validation(
                "ID reconciliation needs an author-kind-time index".into(),
            )
        })?;
        let by_id_root = manifest.by_id.clone().ok_or_else(|| {
            NostrEventStoreError::Validation(
                "ID reconciliation needs an existing by-ID index".into(),
            )
        })?;
        let prefix = format!("{author}:{}:", pad_kind(1));
        let end = format!("{author}:{};", pad_kind(1));
        let mut selected = self
            .index
            .range_links_required(&author_root, &prefix, &end, 3, false)
            .await?
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        // Batch all incoming kind-1 key lookups into one tree walk instead of
        // paying N/256 serial wave round-trips on prolific authors.
        let mut incoming_keys = BTreeSet::new();
        for event in incoming.iter().filter(|event| event.kind == 1) {
            if event.pubkey != author {
                return Err(NostrEventStoreError::Validation(
                    "incoming note belongs to another author".into(),
                ));
            }
            validate_lower_hex(&event.id, 64, "event id")?;
            incoming_keys.insert(author_kind_time_key(event));
        }
        if !incoming_keys.is_empty() {
            selected.extend(
                self.index
                    .get_links_required(&author_root, incoming_keys)
                    .await?,
            );
        }
        let selected = selected.into_iter().collect::<Vec<_>>();
        if selected.is_empty() {
            return Ok(NostrIdReconciliation {
                root: root.clone(),
                entries_scanned: 0,
                ids_restored: 0,
            });
        }
        // Fast path: verify all selected IDs in one batched `by_id` lookup and
        // only fall back to sequential repair when an entry is actually missing.
        let mut all_ids = BTreeSet::new();
        let mut checks = Vec::with_capacity(selected.len());
        for (key, cid) in &selected {
            let suffix = key.strip_prefix(&prefix).ok_or_else(|| {
                NostrEventStoreError::Validation("ID reconciliation escaped author range".into())
            })?;
            let (timestamp, id) = suffix.split_once(':').ok_or_else(|| {
                NostrEventStoreError::Validation("invalid author-kind-time key".into())
            })?;
            validate_lower_hex(timestamp, 16, "reverse timestamp")?;
            validate_lower_hex(id, 64, "event id")?;
            all_ids.insert(id.to_owned());
            checks.push((id.to_owned(), cid.clone()));
        }
        let existing = self.index.get_links_required(&by_id_root, all_ids).await?;
        let mut needs_repair = false;
        for (id, cid) in checks {
            match existing.get(&id) {
                Some(found) if found == &cid => {}
                Some(_) => {
                    return Err(NostrEventStoreError::Validation(format!(
                        "by-ID and author projection disagree for {id}"
                    )))
                }
                None => {
                    needs_repair = true;
                }
            }
        }
        if !needs_repair {
            return Ok(NostrIdReconciliation {
                root: root.clone(),
                entries_scanned: selected.len() as u64,
                ids_restored: 0,
            });
        }
        let mut ids_restored = 0;
        for page in selected.chunks(256) {
            ids_restored += self
                .reconcile_note_id_entries(&mut manifest, author, page)
                .await?;
        }
        let next = if ids_restored == 0 {
            root.clone()
        } else {
            self.write_manifest(&manifest).await?.ok_or_else(|| {
                NostrEventStoreError::Validation("ID reconciliation discarded nonempty root".into())
            })?
        };
        Ok(NostrIdReconciliation {
            root: next,
            entries_scanned: selected.len() as u64,
            ids_restored,
        })
    }

    /// Reconcile the bounded append retention sample across a batch of authors.
    ///
    /// When local parallel reads are enabled, scans every author's newest
    /// ordinary-note projection in parallel and verifies all retained IDs in
    /// one batched `by_id` lookup. Falls back to sequential per-author repair
    /// only if any retained ID is missing from `by_id`.
    pub async fn reconcile_authors_note_ids_for_append(
        &self,
        root: &Cid,
        authors: &[(&str, &[StoredNostrEvent])],
    ) -> Result<NostrIdReconciliation, NostrEventStoreError> {
        if authors.is_empty() {
            return Ok(NostrIdReconciliation {
                root: root.clone(),
                entries_scanned: 0,
                ids_restored: 0,
            });
        }
        if authors.len() == 1 || self.index_read_concurrency <= 1 {
            let mut current_root = root.clone();
            let mut entries_scanned = 0u64;
            let mut ids_restored = 0u64;
            for &(author, incoming) in authors {
                let rec = self
                    .reconcile_author_note_ids_for_append(&current_root, author, incoming)
                    .await?;
                current_root = rec.root;
                entries_scanned = entries_scanned.saturating_add(rec.entries_scanned);
                ids_restored = ids_restored.saturating_add(rec.ids_restored);
            }
            return Ok(NostrIdReconciliation {
                root: current_root,
                entries_scanned,
                ids_restored,
            });
        }

        for &(author, incoming) in authors {
            validate_lower_hex(author, 64, "pubkey")?;
            for event in incoming.iter().filter(|event| event.kind == 1) {
                if event.pubkey != author {
                    return Err(NostrEventStoreError::Validation(
                        "incoming note belongs to another author".into(),
                    ));
                }
                validate_lower_hex(&event.id, 64, "event id")?;
            }
        }

        let manifest = self.get_manifest(Some(root)).await?;
        let author_root = manifest.by_author_kind_time.clone().ok_or_else(|| {
            NostrEventStoreError::Validation(
                "ID reconciliation needs an author-kind-time index".into(),
            )
        })?;
        let by_id_root = manifest.by_id.clone().ok_or_else(|| {
            NostrEventStoreError::Validation(
                "ID reconciliation needs an existing by-ID index".into(),
            )
        })?;

        let worker_count = self.index_read_concurrency.min(authors.len()).max(1);
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let worker_results: Vec<Result<Vec<(usize, Vec<(String, Cid)>)>, NostrEventStoreError>> =
            std::thread::scope(|scope| {
                let next_idx = &next_idx;
                let author_root = &author_root;
                let handles = (0..worker_count)
                    .map(|_| {
                        scope.spawn(move || {
                            let mut local = Vec::new();
                            loop {
                                let idx =
                                    next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                let Some(&(author, _)) = authors.get(idx) else {
                                    break;
                                };
                                let prefix = format!("{author}:{}:", pad_kind(1));
                                let end = format!("{author}:{};", pad_kind(1));
                                let rows =
                                    futures::executor::block_on(self.index.range_links_required(
                                        author_root,
                                        &prefix,
                                        &end,
                                        3,
                                        false,
                                    ))?;
                                local.push((idx, rows));
                            }
                            Ok(local)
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

        let mut per_author_selected: Vec<BTreeMap<String, Cid>> =
            vec![BTreeMap::new(); authors.len()];
        for result in worker_results {
            for (idx, rows) in result? {
                per_author_selected[idx].extend(rows);
            }
        }

        let mut incoming_keys = BTreeSet::new();
        let mut incoming_key_authors: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (idx, &(_, incoming)) in authors.iter().enumerate() {
            for event in incoming.iter().filter(|event| event.kind == 1) {
                let key = author_kind_time_key(event);
                incoming_keys.insert(key.clone());
                incoming_key_authors.entry(key).or_default().push(idx);
            }
        }
        if !incoming_keys.is_empty() {
            let found_incoming = self
                .index
                .get_links_required(&author_root, incoming_keys)
                .await?;
            for (key, cid) in found_incoming {
                if let Some(indices) = incoming_key_authors.get(&key) {
                    for &idx in indices {
                        per_author_selected[idx].insert(key.clone(), cid.clone());
                    }
                }
            }
        }

        let mut entries_scanned = 0u64;
        let mut all_ids = BTreeSet::new();
        let mut checks: Vec<(String, Cid)> = Vec::new();
        for (idx, selected) in per_author_selected.into_iter().enumerate() {
            let author = authors[idx].0;
            let prefix = format!("{author}:{}:", pad_kind(1));
            entries_scanned = entries_scanned.saturating_add(selected.len() as u64);
            for (key, cid) in selected {
                let suffix = key.strip_prefix(&prefix).ok_or_else(|| {
                    NostrEventStoreError::Validation(
                        "ID reconciliation escaped author range".into(),
                    )
                })?;
                let (timestamp, id) = suffix.split_once(':').ok_or_else(|| {
                    NostrEventStoreError::Validation("invalid author-kind-time key".into())
                })?;
                validate_lower_hex(timestamp, 16, "reverse timestamp")?;
                validate_lower_hex(id, 64, "event id")?;
                all_ids.insert(id.to_owned());
                checks.push((id.to_owned(), cid));
            }
        }

        if checks.is_empty() {
            return Ok(NostrIdReconciliation {
                root: root.clone(),
                entries_scanned,
                ids_restored: 0,
            });
        }

        let existing = self.index.get_links_required(&by_id_root, all_ids).await?;
        let mut needs_repair = false;
        for (id, cid) in checks {
            match existing.get(&id) {
                Some(found) if found == &cid => {}
                Some(_) => {
                    return Err(NostrEventStoreError::Validation(format!(
                        "by-ID and author projection disagree for {id}"
                    )))
                }
                None => {
                    needs_repair = true;
                }
            }
        }

        if !needs_repair {
            return Ok(NostrIdReconciliation {
                root: root.clone(),
                entries_scanned,
                ids_restored: 0,
            });
        }

        let mut current_root = root.clone();
        let mut total_scanned = 0u64;
        let mut total_restored = 0u64;
        for &(author, incoming) in authors {
            let rec = self
                .reconcile_author_note_ids_for_append(&current_root, author, incoming)
                .await?;
            current_root = rec.root;
            total_scanned = total_scanned.saturating_add(rec.entries_scanned);
            total_restored = total_restored.saturating_add(rec.ids_restored);
        }
        Ok(NostrIdReconciliation {
            root: current_root,
            entries_scanned: total_scanned,
            ids_restored: total_restored,
        })
    }

    async fn reconcile_note_id_entries(
        &self,
        manifest: &mut NostrEventManifest,
        author: &str,
        entries: &[(String, Cid)],
    ) -> Result<u64, NostrEventStoreError> {
        let prefix = format!("{author}:{}:", pad_kind(1));
        let mut ids = Vec::with_capacity(entries.len());
        for (key, _) in entries {
            let suffix = key.strip_prefix(&prefix).ok_or_else(|| {
                NostrEventStoreError::Validation("ID reconciliation escaped author range".into())
            })?;
            let (timestamp, id) = suffix.split_once(':').ok_or_else(|| {
                NostrEventStoreError::Validation("invalid author-kind-time key".into())
            })?;
            validate_lower_hex(timestamp, 16, "reverse timestamp")?;
            validate_lower_hex(id, 64, "event id")?;
            ids.push(id.to_owned());
        }
        let existing = self
            .index
            .get_links_required(
                manifest.by_id.as_ref().expect("checked by-ID root"),
                ids.clone(),
            )
            .await?;
        let mut changes = BTreeMap::new();
        for ((key, cid), id) in entries.iter().zip(ids) {
            match existing.get(&id) {
                Some(found) if found == cid => continue,
                Some(_) => {
                    return Err(NostrEventStoreError::Validation(format!(
                        "by-ID and author projection disagree for {id}"
                    )))
                }
                None => {}
            }
            let event =
                VerifiedStoredNostrEvent::try_from(self.load_event_blob(cid).await?)?.into_stored();
            if event.kind != 1
                || event.pubkey != author
                || event.id != id
                || author_kind_time_key(&event) != *key
            {
                return Err(NostrEventStoreError::Validation(
                    "retained signed note does not match its author projection key".into(),
                ));
            }
            changes.insert(id, Some(cid.clone()));
        }
        let ids_restored = changes.len() as u64;
        if !changes.is_empty() {
            // Only add proven-absent links; never reconstruct any other index.
            manifest.by_id = self
                .index
                .update_links(manifest.by_id.as_ref(), changes)
                .await?;
            self.store.flush_pending().await.map_err(|error| {
                NostrEventStoreError::HashTree(HashTreeError::Store(error.to_string()))
            })?;
        }
        Ok(ids_restored)
    }
}
