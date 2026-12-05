use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::executor::block_on;
use hashtree_core::{
    Cid, DirEntry, Hash, HashTree, HashTreeConfig, HashTreeError, LinkType, MemoryStore, Store,
    StoreError,
};
use hashtree_index::{escape_key, BTree, BTreeOptions};

fn cid_from_hex(hex: &str) -> Cid {
    let bytes = hex::decode(hex).unwrap();
    let hash: [u8; 32] = bytes.try_into().unwrap();
    Cid { hash, key: None }
}

#[derive(Default)]
struct CountingStore {
    inner: MemoryStore,
    gets: AtomicUsize,
    puts: AtomicUsize,
}

impl CountingStore {
    fn reset_gets(&self) {
        self.gets.store(0, Ordering::Relaxed);
    }

    fn reset(&self) {
        self.gets.store(0, Ordering::Relaxed);
        self.puts.store(0, Ordering::Relaxed);
    }

    fn gets(&self) -> usize {
        self.gets.load(Ordering::Relaxed)
    }

    fn puts(&self) -> usize {
        self.puts.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl Store for CountingStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.puts.fetch_add(1, Ordering::Relaxed);
        self.inner.put(hash, data).await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        self.inner.get(hash).await
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.inner.has(hash).await
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.inner.delete(hash).await
    }
}

#[derive(Default)]
struct ConcurrentReadStore {
    inner: MemoryStore,
    probe_enabled: AtomicBool,
    active_gets: AtomicUsize,
    max_active_gets: AtomicUsize,
}

impl ConcurrentReadStore {
    fn start_probe(&self) {
        self.active_gets.store(0, Ordering::SeqCst);
        self.max_active_gets.store(0, Ordering::SeqCst);
        self.probe_enabled.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl Store for ConcurrentReadStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.inner.put(hash, data).await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if !self.probe_enabled.load(Ordering::SeqCst) {
            return self.inner.get(hash).await;
        }
        let active = self.active_gets.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active_gets.fetch_max(active, Ordering::SeqCst);
        // Hold the first probed synchronous read briefly. Real worker threads
        // can enter another read concurrently; future-only fan-out on one
        // executor thread cannot, which is exactly what this test distinguishes.
        if self.max_active_gets.load(Ordering::SeqCst) < 2 {
            for _ in 0..1_000 {
                if self.active_gets.load(Ordering::SeqCst) > 1 {
                    break;
                }
                std::thread::yield_now();
            }
        }
        let result = self.inner.get(hash).await;
        self.active_gets.fetch_sub(1, Ordering::SeqCst);
        result
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.inner.has(hash).await
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.inner.delete(hash).await
    }
}

fn cid_from_seed(seed: usize) -> Cid {
    let mut hash = [0_u8; 32];
    hash[..8].copy_from_slice(&(seed as u64).to_be_bytes());
    Cid { hash, key: None }
}

fn strip_internal_counts<'a, S: Store + 'a>(
    tree: &'a HashTree<S>,
    node: Cid,
) -> Pin<Box<dyn Future<Output = Result<Cid, HashTreeError>> + 'a>> {
    Box::pin(async move {
        let entries = tree.list_directory(&node).await?;
        if entries.iter().any(|entry| entry.link_type != LinkType::Dir) {
            return Ok(node);
        }

        let mut legacy_entries = Vec::with_capacity(entries.len());
        for entry in entries {
            let child = strip_internal_counts(
                tree,
                Cid {
                    hash: entry.hash,
                    key: entry.key,
                },
            )
            .await?;
            legacy_entries
                .push(DirEntry::from_cid(entry.name, &child).with_link_type(LinkType::Dir));
        }
        tree.put_directory(legacy_entries).await
    })
}

#[test]
fn string_values_support_get_and_range() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(store, BTreeOptions { order: Some(4) });

        let mut root = None;
        for key in ["user:002", "user:001", "other:001", "user:003"] {
            root = Some(btree.insert(root.as_ref(), key, key).await.unwrap());
        }

        assert_eq!(
            btree.get(root.as_ref(), "user:001").await.unwrap(),
            Some("user:001".into())
        );
        assert_eq!(
            btree.prefix(root.as_ref().unwrap(), "user:").await.unwrap(),
            vec![
                ("user:001".to_string(), "user:001".to_string()),
                ("user:002".to_string(), "user:002".to_string()),
                ("user:003".to_string(), "user:003".to_string()),
            ]
        );
    });
}

#[test]
fn bulk_string_changes_match_map_semantics() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(store, BTreeOptions { order: Some(4) });
        let initial = (0..40)
            .map(|index| (format!("key:{index:03}"), format!("value:{index:03}")))
            .collect::<BTreeMap<_, _>>();
        let root = btree
            .build(initial.clone())
            .await
            .unwrap()
            .expect("initial root");
        let changes = vec![
            ("key:003".to_string(), None),
            ("key:019".to_string(), Some("replacement".to_string())),
            ("key:041".to_string(), Some("added".to_string())),
        ];

        let updated = btree
            .update(Some(&root), changes.clone())
            .await
            .unwrap()
            .expect("updated root");
        let mut expected = initial;
        for (key, value) in changes {
            match value {
                Some(value) => {
                    expected.insert(key, value);
                }
                None => {
                    expected.remove(&key);
                }
            }
        }
        assert_eq!(
            btree.entries(Some(&updated)).await.unwrap(),
            expected.into_iter().collect::<Vec<_>>()
        );
    });
}

#[test]
fn sorted_link_build_streams_without_reading_existing_nodes() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) });
        let entries = (0..10_000).flat_map(|index| {
            let key = format!("key:{index:05}");
            [
                (key.clone(), cid_from_seed(index)),
                (key, cid_from_seed(index + 20_000)),
            ]
        });

        let root = btree
            .build_sorted_links(entries)
            .await
            .expect("stream sorted links")
            .expect("sorted root");
        let expected = btree
            .build_links((0..10_000).flat_map(|index| {
                let key = format!("key:{index:05}");
                [
                    (key.clone(), cid_from_seed(index)),
                    (key, cid_from_seed(index + 20_000)),
                ]
            }))
            .await
            .expect("ordinary bulk links")
            .expect("ordinary root");

        assert_eq!(store.gets(), 0, "bulk construction must not read old nodes");
        assert_eq!(root, expected, "streaming and collected roots must match");
        assert_eq!(
            btree.count_stored_links(Some(&root)).await.unwrap(),
            Some(10_000)
        );
        assert_eq!(
            btree.get_link(Some(&root), "key:04200").await.unwrap(),
            Some(cid_from_seed(24_200)),
            "the last value for an adjacent duplicate key must win"
        );
    });
}

