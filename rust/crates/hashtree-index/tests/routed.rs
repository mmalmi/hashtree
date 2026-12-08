use std::collections::BTreeMap;
use std::sync::Arc;

use hashtree_core::{nhash_encode, MemoryStore};
use hashtree_index::routed::{
    append_batch_run, backfill_routed_run_timestamps, build_routed_base_run, compact_routed_runs,
    compare_utf16, complete_compaction, create_leveled_run_state, decode_packed_page,
    encode_packed_page, open_routed_run, plan_publication, tokenize_field, PackedPageKind,
    RoutedBaseRunBuildOptions, RoutedCompactionOptions, SearchDocument,
};

#[test]
fn packed_page_roundtrip_and_utf16_order() {
    // U+FF21 (fullwidth 'A') > U+1F600 (emoji surrogate pair 0xD83D 0xDE00) in UTF-16!
    assert!(compare_utf16("\u{1F600}", "\u{FF21}").is_lt());
    let entries = vec![
        ("\u{FF21}".to_owned(), "fullwidth".to_owned()),
        ("\u{1F600}".to_owned(), "emoji".to_owned()),
        ("alpha".to_owned(), "1".to_owned()),
    ];
    let bytes = encode_packed_page(PackedPageKind::Terms, &entries).unwrap();
    let decoded = decode_packed_page(&bytes).unwrap();
    assert_eq!(decoded.kind, PackedPageKind::Terms);
    assert_eq!(
        decoded.entries,
        vec![
            ("alpha".to_owned(), "1".to_owned()),
            ("\u{1F600}".to_owned(), "emoji".to_owned()),
            ("\u{FF21}".to_owned(), "fullwidth".to_owned()),
        ]
    );
}

#[test]
fn tokenizer_matches_nfkc_hashtags_and_apostrophes() {
    let tokenized = tokenize_field(&["Hello #Bitcoin! Don’t stop #nostr_dev".to_owned()], 4_096);
    assert_eq!(tokenized.length, 5);
    let terms: Vec<&str> = tokenized
        .occurrences
        .iter()
        .map(|o| o.term.as_str())
        .collect();
    assert_eq!(
        terms,
        vec![
            "hello",
            "bitcoin",
            "#bitcoin",
            "don't",
            "stop",
            "nostr_dev",
            "#nostr_dev"
        ]
    );
}

