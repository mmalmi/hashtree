use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::executor::block_on;
use hashtree_core::{Cid, Hash, MemoryStore, Store, StoreError};
use hashtree_index::{BTree, BTreeOptions, SearchIndex, SearchIndexOptions, SearchOptions};

#[derive(Default)]
struct CountingStore {
    inner: MemoryStore,
    gets: AtomicUsize,
}

#[async_trait]
impl Store for CountingStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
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

fn cid_from_seed(seed: u8) -> Cid {
    let mut hash = [0u8; 32];
    for (index, byte) in hash.iter_mut().enumerate() {
        *byte = seed.wrapping_add(index as u8);
    }
    Cid::public(hash)
}

#[test]
fn keeps_whole_tokens_and_splits_camel_case_variants() {
    let store = Arc::new(MemoryStore::new());
    let index = SearchIndex::new(
        store,
        SearchIndexOptions {
            order: Some(4),
            ..Default::default()
        },
    );

    assert_eq!(
        index.parse_keywords("SirLibre"),
        vec!["sirlibre", "sir", "libre"]
    );
    assert_eq!(
        index.parse_keywords("XMLHttpRequest42"),
        vec!["xmlhttprequest42", "xml", "http", "request"]
    );
}

#[test]
fn ranks_exact_keyword_matches_ahead_of_longer_prefix_matches() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let index = SearchIndex::new(
            store,
            SearchIndexOptions {
                order: Some(4),
                ..Default::default()
            },
        );

        let mut root = None;
        root = Some(
            index
                .index(
                    root.as_ref(),
                    "p:",
                    &["petrix".to_string()],
                    "pubkey-petrix",
                    r#"{"name":"petrix"}"#,
                )
                .await
                .unwrap(),
        );
        root = Some(
            index
                .index(
                    root.as_ref(),
                    "p:",
                    &["petri".to_string()],
                    "pubkey-petri",
                    r#"{"name":"petri"}"#,
                )
                .await
                .unwrap(),
        );

        let results = index
            .search(
                root.as_ref(),
                "p:",
                "petri",
                SearchOptions {
                    limit: Some(10),
                    full_match: false,
                },
            )
            .await
            .unwrap();

        assert_eq!(
            results
                .into_iter()
                .map(|result| result.id)
                .collect::<Vec<_>>(),
            vec!["pubkey-petri".to_string(), "pubkey-petrix".to_string()]
        );
    });
}

#[test]
fn search_links_returns_best_exact_matches_first() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let index = SearchIndex::new(store, SearchIndexOptions::default());

        let mut root = None;
        root = Some(
            index
                .index_link(
                    root.as_ref(),
                    "a:",
                    &["ambient".to_string()],
                    "album-ambient",
                    &cid_from_seed(1),
                )
                .await
                .unwrap(),
        );
        root = Some(
            index
                .index_link(
                    root.as_ref(),
                    "a:",
                    &["ambi".to_string()],
                    "album-ambi",
                    &cid_from_seed(2),
                )
                .await
                .unwrap(),
        );

        let results = index
            .search_links(root.as_ref(), "a:", "ambi", SearchOptions::default())
            .await
            .unwrap();

        assert_eq!(
            results
                .into_iter()
                .map(|result| result.id)
                .collect::<Vec<_>>(),
            vec!["album-ambi".to_string(), "album-ambient".to_string()]
        );
    });
}

#[test]
fn search_and_search_links_bound_prefix_reads_to_scan_limit() {
    block_on(async {
        let store = Arc::new(CountingStore::default());
        let search = SearchIndex::new(
            Arc::clone(&store),
            SearchIndexOptions {
                order: Some(32),
                ..Default::default()
            },
        );
        let btree = BTree::new(Arc::clone(&store), BTreeOptions { order: Some(32) });

        let link_root = search
            .build_links(
                (0..2_000usize).map(|i| (format!("v:nostr:doc{i:04}"), cid_from_seed(i as u8))),
            )
            .await
            .unwrap()
            .unwrap();
        store.gets.store(0, Ordering::Relaxed);
        let link_hits = search
            .search_links(
                Some(&link_root),
                "v:",
                "nostr",
                SearchOptions {
                    limit: Some(5),
                    full_match: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(link_hits.len(), 5);
        assert!(
            store.gets.load(Ordering::Relaxed) < 10,
            "bounded link search read {} blobs instead of stopping at scan limit",
            store.gets.load(Ordering::Relaxed)
        );

        let str_root = btree
            .build((0..400usize).map(|i| (format!("v:nostr:doc{i:04}"), format!("val{i}"))))
            .await
            .unwrap()
            .unwrap();
        store.gets.store(0, Ordering::Relaxed);
        let str_hits = search
            .search(
                Some(&str_root),
                "v:",
                "nostr",
                SearchOptions {
                    limit: Some(5),
                    full_match: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(str_hits.len(), 5);
        // Reads at most 3 tree levels + 10 value blobs (limit * 2) instead of all 400.
        assert!(
            store.gets.load(Ordering::Relaxed) <= 20,
            "bounded string search read {} blobs instead of stopping at scan limit",
            store.gets.load(Ordering::Relaxed)
        );
    });
}
