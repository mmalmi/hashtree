use async_trait::async_trait;
use futures::executor::block_on;
use hashtree_core::{
    Cid, Hash, HashTree, HashTreeConfig, LinkType, MemoryStore, Store, StoreError,
};
use hashtree_index::{BTree, BTreeOptions};
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

#[derive(Default)]
struct LocalStore {
    inner: MemoryStore,
    probing: AtomicBool,
    active: AtomicUsize,
    peak: AtomicUsize,
    reads: AtomicUsize,
}

#[async_trait]
impl Store for LocalStore {
    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if !self.probing.load(Ordering::SeqCst) {
            return self.inner.get(hash).await;
        }
        let n = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(n, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(2));
        let result = self.inner.get(hash).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }
    async fn put(&self, hash: Hash, bytes: Vec<u8>) -> Result<bool, StoreError> {
        self.inner.put(hash, bytes).await
    }
    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.inner.has(hash).await
    }
    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.inner.delete(hash).await
    }
}

fn target(n: usize) -> Cid {
    let mut hash = [0; 32];
    hash[..8].copy_from_slice(&(n as u64).to_be_bytes());
    Cid { hash, key: None }
}

#[test]
fn required_bulk_lookup_overlaps_blocking_reads_without_amplifying_them() {
    block_on(async {
        let store = Arc::new(LocalStore::default());
        let serial = BTree::new(store.clone(), BTreeOptions { order: Some(8) });
        let root = serial
            .build_links((0..2048).map(|n| (format!("k{n:05}"), target(n))))
            .await
            .unwrap()
            .unwrap();
        let keys = (0..2048)
            .step_by(7)
            .map(|n| format!("k{n:05}"))
            .chain(["missing".into()])
            .collect::<Vec<_>>();
        store.reads.store(0, Ordering::SeqCst);
        let expected = serial
            .get_links_required(&root, keys.clone())
            .await
            .unwrap();
        let serial_reads = store.reads.load(Ordering::SeqCst);
        for workers in [2, 4, 8, 16] {
            let parallel = BTree::new(store.clone(), BTreeOptions { order: Some(8) })
                .with_read_concurrency(workers);
            store.peak.store(0, Ordering::SeqCst);
            store.reads.store(0, Ordering::SeqCst);
            store.probing.store(true, Ordering::SeqCst);
            let found = parallel
                .get_links_required(&root, keys.clone())
                .await
                .unwrap();
            store.probing.store(false, Ordering::SeqCst);
            assert_eq!(found, expected);
            assert_eq!(
                store.reads.load(Ordering::SeqCst),
                serial_reads,
                "parallel reads must visit each selected node only once"
            );
            assert!(
                (2..=workers).contains(&store.peak.load(Ordering::SeqCst)),
                "independent blocking reads must overlap within the requested bound"
            );
            assert_eq!(store.active.load(Ordering::SeqCst), 0);
        }
    });
}

#[test]
fn optional_bulk_lookup_used_by_append_precheck_honors_read_workers() {
    block_on(async {
        let store = Arc::new(LocalStore::default());
        let serial = BTree::new(store.clone(), BTreeOptions { order: Some(8) });
        let root = serial
            .build_links((0..2048).map(|n| (format!("k{n:05}"), target(n))))
            .await
            .unwrap()
            .unwrap();
        let keys = (0..2048)
            .step_by(7)
            .map(|n| format!("k{n:05}"))
            .chain(["missing".into(), "k00000".into()])
            .collect::<Vec<_>>();
        store.reads.store(0, Ordering::SeqCst);
        let expected = serial.get_links(Some(&root), keys.clone()).await.unwrap();
        let reads = store.reads.load(Ordering::SeqCst);
        for workers in [1, 2, 4, 8, 16] {
            store.peak.store(0, Ordering::SeqCst);
            store.reads.store(0, Ordering::SeqCst);
            store.probing.store(true, Ordering::SeqCst);
            let started = std::time::Instant::now();
            let result = BTree::new(store.clone(), BTreeOptions { order: Some(8) })
                .with_read_concurrency(workers)
                .get_links(Some(&root), keys.clone())
                .await
                .unwrap();
            let peak = store.peak.load(Ordering::SeqCst);
            assert_eq!(result, expected);
            assert_eq!(
                store.reads.load(Ordering::SeqCst),
                reads,
                "no additional tree reads"
            );
            assert_eq!(store.active.load(Ordering::SeqCst), 0);
            assert!(
                peak <= workers && (workers == 1 || peak >= 2),
                "append precheck requested {workers} workers but reached {peak}"
            );
            println!(
                "optional lookup: workers={workers} reads={reads} peak={peak} elapsed_ms={}",
                started.elapsed().as_millis()
            );
        }
    });
}

