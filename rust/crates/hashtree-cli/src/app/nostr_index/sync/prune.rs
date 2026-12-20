//! Delayed grace-window pruner for copy-on-write superseded B-tree nodes in
//! continuous live sync (`catch-up` live loop and `nostr-index sync`).
//!
//! Each live commit replaces root-to-leaf paths across all 9 Nostr indexes
//! (~3k+ B-tree nodes per commit). Reclaiming those superseded nodes after a
//! grace window keeps in-flight readers on slightly older roots working while
//! allowing LMDB to reuse freed internal pages so `data.mdb` does not grow
//! unboundedly from index churn.
//!
//! Safety invariants:
//! - Nodes are only enqueued *after* the newer root is durably synced,
//!   verified, and published.
//! - Any content-addressed hash written by a subsequent commit (for example a
//!   kind-5 delete or replaceable overwrite that recreates an identical older
//!   B-tree node) is scrubbed from all pending batches before deletion so no
//!   live node is ever reclaimed.
//! - Deletion uses `HashtreeStore::delete_many_local_only`, which operates on
//!   the primary writable store/pool even when a read-only migration fallback
//!   blocks full deletes, and fails soft with a warning if a temporary
//!   delete-protection lease is active.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hashtree_cli::HashtreeStore;
use hashtree_core::{Cid, Hash};

pub(in crate::app::nostr_index) const DEFAULT_LIVE_PRUNE_GRACE_SECS: u64 = 900;
const DELETE_CHUNK_SIZE: usize = 4_096;
const MAX_PENDING_HASHES: usize = 2_000_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::nostr_index) struct PruneStepReport {
    pub(in crate::app::nostr_index) pruned_nodes: usize,
    pub(in crate::app::nostr_index) pending_nodes: usize,
}

pub(in crate::app::nostr_index) struct SupersededNodePruner {
    grace: Option<Duration>,
    pending: VecDeque<(Instant, Vec<Hash>)>,
    pending_hashes: usize,
}

impl SupersededNodePruner {
    /// Create a pruner with the given grace window in seconds (`0` disables pruning).
    pub(in crate::app::nostr_index) fn new(grace_secs: u64) -> Self {
        Self {
            grace: (grace_secs > 0).then(|| Duration::from_secs(grace_secs)),
            pending: VecDeque::new(),
            pending_hashes: 0,
        }
    }

    pub(in crate::app::nostr_index) fn is_enabled(&self) -> bool {
        self.grace.is_some()
    }

    pub(in crate::app::nostr_index) fn pending_nodes(&self) -> usize {
        self.pending_hashes
    }

    /// Scrub any hashes recreated by a later commit (and the current live root)
    /// from all pending batches, then enqueue this commit's superseded nodes.
    pub(in crate::app::nostr_index) fn record_commit(
        &mut self,
        now: Instant,
        superseded: &[Cid],
        written_hashes: &HashSet<Hash>,
        live_root: &Cid,
    ) {
        if self.grace.is_none() {
            return;
        }
        self.scrub_revived(written_hashes, live_root);

        let mut seen = HashSet::with_capacity(superseded.len());
        let mut batch = Vec::with_capacity(superseded.len());
        for cid in superseded {
            if cid.hash != live_root.hash
                && !written_hashes.contains(&cid.hash)
                && seen.insert(cid.hash)
            {
                batch.push(cid.hash);
            }
        }
        if !batch.is_empty() {
            self.pending_hashes = self.pending_hashes.saturating_add(batch.len());
            self.pending.push_back((now, batch));
            while self.pending_hashes > MAX_PENDING_HASHES {
                if let Some((_, dropped)) = self.pending.pop_front() {
                    self.pending_hashes = self.pending_hashes.saturating_sub(dropped.len());
                    tracing::warn!(
                        dropped_hashes = dropped.len(),
                        pending_hashes = self.pending_hashes,
                        "Dropped oldest pending superseded-node batch after hitting memory cap"
                    );
                } else {
                    break;
                }
            }
        }
    }

    fn scrub_revived(&mut self, written_hashes: &HashSet<Hash>, live_root: &Cid) {
        if self.pending.is_empty() {
            return;
        }
        let mut remaining_total = 0usize;
        self.pending.retain_mut(|(_, hashes)| {
            hashes.retain(|h| *h != live_root.hash && !written_hashes.contains(h));
            remaining_total = remaining_total.saturating_add(hashes.len());
            !hashes.is_empty()
        });
        self.pending_hashes = remaining_total;
    }