#[test]
fn link_btree_matches_typescript_fixture_root() {
    block_on(async {
        #[derive(serde::Deserialize)]
        struct Root {
            hash: String,
            key: String,
            #[serde(default)]
            blocks: BTreeMap<String, String>,
        }
        impl Root {
            fn cid(&self) -> Cid {
                Cid::encrypted(
                    cid_from_hex(&self.hash).hash,
                    hashtree_core::ObjectKey::from_hex(&self.key).unwrap(),
                )
            }
        }
        #[derive(serde::Deserialize)]
        struct Fixture {
            order: usize,
            entries: Vec<(String, String)>,
            legacy: Root,
            versioned: Root,
        }
        let fixture: Fixture =
            serde_json::from_str(include_str!("fixtures/link-btree.json")).unwrap();
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(
            Arc::clone(&store),
            BTreeOptions {
                order: Some(fixture.order),
            },
        );
        let mut root = None;
        for (key, value) in &fixture.entries {
            root = Some(
                btree
                    .insert_link(root.as_ref(), key, &cid_from_hex(value))
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(root.unwrap(), fixture.versioned.cid());

        // Stored by the published TypeScript index 0.1.14 with core 0.3.2.
        for (hash, bytes) in &fixture.legacy.blocks {
            let bytes = hex::decode(bytes).unwrap();
            assert_eq!(hex::encode(hashtree_core::sha256(&bytes)), *hash);
            store.put(cid_from_hex(hash).hash, bytes).await.unwrap();
        }
        let mut expected = fixture.entries.clone();
        expected.sort();
        for root in [fixture.legacy.cid(), fixture.versioned.cid()] {
            let rows = btree.prefix_links(&root, "author").await.unwrap();
            assert_eq!(
                rows.into_iter()
                    .map(|(key, cid)| (key, hex::encode(cid.hash)))
                    .collect::<Vec<_>>(),
                expected
            );
        }
    });
}

#[test]
fn bulk_link_build_matches_incremental_entries() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(4) });

        let fixtures = [
            (
                "author3:fffffffffffffff2:event-f",
                cid_from_hex("101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f"),
            ),
            (
                "author1:fffffffffffffff5:event-a",
                cid_from_hex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"),
            ),
            (
                "author1:fffffffffffffff4:event-b",
                cid_from_hex("fffefdfcfbfaf9f8f7f6f5f4f3f2f1f0efeeedecebeae9e8e7e6e5e4e3e2e1e0"),
            ),
            (
                "author2:fffffffffffffff6:event-c",
                cid_from_hex("00070e151c232a31383f464d545b626970777e858c939aa1a8afb6bdc4cbd2d9"),
            ),
            (
                "author1:00000001:fffffffffffffff3:event-d",
                cid_from_hex("000d1a2734414e5b6875828f9ca9b6c3d0ddeaf704111e2b3845525f6c798693"),
            ),
            (
                "author2:fffffffffffffff1:event-e",
                cid_from_hex("303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f"),
            ),
            (
                "author2:fffffffffffffff0:event-g",
                cid_from_hex("505152535455565758595a5b5c5d5e5f606162636465666768696a6b6c6d6e6f"),
            ),
        ];

        let mut incremental_root = None;
        for (key, cid) in fixtures.iter() {
            incremental_root = Some(
                btree
                    .insert_link_unchecked(incremental_root.as_ref(), key, cid)
                    .await
                    .unwrap(),
            );
        }

        let bulk_root = btree
            .build_links(
                fixtures
                    .iter()
                    .map(|(key, cid)| ((*key).to_string(), cid.clone())),
            )
            .await
            .unwrap()
            .expect("bulk root");
        let incremental_root = incremental_root.expect("incremental root");

        assert_eq!(
            btree.links_entries(Some(&bulk_root)).await.unwrap(),
            btree.links_entries(Some(&incremental_root)).await.unwrap()
        );
        assert_eq!(
            btree.prefix_links(&bulk_root, "author1:").await.unwrap(),
            btree
                .prefix_links(&incremental_root, "author1:")
                .await
                .unwrap()
        );
        assert_eq!(
            btree
                .prefix_links_limited(&bulk_root, "author1:", 2)
                .await
                .unwrap(),
            btree
                .prefix_links(&bulk_root, "author1:")
                .await
                .unwrap()
                .into_iter()
                .take(2)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            btree
                .links_entries_limited(Some(&bulk_root), 3)
                .await
                .unwrap(),
            btree
                .links_entries(Some(&bulk_root))
                .await
                .unwrap()
                .into_iter()
                .take(3)
                .collect::<Vec<_>>()
        );
    });
}

#[test]
fn exclusive_link_pagination_preserves_nul_prefixed_successors() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(4) });
        let entries = ["a", "a\0x", "a\0y", "b"]
            .into_iter()
            .enumerate()
            .map(|(position, key)| (key.to_string(), Cid::public([position as u8 + 1; 32])))
            .collect::<Vec<_>>();
        let root = btree
            .build_links(entries.clone())
            .await
            .unwrap()
            .expect("generated link root");

        let after_a = btree
            .range_links_limited_after(&root, Some("a"), None, 2)
            .await
            .unwrap();
        assert_eq!(
            after_a
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["a\0x", "a\0y"]
        );

        let mut after = None;
        let mut paged = Vec::new();
        for _ in 0..=entries.len() {
            let page = btree
                .range_links_limited_after(&root, after.as_deref(), None, 1)
                .await
                .unwrap();
            if page.is_empty() {
                break;
            }
            after = Some(page[0].0.clone());
            paged.extend(page);
        }
        assert_eq!(paged, entries);
    });
}

#[test]
fn bulk_link_changes_are_deterministic_and_match_map_semantics() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(4) });
        let initial = (0..40)
            .map(|index| (format!("key:{index:03}"), cid_from_seed(index)))
            .collect::<BTreeMap<_, _>>();
        let root = btree
            .build_links(initial.clone())
            .await
            .unwrap()
            .expect("initial root");

        let changes = vec![
            ("key:000".to_string(), None),
            ("key:007".to_string(), Some(cid_from_seed(700))),
            ("key:007".to_string(), Some(cid_from_seed(701))),
            ("key:020".to_string(), None),
            ("key:041".to_string(), Some(cid_from_seed(41))),
            ("key:099".to_string(), None),
            ("key:100".to_string(), Some(cid_from_seed(100))),
        ];
        let updated = btree
            .update_links(Some(&root), changes.clone())
            .await
            .unwrap()
            .expect("updated root");

        let mut expected = initial;
        for (key, value) in &changes {
            match value {
                Some(cid) => {
                    expected.insert(key.clone(), cid.clone());
                }
                None => {
                    expected.remove(key);
                }
            }
        }
        let repeated = btree
            .update_links(Some(&root), changes)
            .await
            .unwrap()
            .expect("repeated root");

        assert_eq!(updated, repeated);
        assert_eq!(
            btree.links_entries(Some(&updated)).await.unwrap(),
            expected.into_iter().collect::<Vec<_>>()
        );
    });
}

#[test]
fn bulk_link_changes_handle_noop_delete_all_and_delete_to_one() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(4) });
        let initial = (0..10)
            .map(|index| (format!("key:{index:02}"), cid_from_seed(index)))
            .collect::<Vec<_>>();
        let root = btree
            .build_links(initial.clone())
            .await
            .unwrap()
            .expect("initial root");

        let noop = btree
            .update_links(
                Some(&root),
                [
                    ("key:05".to_string(), Some(cid_from_seed(5))),
                    ("missing".to_string(), None),
                ],
            )
            .await
            .unwrap()
            .expect("noop root");
        assert_eq!(noop, root);

        let one = btree
            .update_links(
                Some(&root),
                initial
                    .iter()
                    .filter(|(key, _)| key != "key:05")
                    .map(|(key, _)| (key.clone(), None)),
            )
            .await
            .unwrap()
            .expect("single-entry root");
        assert_eq!(
            btree.links_entries(Some(&one)).await.unwrap(),
            vec![("key:05".to_string(), cid_from_seed(5))]
        );
        assert_eq!(btree.count_stored_links(Some(&one)).await.unwrap(), Some(1));

        assert_eq!(
            btree
                .update_links(Some(&root), initial.into_iter().map(|(key, _)| (key, None)),)
                .await
                .unwrap(),
            None
        );
    });
}