#[test]
fn optional_parallel_lookup_preserves_absent_branch_and_empty_root_semantics() {
    block_on(async {
        let store = Arc::new(LocalStore::default());
        let serial = BTree::new(store.clone(), BTreeOptions { order: Some(8) });
        let root = serial
            .build_links((0..512).map(|n| (format!("k{n:05}"), target(n))))
            .await
            .unwrap()
            .unwrap();
        let tree = HashTree::new(HashTreeConfig::new(store.clone()));
        let first = tree.list_directory_required(&root).await.unwrap().remove(0);
        store.delete(&first.hash).await.unwrap();
        let keys = (0..512).map(|n| format!("k{n:05}")).collect::<Vec<_>>();
        let expected = serial.get_links(Some(&root), keys.clone()).await.unwrap();
        assert!(!expected.is_empty() && expected.len() < keys.len());
        let parallel =
            BTree::new(store.clone(), BTreeOptions { order: Some(8) }).with_read_concurrency(8);
        assert_eq!(
            parallel.get_links(Some(&root), keys.clone()).await.unwrap(),
            expected
        );
        assert!(parallel.get_links(None, keys).await.unwrap().is_empty());
        assert!(parallel
            .get_links(Some(&root), Vec::new())
            .await
            .unwrap()
            .is_empty());
        assert_eq!(store.active.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn narrow_root_still_uses_independent_descendant_reads() {
    block_on(async {
        let store = Arc::new(LocalStore::default());
        let serial = BTree::new(store.clone(), BTreeOptions::default());
        let root = serial
            .build_links((0..32768).map(|n| (format!("k{n:05}"), target(n))))
            .await
            .unwrap()
            .unwrap();
        let keys = (0..32768)
            .step_by(127)
            .take(256)
            .map(|n| format!("k{n:05}"))
            .collect::<Vec<_>>();
        store.reads.store(0, Ordering::SeqCst);
        let expected = serial
            .get_links_required(&root, keys.clone())
            .await
            .unwrap();
        let serial_reads = store.reads.load(Ordering::SeqCst);
        store.reads.store(0, Ordering::SeqCst);
        store.probing.store(true, Ordering::SeqCst);
        let found = BTree::new(store.clone(), BTreeOptions::default())
            .with_read_concurrency(8)
            .get_links_required(&root, keys)
            .await
            .unwrap();
        assert_eq!(found, expected);
        assert_eq!(store.reads.load(Ordering::SeqCst), serial_reads);
        assert!(
            (4..=8).contains(&store.peak.load(Ordering::SeqCst)),
            "a two-child root must not cap independent descendant reads at two"
        );
        assert_eq!(store.active.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn narrow_root_bulk_update_preserves_order_and_uses_available_workers() {
    block_on(async {
        let store = Arc::new(LocalStore::default());
        let serial = BTree::new(store.clone(), BTreeOptions::default()).with_update_concurrency(1);
        let root = serial
            .build_links((0..32768).map(|n| (format!("k{n:05}"), target(n))))
            .await
            .unwrap()
            .unwrap();
        let changes = (0..32768)
            .step_by(63)
            .take(512)
            .map(|n| (format!("k{n:05}"), (n % 5 != 0).then(|| target(n + 50000))))
            .collect::<Vec<_>>();
        store.reads.store(0, Ordering::SeqCst);
        let expected = serial
            .update_links_with_superseded(Some(&root), changes.clone())
            .await
            .unwrap();
        let expected_reads = store.reads.load(Ordering::SeqCst);
        for workers in [1, 2, 4, 8, 16] {
            store.reads.store(0, Ordering::SeqCst);
            store.peak.store(0, Ordering::SeqCst);
            store.probing.store(true, Ordering::SeqCst);
            let started = std::time::Instant::now();
            let result = BTree::new(store.clone(), BTreeOptions::default())
                .with_update_concurrency(workers)
                .update_links_with_superseded(Some(&root), changes.clone())
                .await
                .unwrap();
            store.probing.store(false, Ordering::SeqCst);
            assert_eq!(result.root, expected.root);
            assert_eq!(result.superseded_nodes, expected.superseded_nodes);
            assert_eq!(store.reads.load(Ordering::SeqCst), expected_reads);
            assert_eq!(store.active.load(Ordering::SeqCst), 0);
            let peak = store.peak.load(Ordering::SeqCst);
            assert!(
                (workers.min(4)..=workers).contains(&peak),
                "{workers} workers reached only {peak} despite independent descendants"
            );
            println!("update frontier: workers={workers} reads={expected_reads} peak={peak} elapsed_ms={}", started.elapsed().as_millis());
        }
    });
}

#[test]
fn parallel_update_frontier_preserves_splits_empty_and_unchanged_nodes() {
    block_on(async {
        let store = Arc::new(LocalStore::default());
        let serial =
            BTree::new(store.clone(), BTreeOptions { order: Some(8) }).with_update_concurrency(1);
        let root = serial
            .build_links((0..1024).map(|n| (format!("k{n:05}"), target(n))))
            .await
            .unwrap()
            .unwrap();
        let cases = [
            (0..1024)
                .map(|n| (format!("k{n:05}"), Some(target(n))))
                .collect::<Vec<_>>(),
            (0..1024).map(|n| (format!("k{n:05}"), None)).collect(),
            (0..1024)
                .map(|n| (format!("k{n:05}:new"), Some(target(n + 2000))))
                .collect(),
        ];
        for changes in cases {
            store.reads.store(0, Ordering::SeqCst);
            let expected = serial
                .update_links_with_superseded(Some(&root), changes.clone())
                .await
                .unwrap();
            let reads = store.reads.load(Ordering::SeqCst);
            for workers in [2, 4, 8, 16] {
                store.reads.store(0, Ordering::SeqCst);
                let actual = BTree::new(store.clone(), BTreeOptions { order: Some(8) })
                    .with_update_concurrency(workers)
                    .update_links_with_superseded(Some(&root), changes.clone())
                    .await
                    .unwrap();
                assert_eq!(actual.root, expected.root);
                assert_eq!(actual.superseded_nodes, expected.superseded_nodes);
                assert_eq!(store.reads.load(Ordering::SeqCst), reads);
                assert_eq!(store.active.load(Ordering::SeqCst), 0);
            }
        }
    });
}

#[test]
fn parallel_update_missing_descendant_joins_workers_and_preserves_old_root() {
    block_on(async {
        let store = Arc::new(LocalStore::default());
        let index = BTree::new(store.clone(), BTreeOptions { order: Some(8) });
        let root = index
            .build_links((0..4096).map(|n| (format!("k{n:05}"), target(n))))
            .await
            .unwrap()
            .unwrap();
        let tree = HashTree::new(HashTreeConfig::new(store.clone()));
        let original_root = store.get(&root.hash).await.unwrap();
        let mut leaf = root.clone();
        loop {
            let entries = tree.list_directory_required(&leaf).await.unwrap();
            if entries[0].link_type != LinkType::Dir {
                break;
            }
            let entry = &entries[entries.len() / 2];
            leaf = Cid {
                hash: entry.hash,
                key: entry.key,
            };
        }
        store.delete(&leaf.hash).await.unwrap();
        for workers in [2, 4, 8, 16] {
            store.probing.store(true, Ordering::SeqCst);
            assert!(BTree::new(store.clone(), BTreeOptions { order: Some(8) })
                .with_update_concurrency(workers)
                .update_links_with_superseded(
                    Some(&root),
                    (0..4096).map(|n| (format!("k{n:05}"), Some(target(n + 5000))))
                )
                .await
                .is_err());
            assert_eq!(
                store.active.load(Ordering::SeqCst),
                0,
                "error must join all workers"
            );
            store.probing.store(false, Ordering::SeqCst);
            assert_eq!(store.get(&root.hash).await.unwrap(), original_root);
        }
    });
}

#[test]
fn required_parallel_lookup_never_turns_a_missing_branch_into_partial_success() {
    block_on(async {
        let store = Arc::new(LocalStore::default());
        let index =
            BTree::new(store.clone(), BTreeOptions { order: Some(8) }).with_read_concurrency(4);
        let root = index
            .build_links((0..512).map(|n| (format!("k{n:05}"), target(n))))
            .await
            .unwrap()
            .unwrap();
        let tree = HashTree::new(HashTreeConfig::new(store.clone()));
        let mut leaf = root.clone();
        loop {
            let entries = tree.list_directory_required(&leaf).await.unwrap();
            if entries[0].link_type != LinkType::Dir {
                break;
            }
            leaf = Cid {
                hash: entries[0].hash,
                key: entries[0].key,
            };
        }
        store.delete(&leaf.hash).await.unwrap();
        store.probing.store(true, Ordering::SeqCst);
        assert!(index
            .get_links_required(&root, (0..512).map(|n| format!("k{n:05}")))
            .await
            .is_err());
        assert_eq!(
            store.active.load(Ordering::SeqCst),
            0,
            "failure must join every read worker"
        );
    });
}

#[test]
fn empty_and_duplicate_required_queries_preserve_exact_results() {
    block_on(async {
        let store = Arc::new(LocalStore::default());
        let index =
            BTree::new(store.clone(), BTreeOptions { order: Some(8) }).with_read_concurrency(4);
        let root = index
            .build_links([(String::from("a"), target(1))])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            index.get_links_required(&root, Vec::new()).await.unwrap(),
            BTreeMap::new()
        );
        assert_eq!(
            index
                .get_links_required(&root, ["a".into(), "a".into(), "absent".into()])
                .await
                .unwrap(),
            BTreeMap::from([("a".into(), target(1))])
        );
    });
}

#[test]
fn small_batch_lookup_and_update_overlap_reads_and_preserve_escaped_key_parity() {
    block_on(async {
        let store = Arc::new(LocalStore::default());
        let serial = BTree::new(store.clone(), BTreeOptions { order: Some(8) })
            .with_read_concurrency(1)
            .with_update_concurrency(1);
        let parallel = BTree::new(store.clone(), BTreeOptions { order: Some(8) })
            .with_read_concurrency(8)
            .with_update_concurrency(8);

        let initial_entries = (0..512usize).map(|n| {
            let key = if n % 17 == 0 {
                format!("k/{n:05}%25\0tag")
            } else {
                format!("k{n:05}")
            };
            (key, target(n))
        });
        let root = serial.build_links(initial_entries).await.unwrap().unwrap();

        // 3-key lookup (below old threshold of 32) overlaps reads across workers.
        let small_keys = vec![
            "k/00000%25\0tag".to_string(),
            "k00250".to_string(),
            "k00511".to_string(),
            "missing".to_string(),
        ];
        store.peak.store(0, Ordering::SeqCst);
        store.probing.store(true, Ordering::SeqCst);
        let found_parallel = parallel
            .get_links(Some(&root), small_keys.clone())
            .await
            .unwrap();
        let lookup_peak = store.peak.load(Ordering::SeqCst);
        store.probing.store(false, Ordering::SeqCst);
        let found_serial = serial.get_links(Some(&root), small_keys).await.unwrap();
        assert_eq!(found_parallel, found_serial);
        assert_eq!(found_parallel.len(), 3);
        assert!(
            lookup_peak >= 2,
            "3-key lookup with 8 workers should overlap reads, peak={lookup_peak}"
        );

        // 16-key update (below old threshold of 256) with inserts, overwrites, deletes, and escaped keys.
        let mut changes = Vec::new();
        for i in 0..8usize {
            let k = format!("k{:05}", i * 60 + 1);
            changes.push((k, Some(target(10_000 + i))));
        }
        for i in 0..4usize {
            let k = format!("k/{:05}%25\0tag", i * 17);
            changes.push((k, None));
        }
        for i in 0..4usize {
            let k = format!("k/{:05}%25\0new", i * 100 + 5);
            changes.push((k, Some(target(20_000 + i))));
        }
        store.peak.store(0, Ordering::SeqCst);
        store.probing.store(true, Ordering::SeqCst);
        let upd_parallel = parallel
            .update_links_with_superseded(Some(&root), changes.clone())
            .await
            .unwrap();
        let update_peak = store.peak.load(Ordering::SeqCst);
        store.probing.store(false, Ordering::SeqCst);
        let upd_serial = serial
            .update_links_with_superseded(Some(&root), changes)
            .await
            .unwrap();
        assert_eq!(upd_parallel.root, upd_serial.root);
        assert!(
            update_peak >= 2,
            "16-key update with 8 workers should overlap reads, peak={update_peak}"
        );
    });
}

#[derive(Default)]
struct BatchLocalStore {
    inner: MemoryStore,
    batch_calls: AtomicUsize,
    single_gets: AtomicUsize,
}

#[async_trait]
impl Store for BatchLocalStore {
    async fn put(&self, hash: Hash, bytes: Vec<u8>) -> Result<bool, StoreError> {
        self.inner.put(hash, bytes).await
    }
    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.single_gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(hash).await
    }
    fn supports_batch_get(&self) -> bool {
        true
    }
    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.batch_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_many(hashes).await
    }
    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.inner.has(hash).await
    }
    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.inner.delete(hash).await
    }
}

#[test]
fn batch_get_bfs_lookup_and_update_match_serial_and_batch_per_level() {
    block_on(async {
        let serial_store = Arc::new(LocalStore::default());
        let batch_store = Arc::new(BatchLocalStore::default());

        let initial_entries: Vec<(String, Cid)> = (0..2048usize)
            .map(|n| {
                let key = if n % 29 == 0 {
                    format!("k/{n:05}%25\0tag")
                } else {
                    format!("k{n:05}")
                };
                (key, target(n))
            })
            .collect();

        let serial = BTree::new(serial_store.clone(), BTreeOptions { order: Some(8) })
            .with_read_concurrency(1)
            .with_update_concurrency(1);
        let batch = BTree::new(batch_store.clone(), BTreeOptions { order: Some(8) })
            .with_read_concurrency(8)
            .with_update_concurrency(8);

        let root_serial = serial
            .build_links(initial_entries.clone())
            .await
            .unwrap()
            .unwrap();
        let root_batch = batch.build_links(initial_entries).await.unwrap().unwrap();
        assert_eq!(root_serial, root_batch);

        // Bulk required and optional lookups must use get_many per BFS level and match serial.
        let keys: Vec<String> = (0..2048usize)
            .step_by(5)
            .map(|n| {
                if n % 29 == 0 {
                    format!("k/{n:05}%25\0tag")
                } else {
                    format!("k{n:05}")
                }
            })
            .chain(["missing-a".into(), "missing-z".into()])
            .collect();
        let expected_req = serial
            .get_links_required(&root_serial, keys.clone())
            .await
            .unwrap();
        batch_store.batch_calls.store(0, Ordering::SeqCst);
        batch_store.single_gets.store(0, Ordering::SeqCst);
        let actual_req = batch
            .get_links_required(&root_batch, keys.clone())
            .await
            .unwrap();
        assert_eq!(actual_req, expected_req);
        let req_batches = batch_store.batch_calls.load(Ordering::SeqCst);
        assert!(
            (2..=12).contains(&req_batches),
            "expected one get_many wave per tree level, got {req_batches}"
        );
        // Only the root check may use single_get; all internal BFS levels use get_many.
        assert!(
            batch_store.single_gets.load(Ordering::SeqCst) <= 1,
            "unexpected single gets during batch BFS lookup: {}",
            batch_store.single_gets.load(Ordering::SeqCst)
        );

        let expected_opt = serial
            .get_links(Some(&root_serial), keys.clone())
            .await
            .unwrap();
        batch_store.batch_calls.store(0, Ordering::SeqCst);
        let actual_opt = batch.get_links(Some(&root_batch), keys).await.unwrap();
        assert_eq!(actual_opt, expected_opt);
        assert!(batch_store.batch_calls.load(Ordering::SeqCst) >= 2);

        // Bulk update (inserts, overwrites, deletes, unchanged) must match serial root & superseded_nodes.
        let mut changes = Vec::new();
        for n in (0..2048usize).step_by(9) {
            let key = if n % 29 == 0 {
                format!("k/{n:05}%25\0tag")
            } else {
                format!("k{n:05}")
            };
            let value = match n % 4 {
                0 => None,
                1 => Some(target(n)), // unchanged
                _ => Some(target(n + 90_000)),
            };
            changes.push((key, value));
        }
        for n in 0..128usize {
            changes.push((format!("k{n:05}:inserted"), Some(target(200_000 + n))));
        }
        let expected_upd = serial
            .update_links_with_superseded(Some(&root_serial), changes.clone())
            .await
            .unwrap();
        batch_store.batch_calls.store(0, Ordering::SeqCst);
        batch_store.single_gets.store(0, Ordering::SeqCst);
        let actual_upd = batch
            .update_links_with_superseded(Some(&root_batch), changes)
            .await
            .unwrap();
        assert_eq!(actual_upd.root, expected_upd.root);
        assert_eq!(actual_upd.superseded_nodes, expected_upd.superseded_nodes);
        let upd_batches = batch_store.batch_calls.load(Ordering::SeqCst);
        assert!(
            (2..=12).contains(&upd_batches),
            "expected one get_many wave per tree level during update, got {upd_batches}"
        );
        assert!(
            batch_store.single_gets.load(Ordering::SeqCst) <= 1,
            "unexpected single gets during batch BFS update: {}",
            batch_store.single_gets.load(Ordering::SeqCst)
        );

        // Multi-tree unified wave lookup & update must match serial roots and superseded_nodes
        // while combining all trees into a single BFS wave per tree depth.
        let mut serial_roots = Vec::new();
        let mut batch_roots = Vec::new();
        let mut multi_queries = Vec::new();
        let mut multi_changes = Vec::new();
        for t in 0..4usize {
            let init: Vec<(String, Cid)> = (0..512usize)
                .map(|n| (format!("t{t}:k{n:05}"), target(t * 10_000 + n)))
                .collect();
            let sr = serial.build_links(init.clone()).await.unwrap();
            let br = batch.build_links(init).await.unwrap();
            assert_eq!(sr, br);
            serial_roots.push(sr);
            batch_roots.push(br);
            multi_queries.push((
                (0..512usize)
                    .step_by(11)
                    .map(|n| format!("t{t}:k{n:05}"))
                    .chain([format!("t{t}:missing")])
                    .collect::<Vec<_>>(),
            ));
            let ch: Vec<(String, Option<Cid>)> = (0..512usize)
                .step_by(13)
                .map(|n| {
                    let v = if n % 2 == 0 {
                        None
                    } else {
                        Some(target(500_000 + t * 10_000 + n))
                    };
                    (format!("t{t}:k{n:05}"), v)
                })
                .chain((0..32usize).map(|n| (format!("t{t}:new{n:04}"), Some(target(800_000 + n)))))
                .collect();
            multi_changes.push(ch);
        }

        let mut expected_multi_lookup = Vec::new();
        for (root, (q,)) in serial_roots.iter().zip(&multi_queries) {
            expected_multi_lookup.push(
                serial
                    .get_links_required(root.as_ref().unwrap(), q.clone())
                    .await
                    .unwrap(),
            );
        }
        batch_store.batch_calls.store(0, Ordering::SeqCst);
        let actual_multi_lookup = batch
            .get_many_tree_links(
                batch_roots
                    .iter()
                    .cloned()
                    .zip(multi_queries.into_iter().map(|(q,)| q))
                    .collect(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(actual_multi_lookup, expected_multi_lookup);
        assert!(
            batch_store.batch_calls.load(Ordering::SeqCst) <= 6,
            "expected unified waves across all 4 trees, got {}",
            batch_store.batch_calls.load(Ordering::SeqCst)
        );

        let mut expected_multi_upd = Vec::new();
        for (root, ch) in serial_roots.iter().zip(&multi_changes) {
            expected_multi_upd.push(
                serial
                    .update_links_with_superseded(root.as_ref(), ch.clone())
                    .await
                    .unwrap(),
            );
        }
        batch_store.batch_calls.store(0, Ordering::SeqCst);
        let actual_multi_upd = batch
            .update_many_links_with_superseded(
                batch_roots.into_iter().zip(multi_changes).collect(),
            )
            .await
            .unwrap();
        for (actual, expected) in actual_multi_upd.iter().zip(&expected_multi_upd) {
            assert_eq!(actual.root, expected.root);
            assert_eq!(actual.superseded_nodes, expected.superseded_nodes);
        }
        assert!(
            batch_store.batch_calls.load(Ordering::SeqCst) <= 6,
            "expected unified update waves across all 4 trees, got {}",
            batch_store.batch_calls.load(Ordering::SeqCst)
        );
    });
}