    /// Pop all pending batches whose grace window has elapsed.
    pub(in crate::app::nostr_index) fn drain_expired(
        &mut self,
        now: Instant,
        live_root: &Cid,
    ) -> Vec<Hash> {
        let Some(grace) = self.grace else {
            return Vec::new();
        };
        let mut expired = Vec::new();
        let mut seen = HashSet::new();
        while let Some((committed_at, _)) = self.pending.front() {
            if now.saturating_duration_since(*committed_at) < grace {
                break;
            }
            let (_, batch) = self.pending.pop_front().expect("non-empty front");
            self.pending_hashes = self.pending_hashes.saturating_sub(batch.len());
            for hash in batch {
                if hash != live_root.hash && seen.insert(hash) {
                    expired.push(hash);
                }
            }
        }
        expired
    }

    /// Reclaim all grace-expired superseded nodes from the primary writable
    /// local store in bounded blocking chunks. Never fails the live sync loop:
    /// if a temporary delete-protection lease blocks deletion, logs a warning
    /// and skips that expired batch.
    pub(in crate::app::nostr_index) async fn prune_expired_local<F>(
        &mut self,
        now: Instant,
        live_root: &Cid,
        store: &Arc<HashtreeStore>,
        mut on_deleted: F,
    ) -> PruneStepReport
    where
        F: FnMut(&[Hash]),
    {
        let expired = self.drain_expired(now, live_root);
        if expired.is_empty() {
            return PruneStepReport {
                pruned_nodes: 0,
                pending_nodes: self.pending_hashes,
            };
        }

        let mut total_deleted = 0usize;
        for chunk in expired.chunks(DELETE_CHUNK_SIZE) {
            let chunk_vec = chunk.to_vec();
            let raw_store = store.store_arc();
            let res =
                tokio::task::spawn_blocking(move || raw_store.delete_many_local_only(&chunk_vec))
                    .await;
            match res {
                Ok(Ok(deleted)) => {
                    total_deleted = total_deleted.saturating_add(deleted);
                    on_deleted(chunk);
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        %err,
                        chunk_hashes = chunk.len(),
                        "Skipped superseded live-sync node deletion (store delete unavailable)"
                    );
                    break;
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "Superseded live-sync node deletion task failed"
                    );
                    break;
                }
            }
        }
        if total_deleted > 0 {
            hashtree_cli::diagnostics::trim_process_allocations();
        }
        PruneStepReport {
            pruned_nodes: total_deleted,
            pending_nodes: self.pending_hashes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::Store;
    use hashtree_nostr::{NostrEventStore, StoredNostrEvent};
    use nostr::{EventBuilder, Keys, Kind, Timestamp};
    use tempfile::TempDir;

    fn sign_note(keys: &Keys, content: &str, created_at: u64) -> StoredNostrEvent {
        let ev = EventBuilder::new(Kind::TextNote, content)
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(keys)
            .unwrap();
        hashtree_nostr::stored_event_from_nostr_sdk_event(&ev)
    }

    #[test]
    fn pruner_respects_grace_window_and_scrubs_revived_hashes() {
        let mut pruner = SupersededNodePruner::new(60);
        let t0 = Instant::now();
        let h1 = [0x01u8; 32];
        let h2 = [0x02u8; 32];
        let h3 = [0x03u8; 32];
        let root1 = Cid::public([0x10u8; 32]);
        let root2 = Cid::public([0x20u8; 32]);

        pruner.record_commit(
            t0,
            &[Cid::public(h1), Cid::public(h2)],
            &HashSet::new(),
            &root1,
        );
        assert_eq!(pruner.pending_nodes(), 2);

        // Before grace expires, nothing drains.
        assert!(pruner
            .drain_expired(t0 + Duration::from_secs(30), &root1)
            .is_empty());

        // Subsequent commit recreates `h1` (e.g. kind-5 delete reverts a leaf)
        // and supersedes `h3`. `h1` must be scrubbed from the earlier batch.
        let mut written = HashSet::new();
        written.insert(h1);
        pruner.record_commit(
            t0 + Duration::from_secs(30),
            &[Cid::public(h3)],
            &written,
            &root2,
        );
        assert_eq!(pruner.pending_nodes(), 2);

        // At t0 + 60s, batch 1 expires -> ONLY `h2` drains; `h1` was scrubbed!
        let expired1 = pruner.drain_expired(t0 + Duration::from_secs(60), &root2);
        assert_eq!(expired1, vec![h2]);
        assert_eq!(pruner.pending_nodes(), 1);

        // At t0 + 90s, batch 2 expires -> `h3` drains.
        let expired2 = pruner.drain_expired(t0 + Duration::from_secs(90), &root2);
        assert_eq!(expired2, vec![h3]);
        assert_eq!(pruner.pending_nodes(), 0);
    }

    #[tokio::test]
    async fn pruner_reclaims_superseded_btree_nodes_and_preserves_revived_root() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(HashtreeStore::new(dir.path()).unwrap());
        let read_cache = Arc::new(
            crate::app::nostr_index::catchup::read_cache::CatchupReadCache::new(
                store.store_arc(),
                8 * 1024 * 1024,
            ),
        );
        let event_store = NostrEventStore::new(Arc::clone(&read_cache));

        let author = Keys::generate();
        let n1 = sign_note(&author, "first live note", 1_700_000_000);
        let profile_v1 = hashtree_nostr::stored_event_from_nostr_sdk_event(
            &EventBuilder::new(Kind::Metadata, r#"{"name":"v1"}"#)
                .custom_created_at(Timestamp::from(1_700_000_010))
                .sign_with_keys(&author)
                .unwrap(),
        );
        let profile_v2 = hashtree_nostr::stored_event_from_nostr_sdk_event(
            &EventBuilder::new(Kind::Metadata, r#"{"name":"v2"}"#)
                .custom_created_at(Timestamp::from(1_700_000_020))
                .sign_with_keys(&author)
                .unwrap(),
        );
        let n3 = sign_note(&author, "third live note", 1_700_000_030);

        let mut pruner = SupersededNodePruner::new(60);
        let t0 = Instant::now();

        read_cache.begin_write_tracking();
        let r1 = event_store
            .build_with_superseded_nodes(None, vec![n1.clone()])
            .await
            .unwrap();
        let w1 = read_cache.take_written_hashes();
        let root1 = r1.root.unwrap();
        pruner.record_commit(t0, &r1.superseded_nodes, &w1, &root1);

        read_cache.begin_write_tracking();
        let r2 = event_store
            .build_with_superseded_nodes(Some(&root1), vec![profile_v1.clone()])
            .await
            .unwrap();
        let w2 = read_cache.take_written_hashes();
        let root2 = r2.root.unwrap();
        assert!(!r2.superseded_nodes.is_empty());
        pruner.record_commit(t0, &r2.superseded_nodes, &w2, &root2);

        read_cache.begin_write_tracking();
        let r3 = event_store
            .build_with_superseded_nodes(Some(&root2), vec![profile_v2.clone(), n3.clone()])
            .await
            .unwrap();
        let w3 = read_cache.take_written_hashes();
        let root3 = r3.root.unwrap();
        pruner.record_commit(
            t0 + Duration::from_secs(10),
            &r3.superseded_nodes,
            &w3,
            &root3,
        );

        // Before grace elapses, old root1 is still readable for in-flight readers.
        let early = pruner
            .prune_expired_local(t0 + Duration::from_secs(20), &root3, &store, |h| {
                read_cache.forget(h)
            })
            .await;
        assert_eq!(early.pruned_nodes, 0);
        assert!(store.store_arc().get(&root1.hash).await.unwrap().is_some());

        // After grace elapses, superseded nodes are deleted while root3 remains 100% valid.
        let pruned = pruner
            .prune_expired_local(t0 + Duration::from_secs(120), &root3, &store, |h| {
                read_cache.forget(h)
            })
            .await;
        assert!(
            pruned.pruned_nodes > 0,
            "expected superseded nodes to be pruned"
        );
        assert_eq!(pruned.pending_nodes, 0);
        assert!(store.store_arc().get(&root1.hash).await.unwrap().is_none());

        event_store
            .validate_index_root(Some(&root3))
            .await
            .expect("current root must remain completely valid after pruning");
        assert!(event_store
            .get_by_id(Some(&root3), &n1.id)
            .await
            .unwrap()
            .is_some());
        assert!(event_store
            .get_by_id(Some(&root3), &n3.id)
            .await
            .unwrap()
            .is_some());
        assert!(event_store
            .get_by_id(Some(&root3), &profile_v2.id)
            .await
            .unwrap()
            .is_some());
        assert!(event_store
            .get_by_id(Some(&root3), &profile_v1.id)
            .await
            .unwrap()
            .is_none());
    }
}