#[test]
fn sparse_link_changes_only_read_touched_paths() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions::default());
        let initial = (0..31_000)
            .map(|index| (format!("key:{index:05}"), cid_from_seed(index)))
            .collect::<Vec<_>>();
        let root = btree
            .build_links(initial)
            .await
            .unwrap()
            .expect("initial root");
        let changes = vec![
            ("key:00001".to_string(), Some(cid_from_seed(40_001))),
            ("key:15500".to_string(), None),
            ("key:30998".to_string(), Some(cid_from_seed(40_002))),
        ];

        store.reset_gets();
        let updated = btree
            .update_links(Some(&root), changes)
            .await
            .unwrap()
            .expect("updated root");
        let update_gets = store.gets();

        assert_eq!(
            btree.get_link(Some(&updated), "key:00001").await.unwrap(),
            Some(cid_from_seed(40_001))
        );
        assert_eq!(
            btree.get_link(Some(&updated), "key:15500").await.unwrap(),
            None
        );
        assert!(
            update_gets < 64,
            "three sparse changes read {update_gets} blobs from a 31,000-entry tree"
        );
    });
}

#[test]
fn sparse_link_changes_do_not_scan_every_legacy_subtree_for_counts() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions::default());
        let tree = HashTree::new(HashTreeConfig::new(Arc::clone(&store)));
        let root = btree
            .build_links((0..31_000).map(|index| (format!("key:{index:05}"), cid_from_seed(index))))
            .await
            .unwrap()
            .expect("initial root");
        let legacy_root = strip_internal_counts(&tree, root).await.unwrap();
        assert_eq!(
            btree.count_stored_links(Some(&legacy_root)).await.unwrap(),
            None
        );

        store.reset_gets();
        let updated = btree
            .update_links(
                Some(&legacy_root),
                [("key:00001".to_string(), Some(cid_from_seed(40_001)))],
            )
            .await
            .unwrap()
            .expect("updated root");
        let update_gets = store.gets();

        assert_eq!(
            btree.get_link(Some(&updated), "key:00001").await.unwrap(),
            Some(cid_from_seed(40_001))
        );
        assert_eq!(
            btree.count_stored_links(Some(&updated)).await.unwrap(),
            None
        );
        assert!(
            update_gets < 64,
            "one sparse legacy update read {update_gets} blobs from a 31,000-entry tree"
        );
        assert_eq!(btree.scan_links(Some(&updated)).await.unwrap(), 31_000);
    });
}

#[test]
fn dense_link_lookup_reads_each_existing_node_at_most_once() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions::default());
        let entry_count = 3_100;
        let initial = (0..entry_count)
            .map(|index| (format!("key:{index:05}"), cid_from_seed(index)))
            .collect::<Vec<_>>();
        let root = btree
            .build_links(initial.clone())
            .await
            .unwrap()
            .expect("initial root");

        store.reset_gets();
        let found = btree
            .get_links(Some(&root), initial.into_iter().map(|(key, _)| key))
            .await
            .unwrap();
        let lookup_gets = store.gets();

        assert_eq!(found.len(), entry_count);
        assert!(
            lookup_gets < entry_count / 4,
            "bulk lookup made {lookup_gets} store reads for {entry_count} keys"
        );
    });
}

#[test]
fn dense_link_changes_read_each_existing_node_at_most_once() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions::default());
        let entry_count = 3_100;
        let initial = (0..entry_count)
            .map(|index| (format!("key:{index:05}"), cid_from_seed(index)))
            .collect::<Vec<_>>();
        let root = btree
            .build_links(initial)
            .await
            .unwrap()
            .expect("initial root");
        let changes = (0..entry_count)
            .map(|index| {
                (
                    format!("key:{index:05}"),
                    Some(cid_from_seed(index + 10_000)),
                )
            })
            .collect::<Vec<_>>();

        store.reset_gets();
        let updated = btree
            .update_links(Some(&root), changes.clone())
            .await
            .unwrap()
            .expect("updated root");

        let update_gets = store.gets();
        assert_eq!(
            btree.count_stored_links(Some(&updated)).await.unwrap(),
            Some(entry_count as u64)
        );
        assert!(
            update_gets < changes.len() / 4,
            "bulk update made {} store reads for {} changes",
            update_gets,
            changes.len()
        );
    });
}

#[test]
fn link_update_reports_only_nodes_superseded_by_the_new_root() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) });
        let entry_count = 2_000;
        let root = btree
            .build_links(
                (0..entry_count).map(|index| (format!("key:{index:05}"), cid_from_seed(index))),
            )
            .await
            .unwrap()
            .expect("initial root");

        let report = btree
            .update_links_with_superseded(
                Some(&root),
                (800..1_200).map(|index| {
                    (
                        format!("key:{index:05}"),
                        Some(cid_from_seed(index + 10_000)),
                    )
                }),
            )
            .await
            .expect("update links");
        let updated = report.root.expect("updated root");

        assert!(!report.superseded_nodes.is_empty());
        assert!(!report.superseded_nodes.contains(&updated));
        for cid in &report.superseded_nodes {
            store
                .delete(&cid.hash)
                .await
                .expect("delete superseded node");
        }

        assert_eq!(
            btree.count_stored_links(Some(&updated)).await.unwrap(),
            Some(entry_count as u64)
        );
        assert_eq!(
            btree.get_link(Some(&updated), "key:00900").await.unwrap(),
            Some(cid_from_seed(10_900))
        );
    });
}

#[test]
fn dense_link_changes_read_independent_subtrees_concurrently() {
    block_on(async {
        let store = Arc::new(ConcurrentReadStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) });
        let entry_count = 3_500;
        let root = btree
            .build_links(
                (0..entry_count).map(|index| (format!("key:{index:05}"), cid_from_seed(index))),
            )
            .await
            .unwrap()
            .expect("initial root");
        store.start_probe();

        btree
            .update_links(
                Some(&root),
                (0..entry_count).map(|index| {
                    (
                        format!("key:{index:05}"),
                        Some(cid_from_seed(index + 10_000)),
                    )
                }),
            )
            .await
            .expect("update links");

        let max_active_gets = store.max_active_gets.load(Ordering::SeqCst);
        assert!(
            max_active_gets > 1,
            "independent changed subtrees were read serially"
        );
        assert!(
            max_active_gets <= 4,
            "bounded subtree traversal issued {max_active_gets} concurrent reads"
        );
    });
}

#[test]
fn dense_link_changes_honor_single_worker_limit() {
    block_on(async {
        let store = Arc::new(ConcurrentReadStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) })
            .with_update_concurrency(1);
        let entry_count = 3_500;
        let root = btree
            .build_links(
                (0..entry_count).map(|index| (format!("key:{index:05}"), cid_from_seed(index))),
            )
            .await
            .unwrap()
            .expect("initial root");
        store.start_probe();

        btree
            .update_links(
                Some(&root),
                (0..entry_count).map(|index| {
                    (
                        format!("key:{index:05}"),
                        Some(cid_from_seed(index + 10_000)),
                    )
                }),
            )
            .await
            .expect("update links");

        assert_eq!(
            store.max_active_gets.load(Ordering::SeqCst),
            1,
            "single-worker B-tree update issued concurrent reads"
        );
    });
}