#[test]
fn routed_base_run_and_streaming_compaction_match_direct_union() {
    futures::executor::block_on(async {
        let store = Arc::new(MemoryStore::new());
        let make_doc = |id: &str, text: &str, tag: &str| {
            let mut fields = BTreeMap::new();
            fields.insert("author".to_owned(), vec!["alice".to_owned()]);
            fields.insert("content".to_owned(), vec![text.to_owned()]);
            fields.insert("hashtags".to_owned(), vec![format!("#{tag}")]);
            fields.insert("title".to_owned(), vec![]);
            SearchDocument {
                id: id.to_owned(),
                fields,
                created_at: None,
                value: Some(format!("{{\"id\":\"{id}\"}}")),
            }
        };

        let left_docs = vec![
            make_doc("doc-01", "Bitcoin lightning network", "bitcoin"),
            make_doc("doc-03", "Nostr hashtree search", "nostr"),
        ];
        let right_docs = vec![
            make_doc("doc-02", "Bitcoin nostr integration", "nostr"),
            make_doc("doc-04", "Decentralized rust search", "rust"),
        ];
        let mut all_docs = left_docs.clone();
        all_docs.extend(right_docs.clone());

        let opts = RoutedBaseRunBuildOptions {
            document_target_page_bytes: 256,
            posting_target_page_bytes: 256,
            term_target_page_bytes: 256,
            ..Default::default()
        };

        let left = build_routed_base_run(Arc::clone(&store), left_docs, &opts)
            .await
            .unwrap();
        let right = build_routed_base_run(Arc::clone(&store), right_docs, &opts)
            .await
            .unwrap();
        let direct = build_routed_base_run(Arc::clone(&store), all_docs, &opts)
            .await
            .unwrap();

        let compact_opts = RoutedCompactionOptions {
            document_target_page_bytes: 256,
            posting_target_page_bytes: 256,
            term_target_page_bytes: 256,
            ..Default::default()
        };
        let merged = compact_routed_runs(Arc::clone(&store), left.root, right.root, &compact_opts)
            .await
            .unwrap();

        // Streaming compaction MUST produce the EXACT same content-addressed root hash as direct build!
        assert_eq!(merged.root, direct.root);
        assert_eq!(merged.manifest, direct.manifest);

        // Point lookups work through PageRouterReader.
        let reader = open_routed_run(Arc::clone(&store), merged.root)
            .await
            .unwrap();
        assert!(reader.documents.get("doc-02").await.unwrap().is_some());
        assert!(reader
            .terms
            .as_ref()
            .unwrap()
            .get("bitcoin")
            .await
            .unwrap()
            .is_some());
        assert!(reader
            .terms
            .as_ref()
            .unwrap()
            .get("#nostr")
            .await
            .unwrap()
            .is_some());

        // Leveled run planner binary carry transitions cleanly.
        let state = create_leveled_run_state(2_500);
        let r0 = nhash_encode(&left.root).unwrap();
        let r1 = nhash_encode(&right.root).unwrap();
        let r01 = nhash_encode(&merged.root).unwrap();
        let state = append_batch_run(&state, 0, &r0, 2).unwrap();
        let state = append_batch_run(&state, 1, &r1, 2).unwrap();
        let plan = plan_publication(&state);
        assert_eq!(plan.runnable_tasks.len(), 1);
        let transitioned = complete_compaction(&state, &plan.runnable_tasks[0], &r01).unwrap();
        assert!(!transitioned.replayed);
        assert_eq!(transitioned.state.runs.len(), 1);
        assert_eq!(transitioned.state.runs[0].level, 1);
    });
}

#[test]
fn backfill_routed_run_timestamps_matches_direct_timestamped_build() {
    futures::executor::block_on(async {
        let store = Arc::new(MemoryStore::new());
        let make_doc = |id: &str, text: &str, ts: Option<u64>, stored_ts: u64| {
            let mut fields = BTreeMap::new();
            fields.insert("author".to_owned(), vec!["alice".to_owned()]);
            fields.insert("content".to_owned(), vec![text.to_owned()]);
            fields.insert("hashtags".to_owned(), vec![]);
            fields.insert("title".to_owned(), vec![]);
            SearchDocument {
                id: id.to_owned(),
                fields,
                created_at: ts,
                value: Some(format!("{{\"created_at\":{stored_ts}}}")),
            }
        };

        let legacy_docs = vec![
            make_doc("doc-01", "trump tariffs debate", None, 1_700_000_100),
            make_doc("doc-02", "trump election rally", None, 1_700_000_900),
        ];
        let stamped_docs = vec![
            make_doc(
                "doc-01",
                "trump tariffs debate",
                Some(1_700_000_100),
                1_700_000_100,
            ),
            make_doc(
                "doc-02",
                "trump election rally",
                Some(1_700_000_900),
                1_700_000_900,
            ),
        ];

        let opts = RoutedBaseRunBuildOptions {
            document_target_page_bytes: 256,
            posting_target_page_bytes: 256,
            term_target_page_bytes: 256,
            ..Default::default()
        };
        let legacy = build_routed_base_run(Arc::clone(&store), legacy_docs, &opts)
            .await
            .unwrap();
        let direct = build_routed_base_run(Arc::clone(&store), stamped_docs, &opts)
            .await
            .unwrap();
        assert_ne!(legacy.root, direct.root);

        let compact_opts = RoutedCompactionOptions {
            document_target_page_bytes: 256,
            posting_target_page_bytes: 256,
            term_target_page_bytes: 256,
            ..Default::default()
        };
        let extract = |doc: &hashtree_index::routed::StoredDocument| {
            let v: serde_json::Value = serde_json::from_str(doc.value.as_deref()?).ok()?;
            v.get("created_at")?.as_u64()
        };
        let upgraded =
            backfill_routed_run_timestamps(Arc::clone(&store), legacy.root, &compact_opts, extract)
                .await
                .unwrap()
                .expect("legacy run should be upgraded");

        assert_eq!(upgraded.root, direct.root);
        assert_eq!(upgraded.manifest, direct.manifest);

        // Calling backfill again on an already-upgraded run is a no-op.
        let second = backfill_routed_run_timestamps(
            Arc::clone(&store),
            upgraded.root,
            &compact_opts,
            extract,
        )
        .await
        .unwrap();
        assert!(second.is_none());
    });
}

