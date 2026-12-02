use std::sync::Arc;

use hashtree_core::{nhash_encode, sha256, MemoryStore};
use hashtree_index::routed::{
    build_routed_base_run, compact_routed_runs, RoutedBaseRunBuildOptions, RoutedCompactionOptions,
};
use hashtree_nostr::search::{
    classify_post_topics, create_enriched_post_search_document, enriched_search_fields,
    is_useful_search_event, open_routed_catalog, stem_and_lemmatize_token, verify_stored_event,
    write_routed_catalog, RoutedCatalogRunInput, WriteRoutedCatalogInput,
};
use hashtree_nostr::StoredNostrEvent;
use nostr::{EventBuilder, Keys, Kind, Tag};

fn sign_stored(
    keys: &Keys,
    kind: u16,
    content: &str,
    tags: Vec<Tag>,
    created_at: u64,
) -> StoredNostrEvent {
    let ev = EventBuilder::new(Kind::from(kind), content)
        .tags(tags)
        .custom_created_at(nostr::Timestamp::from(created_at))
        .sign_with_keys(keys)
        .unwrap();
    StoredNostrEvent {
        id: ev.id.to_hex(),
        pubkey: ev.pubkey.to_hex(),
        created_at: ev.created_at.as_secs(),
        kind: ev.kind.as_u16() as u32,
        tags: ev.tags.iter().map(|t| t.as_slice().to_vec()).collect(),
        content: ev.content.clone(),
        sig: ev.sig.to_string(),
    }
}

#[test]
fn enrichment_stems_topics_and_signature_verification() {
    assert_eq!(stem_and_lemmatize_token("running"), "run");
    assert_eq!(stem_and_lemmatize_token("Café"), "cafe");
    assert_eq!(stem_and_lemmatize_token("bitcoins"), "bitcoin");
    assert_eq!(stem_and_lemmatize_token("decentralized"), "decentr");

    let keys = Keys::generate();
    let ev = sign_stored(
        &keys,
        1,
        "Building decentralized Bitcoin lightning nodes with Rust and #nostr",
        vec![Tag::hashtag("bitcoin"), Tag::hashtag("rustlang")],
        1_700_000_100,
    );
    assert!(verify_stored_event(&ev));
    assert!(is_useful_search_event(&ev));

    let mut tampered = ev.clone();
    tampered.content.push('!');
    assert!(!verify_stored_event(&tampered));

    let topics = classify_post_topics(&ev);
    assert!(topics.contains(&"bitcoin".to_owned()));
    assert!(topics.contains(&"nostr".to_owned()));
    assert!(topics.contains(&"programming".to_owned()));

    let doc = create_enriched_post_search_document(&ev, &["Satoshi".to_owned()]);
    assert_eq!(doc.id, ev.id);
    assert!(doc.fields["author"].contains(&"Satoshi".to_owned()));
    assert!(doc.fields["hashtags"].contains(&"#bitcoin".to_owned()));
    assert!(doc.fields["stems"].contains(&"build".to_owned()));
    assert!(doc.fields["topics"].contains(&"bitcoin".to_owned()));
}

#[tokio::test]
async fn routed_catalog_build_compact_and_open_roundtrip() {
    let store = Arc::new(MemoryStore::new());
    let keys = Keys::generate();
    let ev1 = sign_stored(
        &keys,
        1,
        "First bitcoin lightning post #btc",
        vec![Tag::hashtag("btc")],
        1_700_000_010,
    );
    let ev2 = sign_stored(
        &keys,
        30023,
        "Deep dive into hashtree decentralized indexing",
        vec![Tag::parse(["title", "Hashtree Indexing"]).unwrap()],
        1_700_000_020,
    );

    let opts = RoutedBaseRunBuildOptions {
        fields: enriched_search_fields(),
        document_target_page_bytes: 65_536,
        posting_target_page_bytes: 131_072,
        term_target_page_bytes: 65_536,
        ..Default::default()
    };

    let d1 = create_enriched_post_search_document(&ev1, &["Alice".to_owned()]);
    let d2 = create_enriched_post_search_document(&ev2, &["Alice".to_owned()]);
    let run0 = build_routed_base_run(Arc::clone(&store), vec![d1], &opts)
        .await
        .unwrap();
    let run1 = build_routed_base_run(Arc::clone(&store), vec![d2], &opts)
        .await
        .unwrap();
    let merged = compact_routed_runs(
        Arc::clone(&store),
        run0.root,
        run1.root,
        &RoutedCompactionOptions::default(),
    )
    .await
    .unwrap();

    let source_root = nhash_encode(&sha256(b"fake-source-snapshot")).unwrap();
    let catalog = write_routed_catalog(
        Arc::clone(&store),
        WriteRoutedCatalogInput {
            publisher_id: keys.public_key().to_hex(),
            generated_at: 1_700_000_050,
            batch_size: 2_500,
            source_event_root: source_root,
            runs: vec![RoutedCatalogRunInput {
                root: merged.root,
                level: 1,
                oldest_batch: 0,
                newest_batch_exclusive: 2,
                kinds: vec![1, 30023],
                since: 1_700_000_010,
                until: 1_700_000_020,
            }],
            max_reachable_node_count: None,
        },
    )
    .await
    .unwrap();

    let opened = open_routed_catalog(&*store, &catalog.root).await.unwrap();
    assert_eq!(opened, catalog.manifest);
    assert_eq!(opened.scoring.document_count, 2);
    assert_eq!(opened.source.coverage.event_count, 2);
    assert_eq!(opened.source.coverage.kinds, vec![1, 30023]);

    if let Ok(out_dir) = std::env::var("HTREE_CROSS_VERIFY_DIR") {
        let dir = std::path::Path::new(&out_dir);
        std::fs::create_dir_all(dir).unwrap();
        let blocks = store.keys();
        for hash in blocks {
            let bytes = hashtree_core::Store::get(&*store, &hash)
                .await
                .unwrap()
                .unwrap();
            std::fs::write(dir.join(hex::encode(hash)), bytes).unwrap();
        }
        std::fs::write(dir.join("root.txt"), nhash_encode(&catalog.root).unwrap()).unwrap();
    }
}

#[test]
fn oversized_event_rejected_before_packed_page_limit() {
    let keys = Keys::generate();
    let huge = sign_stored(
        &keys,
        30023,
        &"\"quote\" ".repeat(25_000),
        vec![],
        1_700_000_000,
    );
    assert!(
        !is_useful_search_event(&huge),
        "oversized event whose double-escaped StoredDocument exceeds 256 KiB must be rejected"
    );
}