#[test]
fn clustered_link_changes_find_deeper_parallel_subtrees() {
    block_on(async {
        let store = Arc::new(ConcurrentReadStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) });
        let entry_count = 20_000;
        let root = btree
            .build_links(
                (0..entry_count).map(|index| (format!("key:{index:05}"), cid_from_seed(index))),
            )
            .await
            .unwrap()
            .expect("initial root");
        store.start_probe();

        btree
            .update_links(
                Some(&root),
                (8_000..9_000).map(|index| {
                    (
                        format!("key:{index:05}"),
                        Some(cid_from_seed(index + 30_000)),
                    )
                }),
            )
            .await
            .expect("update clustered links");

        let max_active_gets = store.max_active_gets.load(Ordering::SeqCst);
        assert!(
            max_active_gets > 1,
            "clustered changes did not parallelize below their shared root branch"
        );
        assert!(
            max_active_gets <= 4,
            "bounded clustered traversal issued {max_active_gets} concurrent reads"
        );
    });
}

#[test]
fn bulk_link_changes_preserve_unknown_counts_without_scanning_legacy_children() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(4) });
        let tree = HashTree::new(HashTreeConfig::new(Arc::clone(&store)));
        let root = btree
            .build_links((0..20).map(|index| (format!("key:{index:03}"), cid_from_seed(index))))
            .await
            .unwrap()
            .expect("initial root");
        let legacy_entries = tree
            .list_directory(&root)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| {
                let cid = Cid {
                    hash: entry.hash,
                    key: entry.key,
                };
                DirEntry::from_cid(entry.name, &cid).with_link_type(LinkType::Dir)
            })
            .collect();
        let legacy_root = tree.put_directory(legacy_entries).await.unwrap();
        assert_eq!(
            btree.count_stored_links(Some(&legacy_root)).await.unwrap(),
            None
        );

        let updated = btree
            .update_links(
                Some(&legacy_root),
                [("key:001".to_string(), Some(cid_from_seed(101)))],
            )
            .await
            .unwrap()
            .expect("updated root");

        assert_eq!(
            btree.count_stored_links(Some(&updated)).await.unwrap(),
            None
        );
        assert_eq!(btree.scan_links(Some(&updated)).await.unwrap(), 20);
    });
}

#[test]
fn link_counts_distinguish_stored_counts_from_scans() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(4) });
        let tree = HashTree::new(HashTreeConfig::new(Arc::clone(&store)));

        let fixtures = [
            (
                "author1:fffffffffffffff5:event-a",
                cid_from_hex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"),
            ),
            (
                "author1:fffffffffffffff4:event-b",
                cid_from_hex("fffefdfcfbfaf9f8f7f6f5f4f3f2f1f0efeeedecebeae9e8e7e6e5e4e3e2e1e0"),
            ),
            (
                "author2:fffffffffffffff6:event-c",
                cid_from_hex("00070e151c232a31383f464d545b626970777e858c939aa1a8afb6bdc4cbd2d9"),
            ),
            (
                "author1:00000001:fffffffffffffff3:event-d",
                cid_from_hex("000d1a2734414e5b6875828f9ca9b6c3d0ddeaf704111e2b3845525f6c798693"),
            ),
            (
                "author2:fffffffffffffff1:event-e",
                cid_from_hex("303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f"),
            ),
            (
                "author3:fffffffffffffff2:event-f",
                cid_from_hex("101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f"),
            ),
        ];

        let counted_root = btree
            .build_links(
                fixtures
                    .iter()
                    .map(|(key, cid)| ((*key).to_string(), cid.clone())),
            )
            .await
            .unwrap()
            .expect("counted root");

        assert_eq!(
            btree.count_stored_links(Some(&counted_root)).await.unwrap(),
            Some(fixtures.len() as u64)
        );
        assert_eq!(
            btree.scan_links(Some(&counted_root)).await.unwrap(),
            fixtures.len() as u64
        );
        assert_eq!(
            btree.count_links(Some(&counted_root)).await.unwrap(),
            fixtures.len() as u64
        );

        let left = btree
            .build_links(
                fixtures[..3]
                    .iter()
                    .map(|(key, cid)| ((*key).to_string(), cid.clone())),
            )
            .await
            .unwrap()
            .expect("left leaf");
        let right = btree
            .build_links(
                fixtures[3..]
                    .iter()
                    .map(|(key, cid)| ((*key).to_string(), cid.clone())),
            )
            .await
            .unwrap()
            .expect("right leaf");
        let legacy_root = tree
            .put_directory(vec![
                DirEntry::from_cid(escape_key(fixtures[0].0), &left).with_link_type(LinkType::Dir),
                DirEntry::from_cid(escape_key(fixtures[3].0), &right).with_link_type(LinkType::Dir),
            ])
            .await
            .unwrap();

        assert_eq!(
            btree.count_stored_links(Some(&legacy_root)).await.unwrap(),
            None
        );
        assert_eq!(
            btree.scan_links(Some(&legacy_root)).await.unwrap(),
            fixtures.len() as u64
        );
    });
}

#[test]
fn exhaustive_link_validation_reads_every_node_and_reports_leaf_samples() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) });
        let entry_count = 2_000usize;
        let root = btree
            .build_links(
                (0..entry_count).map(|index| (format!("key:{index:05}"), cid_from_seed(index))),
            )
            .await
            .unwrap()
            .expect("built root");

        store.reset_gets();
        let validation = btree.validate_link_tree(Some(&root)).await.unwrap();
        assert_eq!(validation.links, entry_count as u64);
        assert!(validation.nodes > 1);
        assert_eq!(
            validation.first,
            Some(("key:00000".to_string(), cid_from_seed(0)))
        );
        assert_eq!(
            validation.last,
            Some((
                format!("key:{:05}", entry_count - 1),
                cid_from_seed(entry_count - 1)
            ))
        );
        assert_eq!(store.gets(), validation.nodes as usize);
    });
}

#[test]
fn exhaustive_link_validation_rejects_a_missing_descendant() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(4) });
        let tree = HashTree::new(HashTreeConfig::new(Arc::clone(&store)));
        let root = btree
            .build_links((0..100).map(|index| (format!("key:{index:03}"), cid_from_seed(index))))
            .await
            .unwrap()
            .expect("built root");
        let root_entries = tree.list_directory(&root).await.unwrap();
        let missing_child = root_entries
            .first()
            .filter(|entry| entry.link_type == LinkType::Dir)
            .expect("multi-level root");
        store.delete(&missing_child.hash).await.unwrap();

        let error = btree.validate_link_tree(Some(&root)).await.unwrap_err();
        assert!(
            error.to_string().contains("is empty"),
            "unexpected validation error: {error}"
        );
    });
}

#[test]
fn exhaustive_value_validation_reads_every_node_and_reports_key_bounds() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) });
        let entry_count = 2_000usize;
        let root = btree
            .build(
                (0..entry_count)
                    .map(|index| (format!("key:{index:05}"), format!("value:{index:05}"))),
            )
            .await
            .unwrap()
            .expect("built root");

        store.reset_gets();
        let validation = btree.validate_value_tree(Some(&root)).await.unwrap();
        assert_eq!(validation.entries, entry_count as u64);
        assert!(validation.nodes > 1);
        assert_eq!(validation.first, Some("key:00000".to_string()));
        assert_eq!(validation.last, Some(format!("key:{:05}", entry_count - 1)));
        assert_eq!(store.gets(), validation.nodes as usize);
    });
}