#[test]
fn prune_routed_run_matches_fresh_build_byte_for_byte() {
    futures::executor::block_on(async {
        let store = Arc::new(MemoryStore::new());
        let make_doc = |id: &str, text: &str, author: &str, ts: u64| SearchDocument {
            id: id.to_owned(),
            fields: BTreeMap::from([("text".to_owned(), vec![text.to_owned()])]),
            created_at: Some(ts),
            value: Some(
                serde_json::json!({ "event": { "id": id, "pubkey": author, "created_at": ts } })
                    .to_string(),
            ),
        };

        let all_docs = vec![
            make_doc("doc-01", "bitcoin nostr lightning", "good-a", 1_700_000_100),
            make_doc("doc-02", "spam exclusiveword nostr", "bad-1", 1_700_000_200),
            make_doc("doc-03", "hashtree nostr search", "good-b", 1_700_000_300),
            make_doc("doc-04", "csam trash exclusive2", "bad-2", 1_700_000_400),
        ];
        let good_docs = vec![all_docs[0].clone(), all_docs[2].clone()];

        let opts = RoutedBaseRunBuildOptions {
            document_target_page_bytes: 256,
            posting_target_page_bytes: 256,
            term_target_page_bytes: 256,
            ..Default::default()
        };
        let full = build_routed_base_run(Arc::clone(&store), all_docs, &opts)
            .await
            .unwrap();
        let expected = build_routed_base_run(Arc::clone(&store), good_docs, &opts)
            .await
            .unwrap();

        let compact_opts = RoutedCompactionOptions {
            document_target_page_bytes: 256,
            posting_target_page_bytes: 256,
            term_target_page_bytes: 256,
            ..Default::default()
        };

        let is_bad = |_id: &str, doc: &hashtree_index::routed::StoredDocument| {
            doc.value
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                .and_then(|v| v.pointer("/event/pubkey")?.as_str().map(str::to_owned))
                .map(|pk| pk.starts_with("bad-"))
                .unwrap_or(false)
        };

        match hashtree_index::routed::prune_routed_run(
            Arc::clone(&store),
            full.root,
            &compact_opts,
            is_bad,
        )
        .await
        .unwrap()
        {
            hashtree_index::routed::RoutedRunPruneOutcome::Pruned { build, dropped_ids } => {
                assert_eq!(dropped_ids, vec!["doc-02".to_owned(), "doc-04".to_owned()]);
                assert_eq!(build.root, expected.root);
                assert_eq!(build.manifest, expected.manifest);
            }
            other => panic!("expected Pruned, got {other:?}"),
        }

        // Pruning again when nothing matches returns Unchanged with the exact root.
        match hashtree_index::routed::prune_routed_run(
            Arc::clone(&store),
            expected.root,
            &compact_opts,
            is_bad,
        )
        .await
        .unwrap()
        {
            hashtree_index::routed::RoutedRunPruneOutcome::Unchanged { root } => {
                assert_eq!(root, expected.root);
            }
            other => panic!("expected Unchanged, got {other:?}"),
        }

        // Pruning all remaining documents returns Empty.
        match hashtree_index::routed::prune_routed_run(
            Arc::clone(&store),
            expected.root,
            &compact_opts,
            |_, _| true,
        )
        .await
        .unwrap()
        {
            hashtree_index::routed::RoutedRunPruneOutcome::Empty { dropped_ids } => {
                assert_eq!(dropped_ids, vec!["doc-01".to_owned(), "doc-03".to_owned()]);
            }
            other => panic!("expected Empty, got {other:?}"),
        }
    });
}