#[test]
fn bulk_string_build_matches_incremental_entries() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(4) });

        let fixtures = [
            ("profile:petri:1", r#"{"name":"Petri","score":1}"#),
            ("profile:petri:2", r#"{"name":"Petri Lampinen","score":2}"#),
            ("profile:jack:1", r#"{"name":"jack","score":3}"#),
            ("profile:mil:1", r#"{"name":"Michael Miller","score":4}"#),
            ("profile:mil:2", r#"{"name":"Milad","score":5}"#),
            ("profile:sirius:1", r#"{"name":"Sirius","score":6}"#),
        ];

        let mut incremental_root = None;
        for (key, value) in fixtures.iter() {
            incremental_root = Some(
                btree
                    .insert(incremental_root.as_ref(), key, value)
                    .await
                    .unwrap(),
            );
        }

        let bulk_root = btree
            .build(
                fixtures
                    .iter()
                    .map(|(key, value)| ((*key).to_string(), (*value).to_string())),
            )
            .await
            .unwrap()
            .expect("bulk root");
        let incremental_root = incremental_root.expect("incremental root");

        assert_eq!(
            btree.entries(Some(&bulk_root)).await.unwrap(),
            btree.entries(Some(&incremental_root)).await.unwrap()
        );
        assert_eq!(
            btree.prefix(&bulk_root, "profile:mil:").await.unwrap(),
            btree
                .prefix(&incremental_root, "profile:mil:")
                .await
                .unwrap()
        );
    });
}

#[test]
fn escaping_matches_typescript() {
    assert_eq!(escape_key("a/b%c\0"), "a%2Fb%25c%00");
}

#[test]
fn repeated_reverse_order_link_updates_stay_balanced() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let tree = HashTree::new(HashTreeConfig::new(Arc::clone(&store)).public());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(32) });

        // Simulate 400 sequential commits each prepending a smaller (reverse-timestamp) key.
        // Previously, chunks(31) split 32 -> (31, 1) on every commit, causing leftmost depth
        // to grow linearly (~14+ levels instead of <= 3).
        let mut root = None;
        for step in (0..400usize).rev() {
            let key = format!("{step:08x}:event");
            root = btree
                .update_links(root.as_ref(), [(key, Some(cid_from_seed(step)))])
                .await
                .unwrap();
        }
        let root = root.expect("non-empty root");

        let mut depth = 0usize;
        let mut current = root.clone();
        loop {
            depth += 1;
            let entries = tree.list_directory(&current).await.unwrap();
            assert!(!entries.is_empty());
            if entries.iter().any(|entry| entry.link_type != LinkType::Dir) {
                break;
            }
            let first = entries
                .into_iter()
                .min_by(|a, b| {
                    hashtree_index::unescape_key(&a.name)
                        .cmp(&hashtree_index::unescape_key(&b.name))
                })
                .unwrap();
            current = Cid {
                hash: first.hash,
                key: first.key,
            };
        }

        assert!(
            depth <= 3,
            "expected balanced depth <= 3 for 400 prepends, got {depth}"
        );
        let validation = btree.validate_link_tree(Some(&root)).await.unwrap();
        assert_eq!(validation.links, 400);
    });
}

#[test]
fn single_entry_insert_and_delete_avoid_redundant_reads_and_orphaned_split_writes() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(4) });

        // Single-leaf split: order 4 => max_keys 3, 4th insert splits into left + right + root = 3 puts, 1 get.
        let mut leaf_root = btree
            .build_links([
                ("a".into(), cid_from_seed(1)),
                ("b".into(), cid_from_seed(2)),
                ("c".into(), cid_from_seed(3)),
            ])
            .await
            .unwrap()
            .unwrap();
        store.reset();
        leaf_root = btree
            .insert_link(Some(&leaf_root), "d", &cid_from_seed(4))
            .await
            .unwrap();
        assert_eq!(store.gets(), 1, "leaf split should read the leaf once");
        assert_eq!(
            store.puts(),
            3,
            "leaf split should write left, right, and new root without an orphaned oversized leaf"
        );
        assert_eq!(
            btree.count_stored_links(Some(&leaf_root)).await.unwrap(),
            Some(4)
        );

        // Unchanged insert on a 3-level tree reads only the root-to-leaf path and writes nothing.
        let root = btree
            .build_links((0..24usize).map(|i| (format!("k:{i:03}"), cid_from_seed(i))))
            .await
            .unwrap()
            .unwrap();
        store.reset();
        let unchanged = btree
            .insert_link(Some(&root), "k:010", &cid_from_seed(10))
            .await
            .unwrap();
        assert_eq!(unchanged, root);
        assert!(
            store.gets() <= 3,
            "unchanged insert read {} nodes",
            store.gets()
        );
        assert_eq!(store.puts(), 0, "unchanged insert must not write");

        // Delete on a 3-level tree reads only one path (<= 3 gets) and writes only the updated path (<= 3 puts).
        store.reset();
        let deleted = btree.delete(&root, "k:010").await.unwrap().unwrap();
        assert!(store.gets() <= 3, "delete read {} nodes", store.gets());
        assert!(store.puts() <= 3, "delete wrote {} nodes", store.puts());
        assert_eq!(btree.get_link(Some(&deleted), "k:010").await.unwrap(), None);
        assert_eq!(
            btree.count_stored_links(Some(&deleted)).await.unwrap(),
            Some(23)
        );
    });
}

#[test]
fn noop_bulk_link_update_performs_zero_store_writes() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let serial = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) })
            .with_update_concurrency(1);
        let parallel = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) })
            .with_update_concurrency(4);
        let root = serial
            .build_links((0..512usize).map(|i| (format!("k:{i:04}"), cid_from_seed(i))))
            .await
            .unwrap()
            .unwrap();
        let changes: Vec<(String, Option<Cid>)> = (0..512usize)
            .step_by(4)
            .map(|i| (format!("k:{i:04}"), Some(cid_from_seed(i))))
            .chain((0..32usize).map(|i| (format!("absent:{i:04}"), None)))
            .collect();

        for btree in [&serial, &parallel] {
            store.reset();
            let report = btree
                .update_links_with_superseded(Some(&root), changes.clone())
                .await
                .unwrap();
            assert_eq!(report.root, Some(root.clone()));
            assert!(report.superseded_nodes.is_empty());
            assert_eq!(
                store.puts(),
                0,
                "no-op bulk update must not rewrite unchanged nodes"
            );
        }
    });
}

#[test]
fn bulk_string_update_reuses_unchanged_blobs_without_rewriting_them() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) })
            .with_update_concurrency(1);
        let initial: Vec<(String, String)> = (0..64usize)
            .map(|i| (format!("k:{i:03}"), format!("val:{i:03}")))
            .collect();
        let root = btree.build(initial.clone()).await.unwrap().unwrap();

        store.reset();
        let updated = btree
            .update(
                Some(&root),
                [
                    ("k:005".to_string(), Some("updated:005".to_string())),
                    ("k:050".to_string(), Some("updated:050".to_string())),
                ],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            store.puts() <= 10,
            "updating 2 string keys wrote {} blobs instead of reusing unchanged values",
            store.puts()
        );
        assert_eq!(
            btree.get(Some(&updated), "k:005").await.unwrap().as_deref(),
            Some("updated:005")
        );
        assert_eq!(
            btree.get(Some(&updated), "k:050").await.unwrap().as_deref(),
            Some("updated:050")
        );
        assert_eq!(
            btree.get(Some(&updated), "k:004").await.unwrap().as_deref(),
            Some("val:004")
        );
        assert_eq!(btree.entries(Some(&updated)).await.unwrap().len(), 64);
    });
}

#[test]
fn merge_links_and_merge_match_map_semantics_and_short_circuit_equal_roots() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) });

        let base_links: BTreeMap<String, Cid> = (0..100usize)
            .map(|i| (format!("k:{i:03}"), cid_from_seed(i)))
            .collect();
        let other_links: BTreeMap<String, Cid> = (50..150usize)
            .map(|i| (format!("k:{i:03}"), cid_from_seed(i + 1000)))
            .collect();
        let base_root = btree
            .build_links(base_links.clone())
            .await
            .unwrap()
            .unwrap();
        let other_root = btree
            .build_links(other_links.clone())
            .await
            .unwrap()
            .unwrap();

        // Identical root short-circuit does zero reads and writes.
        store.reset();
        assert_eq!(
            btree
                .merge_links(Some(&base_root), Some(&base_root), true)
                .await
                .unwrap(),
            Some(base_root.clone())
        );
        assert_eq!(store.gets(), 0);
        assert_eq!(store.puts(), 0);

        for prefer_other in [false, true] {
            let merged = btree
                .merge_links(Some(&base_root), Some(&other_root), prefer_other)
                .await
                .unwrap()
                .unwrap();
            let mut expected = base_links.clone();
            for (k, v) in &other_links {
                if prefer_other || !expected.contains_key(k) {
                    expected.insert(k.clone(), v.clone());
                }
            }
            assert_eq!(
                btree.links_entries(Some(&merged)).await.unwrap(),
                expected.into_iter().collect::<Vec<_>>()
            );
            assert_eq!(
                btree.count_stored_links(Some(&merged)).await.unwrap(),
                Some(150)
            );
        }

        // String merge in both modes + identical root short-circuit.
        let base_str: BTreeMap<String, String> = (0..60usize)
            .map(|i| (format!("s:{i:03}"), format!("base:{i}")))
            .collect();
        let other_str: BTreeMap<String, String> = (30..90usize)
            .map(|i| (format!("s:{i:03}"), format!("other:{i}")))
            .collect();
        let base_str_root = btree.build(base_str.clone()).await.unwrap().unwrap();
        let other_str_root = btree.build(other_str.clone()).await.unwrap().unwrap();

        store.reset();
        assert_eq!(
            btree
                .merge(Some(&base_str_root), Some(&base_str_root), false)
                .await
                .unwrap(),
            Some(base_str_root.clone())
        );
        assert_eq!(store.gets(), 0);
        assert_eq!(store.puts(), 0);

        for prefer_other in [false, true] {
            let merged = btree
                .merge(Some(&base_str_root), Some(&other_str_root), prefer_other)
                .await
                .unwrap()
                .unwrap();
            let mut expected = base_str.clone();
            for (k, v) in &other_str {
                if prefer_other || !expected.contains_key(k) {
                    expected.insert(k.clone(), v.clone());
                }
            }
            assert_eq!(
                btree.entries(Some(&merged)).await.unwrap(),
                expected.into_iter().collect::<Vec<_>>()
            );
        }
    });
}

#[test]
fn bulk_incremental_delete_and_legacy_unary_chains_never_retain_unary_internal_nodes() {
    block_on(async {
        async fn inspect_shape<S: Store>(tree: &HashTree<S>, node: &Cid) -> (usize, usize) {
            // Returns (max_depth, unary_internal_node_count)
            let mut stack = vec![(node.clone(), 1usize)];
            let mut max_depth = 0usize;
            let mut unary_count = 0usize;
            while let Some((cid, depth)) = stack.pop() {
                max_depth = max_depth.max(depth);
                let entries = tree.list_directory(&cid).await.unwrap();
                let is_leaf = entries.is_empty()
                    || entries.iter().any(|entry| entry.link_type != LinkType::Dir);
                if is_leaf {
                    continue;
                }
                if entries.len() == 1 {
                    unary_count += 1;
                }
                for entry in entries {
                    stack.push((
                        Cid {
                            hash: entry.hash,
                            key: entry.key,
                        },
                        depth + 1,
                    ));
                }
            }
            (max_depth, unary_count)
        }

        let store = Arc::new(MemoryStore::new());
        let ht = HashTree::new(HashTreeConfig::new(Arc::clone(&store)));
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) });

        // 1. Bulk build & streaming sorted build where leaves % max_keys == 1 (50 = 7*7 + 1 leaves = 8 leaves; 8 % 7 == 1)
        let items: Vec<(String, Cid)> = (0..50usize)
            .map(|i| (format!("k:{i:04}"), cid_from_seed(i)))
            .collect();
        let bulk_root = btree.build_links(items.clone()).await.unwrap().unwrap();
        let sorted_root = btree
            .build_sorted_links(items.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bulk_root, sorted_root);
        let (_, unary) = inspect_shape(&ht, &bulk_root).await;
        assert_eq!(unary, 0, "bulk builds must not create unary internal nodes");
        btree.validate_link_tree(Some(&bulk_root)).await.unwrap();

        // 2. Reverse-chronological / left-edge incremental batches (like by-time catch-up)
        let btree32 = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(32) });
        let mut root: Option<Cid> = None;
        for batch in 0..80usize {
            let start = (80 - batch) * 32;
            let changes = (0..32usize).map(|j| {
                let seq = start - j;
                (format!("{seq:08}:evt"), Some(cid_from_seed(seq)))
            });
            root = btree32.update_links(root.as_ref(), changes).await.unwrap();
        }
        let rev_root = root.unwrap();
        let (max_depth, unary) = inspect_shape(&ht, &rev_root).await;
        assert_eq!(
            unary, 0,
            "left-edge batch inserts must never create unary nodes"
        );
        assert!(
            max_depth <= 4,
            "2,560 keys at order 32 should stay logarithmic, got depth {max_depth}"
        );
        btree32.validate_link_tree(Some(&rev_root)).await.unwrap();

        // 3. Heavy deletions collapsing almost entire subtrees via update_links
        let deletes = (1..2540usize).map(|seq| (format!("{seq:08}:evt"), None));
        let shrunk = btree32
            .update_links(Some(&rev_root), deletes)
            .await
            .unwrap()
            .unwrap();
        let (shrunk_depth, shrunk_unary) = inspect_shape(&ht, &shrunk).await;
        assert_eq!(
            shrunk_unary, 0,
            "batch deletes must collapse unary internal nodes"
        );
        assert!(
            shrunk_depth <= 2,
            "shrunk tree should collapse depth, got {shrunk_depth}"
        );
        btree32.validate_link_tree(Some(&shrunk)).await.unwrap();

        // 4. Self-healing a pre-existing 15-deep chain of unary internal nodes
        let leaf = ht
            .put_directory(vec![
                DirEntry::from_cid("a", &cid_from_seed(1)).with_link_type(LinkType::File),
                DirEntry::from_cid("b", &cid_from_seed(2)).with_link_type(LinkType::File),
            ])
            .await
            .unwrap();
        let mut chain_cid = leaf.clone();
        let mut unary_cids = Vec::new();
        for _ in 0..15 {
            chain_cid = ht
                .put_directory(vec![DirEntry::from_cid("a", &chain_cid)
                    .with_size(2)
                    .with_link_type(LinkType::Dir)])
                .await
                .unwrap();
            unary_cids.push(chain_cid.clone());
        }
        let (before_depth, before_unary) = inspect_shape(&ht, &chain_cid).await;
        assert_eq!(before_depth, 16);
        assert_eq!(before_unary, 15);

        let healed = btree32
            .update_links_with_superseded(
                Some(&chain_cid),
                vec![("c".to_string(), Some(cid_from_seed(3)))],
            )
            .await
            .unwrap();
        let healed_root = healed.root.unwrap();
        let (after_depth, after_unary) = inspect_shape(&ht, &healed_root).await;
        assert_eq!(
            after_depth, 1,
            "entire 15-node unary chain must collapse to leaf"
        );
        assert_eq!(after_unary, 0);
        for old_unary in &unary_cids {
            assert!(
                healed.superseded_nodes.contains(old_unary),
                "collapsed unary node must be reported as superseded"
            );
        }
        assert_eq!(
            btree32.links_entries(Some(&healed_root)).await.unwrap(),
            vec![
                ("a".to_string(), cid_from_seed(1)),
                ("b".to_string(), cid_from_seed(2)),
                ("c".to_string(), cid_from_seed(3)),
            ]
        );
        btree32
            .validate_link_tree(Some(&healed_root))
            .await
            .unwrap();
    });
}

#[test]
fn compact_links_rebalances_deep_unary_skewed_trees_and_verifies_equivalence() {
    block_on(async {
        use hashtree_index::{CompactLinksOptions, LinkComparisonLimits, LinkTreeVerifier};

        let store = Arc::new(MemoryStore::new());
        let ht = HashTree::new(HashTreeConfig::new(Arc::clone(&store)));
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) })
            .with_read_concurrency(4);

        // Build 600 sorted items including percent-escaped characters (like Nostr tags).
        let items: Vec<(String, Cid)> = (0..600usize)
            .map(|i| (format!("t:tag/{i:04}%x"), cid_from_seed(i + 1)))
            .collect();

        // Build healthy subtrees, then artificially wrap them into a deeply imbalanced
        // tree with long unary chains mirroring historical pre-fix by-time / by-tag trees.
        let left_root = btree
            .build_links(items[..120].to_vec())
            .await
            .unwrap()
            .unwrap();
        let mid_root = btree
            .build_links(items[120..360].to_vec())
            .await
            .unwrap()
            .unwrap();
        let right_root = btree
            .build_links(items[360..].to_vec())
            .await
            .unwrap()
            .unwrap();

        async fn wrap_unary(
            ht: &HashTree<MemoryStore>,
            mut cid: Cid,
            first_key: &str,
            count: u64,
            layers: usize,
        ) -> Cid {
            let escaped = hashtree_index::escape_key(first_key);
            for _ in 0..layers {
                cid = ht
                    .put_directory(vec![DirEntry::from_cid(escaped.clone(), &cid)
                        .with_size(count)
                        .with_link_type(LinkType::Dir)])
                    .await
                    .unwrap();
            }
            cid
        }

        // Make a 30-deep skewed tree with non-uniform unary chains on every branch.
        let deep_left = wrap_unary(&ht, left_root, &items[0].0, 120, 26).await;
        let deep_mid = wrap_unary(&ht, mid_root, &items[120].0, 240, 24).await;
        let deep_right = wrap_unary(&ht, right_root, &items[360].0, 240, 28).await;

        let skewed_root = ht
            .put_directory(vec![
                DirEntry::from_cid(hashtree_index::escape_key(&items[0].0), &deep_left)
                    .with_size(120)
                    .with_link_type(LinkType::Dir),
                DirEntry::from_cid(hashtree_index::escape_key(&items[120].0), &deep_mid)
                    .with_size(240)
                    .with_link_type(LinkType::Dir),
                DirEntry::from_cid(hashtree_index::escape_key(&items[360].0), &deep_right)
                    .with_size(240)
                    .with_link_type(LinkType::Dir),
            ])
            .await
            .unwrap();

        let probe_before = btree.probe_link_tree_depth(&skewed_root).await.unwrap();
        assert!(
            probe_before.max_depth >= 28,
            "expected deep skewed tree, got {probe_before:?}"
        );
        assert!(probe_before.max_consecutive_unary >= 24);

        // 1. Compact with preserve_height = 2 and target_order = 16 (parallel BFS).
        let report_h2 = btree
            .compact_links(
                &skewed_root,
                CompactLinksOptions {
                    target_order: Some(16),
                    min_depth_to_compact: 6,
                    min_consecutive_unary_to_compact: 2,
                    preserve_height: 2,
                    verify: true,
                    verify_max_depth: 128,
                },
            )
            .await
            .unwrap();
        assert!(report_h2.compacted);
        assert_eq!(report_h2.entry_count, 600);
        assert!(report_h2.after_depth <= 4, "got {report_h2:?}");
        assert_eq!(report_h2.after_max_consecutive_unary, 0);
        assert!(report_h2.opaque_verified_subtrees > 0);
        assert_eq!(
            btree.links_entries(Some(&report_h2.root)).await.unwrap(),
            items
        );
        btree
            .validate_link_tree(Some(&report_h2.root))
            .await
            .unwrap();

        // 2. Threshold check: running again on the compacted tree must be a no-op.
        let noop = btree
            .compact_links(
                &report_h2.root,
                CompactLinksOptions {
                    target_order: Some(16),
                    min_depth_to_compact: 6,
                    min_consecutive_unary_to_compact: 2,
                    preserve_height: 2,
                    verify: true,
                    verify_max_depth: 128,
                },
            )
            .await
            .unwrap();
        assert!(!noop.compacted);
        assert_eq!(noop.root, report_h2.root);
        assert_eq!(noop.nodes_written, 0);

        // 3. Compact with preserve_height = 1 and target_order = 64 -> depth 2, zero unary nodes.
        let report_h1 = btree
            .compact_links(
                &skewed_root,
                CompactLinksOptions {
                    target_order: Some(64),
                    min_depth_to_compact: 0,
                    min_consecutive_unary_to_compact: 0,
                    preserve_height: 1,
                    verify: true,
                    verify_max_depth: 128,
                },
            )
            .await
            .unwrap();
        assert!(report_h1.compacted);
        assert_eq!(report_h1.entry_count, 600);
        assert!(report_h1.after_depth <= 3, "got {report_h1:?}");
        assert_eq!(
            btree.links_entries(Some(&report_h1.root)).await.unwrap(),
            items
        );
        btree
            .validate_link_tree(Some(&report_h1.root))
            .await
            .unwrap();

        // Independent cross-check between h1 and h2 roots via LinkTreeVerifier.
        let mut verifier =
            LinkTreeVerifier::new(Arc::clone(&store), LinkComparisonLimits::default());
        let cmp = verifier
            .compare(&report_h1.root, &report_h2.root, None)
            .await
            .unwrap();
        assert_eq!(cmp.before_count, 600);
        assert_eq!(cmp.after_count, 600);

        // 4. Single leaf wrapped in 20 unary nodes collapses to depth 1.
        let tiny_leaf = btree
            .build_links(items[..3].to_vec())
            .await
            .unwrap()
            .unwrap();
        let tiny_chain = wrap_unary(&ht, tiny_leaf.clone(), &items[0].0, 3, 20).await;
        let tiny_report = btree
            .compact_links(&tiny_chain, CompactLinksOptions::default())
            .await
            .unwrap();
        assert!(tiny_report.compacted);
        assert_eq!(tiny_report.root, tiny_leaf);
        assert_eq!(tiny_report.after_depth, 1);
        assert_eq!(tiny_report.after_max_consecutive_unary, 0);
    });
}

#[test]
fn compact_links_reads_each_bfs_wave_in_ascending_content_hash_order() {
    use std::sync::Mutex;

    struct RecordingStore {
        inner: MemoryStore,
        reads: Mutex<Vec<[u8; 32]>>,
    }

    #[async_trait::async_trait]
    impl Store for RecordingStore {
        async fn put(
            &self,
            hash: hashtree_core::Hash,
            data: Vec<u8>,
        ) -> Result<bool, hashtree_core::StoreError> {
            self.inner.put(hash, data).await
        }
        async fn get(
            &self,
            hash: &hashtree_core::Hash,
        ) -> Result<Option<Vec<u8>>, hashtree_core::StoreError> {
            self.reads.lock().unwrap().push(*hash);
            self.inner.get(hash).await
        }
        async fn has(&self, hash: &hashtree_core::Hash) -> Result<bool, hashtree_core::StoreError> {
            self.inner.has(hash).await
        }
        async fn delete(
            &self,
            hash: &hashtree_core::Hash,
        ) -> Result<bool, hashtree_core::StoreError> {
            self.inner.delete(hash).await
        }
    }

    block_on(async {
        use hashtree_index::CompactLinksOptions;

        let store = Arc::new(RecordingStore {
            inner: MemoryStore::new(),
            reads: Mutex::new(Vec::new()),
        });
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) });

        // Build a 3-level tree (root -> 6 internal nodes -> ~36 leaves).
        let items: Vec<(String, Cid)> = (0..250usize)
            .map(|i| (format!("k:{i:04}"), cid_from_seed(i + 10)))
            .collect();
        let root = btree.build_links(items.clone()).await.unwrap().unwrap();
        let ht = HashTree::new(HashTreeConfig::new(Arc::clone(&store)));
        let root_children = ht.list_directory_required(&root).await.unwrap();
        let mut expected_wave2_hashes: Vec<[u8; 32]> =
            root_children.iter().map(|entry| entry.hash).collect();
        assert!(expected_wave2_hashes.len() >= 3);
        let original_unsorted = expected_wave2_hashes.clone();
        expected_wave2_hashes.sort_unstable();
        // Sanity check that key order is not already hash-sorted (almost certain for >=3 SHA-256 hashes).
        assert_ne!(original_unsorted, expected_wave2_hashes);

        store.reads.lock().unwrap().clear();
        let report = btree
            .compact_links(
                &root,
                CompactLinksOptions {
                    target_order: Some(16),
                    min_depth_to_compact: 0,
                    min_consecutive_unary_to_compact: 0,
                    preserve_height: 1,
                    verify: false,
                    verify_max_depth: 64,
                },
            )
            .await
            .unwrap();
        assert!(report.compacted);
        let reads = store.reads.lock().unwrap().clone();
        assert_eq!(
            btree.links_entries(Some(&report.root)).await.unwrap(),
            items
        );
        // Find the contiguous wave-2 read slice (first occurrence after wave-1 root read).
        let wave1_root_pos = reads
            .iter()
            .rposition(|seen| *seen == root.hash)
            .expect("wave-1 root read must be recorded");
        let wave2_slice = &reads[wave1_root_pos + 1..];
        let wave2_positions: Vec<usize> = expected_wave2_hashes
            .iter()
            .map(|h| {
                wave2_slice
                    .iter()
                    .position(|seen| seen == h)
                    .expect("wave-2 child hash must be read during compaction")
            })
            .collect();
        assert!(
            wave2_positions.windows(2).all(|pair| pair[0] < pair[1]),
            "wave-2 reads must be issued in ascending content-hash order, got positions {wave2_positions:?}"
        );
    });
}

#[test]
fn compact_links_verification_reuses_bfs_reads_without_rereading_store() {
    use std::collections::HashSet;
    use std::sync::Mutex;

    struct RecordingStore {
        inner: MemoryStore,
        reads: Mutex<Vec<[u8; 32]>>,
    }

    #[async_trait::async_trait]
    impl Store for RecordingStore {
        async fn put(
            &self,
            hash: hashtree_core::Hash,
            data: Vec<u8>,
        ) -> Result<bool, hashtree_core::StoreError> {
            self.inner.put(hash, data).await
        }
        async fn get(
            &self,
            hash: &hashtree_core::Hash,
        ) -> Result<Option<Vec<u8>>, hashtree_core::StoreError> {
            self.reads.lock().unwrap().push(*hash);
            self.inner.get(hash).await
        }
        async fn has(&self, hash: &hashtree_core::Hash) -> Result<bool, hashtree_core::StoreError> {
            self.inner.has(hash).await
        }
        async fn delete(
            &self,
            hash: &hashtree_core::Hash,
        ) -> Result<bool, hashtree_core::StoreError> {
            self.inner.delete(hash).await
        }
    }

    block_on(async {
        use hashtree_index::CompactLinksOptions;

        let store = Arc::new(RecordingStore {
            inner: MemoryStore::new(),
            reads: Mutex::new(Vec::new()),
        });
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(8) })
            .with_read_concurrency(4);
        let ht = HashTree::new(HashTreeConfig::new(Arc::clone(&store)));

        // Build a 3-level tree wrapped in 8 unary internal nodes.
        let items: Vec<(String, Cid)> = (0..250usize)
            .map(|i| (format!("k:{i:04}"), cid_from_seed(i + 50)))
            .collect();
        let base_root = btree.build_links(items.clone()).await.unwrap().unwrap();
        let mut skewed_root = base_root.clone();
        for _ in 0..8 {
            skewed_root = ht
                .put_directory(vec![DirEntry::from_cid(&items[0].0, &skewed_root)
                    .with_size(items.len() as u64)
                    .with_link_type(LinkType::Dir)])
                .await
                .unwrap();
        }

        // First compact without verification to record exact baseline old-tree reads.
        store.reads.lock().unwrap().clear();
        let unverified = btree
            .compact_links(
                &skewed_root,
                CompactLinksOptions {
                    target_order: Some(16),
                    min_depth_to_compact: 0,
                    min_consecutive_unary_to_compact: 0,
                    preserve_height: 2,
                    verify: false,
                    verify_max_depth: 64,
                },
            )
            .await
            .unwrap();
        assert!(unverified.compacted);
        let baseline_reads = store.reads.lock().unwrap().clone();
        let old_hashes: HashSet<[u8; 32]> = baseline_reads.iter().copied().collect();

        // Compact again with verification enabled; LinkTreeVerifier must hit
        // CompactVerifyCache for every old-tree node read during BFS instead of
        // re-reading those nodes from the backing store.
        store.reads.lock().unwrap().clear();
        let verified = btree
            .compact_links(
                &skewed_root,
                CompactLinksOptions {
                    target_order: Some(16),
                    min_depth_to_compact: 0,
                    min_consecutive_unary_to_compact: 0,
                    preserve_height: 2,
                    verify: true,
                    verify_max_depth: 64,
                },
            )
            .await
            .unwrap();
        assert!(verified.compacted);
        assert_eq!(verified.root, unverified.root);
        assert!(verified.opaque_verified_subtrees > 0);
        let verified_old_reads: Vec<[u8; 32]> = store
            .reads
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|h| old_hashes.contains(h))
            .collect();
        assert_eq!(
            verified_old_reads.len(),
            baseline_reads.len(),
            "LinkTreeVerifier re-read {} extra old-tree nodes from backing store",
            verified_old_reads
                .len()
                .saturating_sub(baseline_reads.len())
        );
    });
}
