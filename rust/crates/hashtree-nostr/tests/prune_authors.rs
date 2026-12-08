use std::sync::Arc;

use hashtree_core::MemoryStore;
use hashtree_nostr::{ListEventsOptions, NostrEventStore, StoredNostrEvent};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

fn sign_event(
    keys: &Keys,
    kind: u16,
    created_at: u64,
    content: &str,
    tags: Vec<Tag>,
) -> StoredNostrEvent {
    let ev = EventBuilder::new(Kind::from(kind), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(keys)
        .expect("sign event");
    StoredNostrEvent {
        id: ev.id.to_hex(),
        pubkey: ev.pubkey.to_hex(),
        created_at: ev.created_at.as_secs(),
        kind: u32::from(ev.kind.as_u16()),
        tags: ev.tags.iter().map(|t| t.as_slice().to_vec()).collect(),
        content: ev.content.clone(),
        sig: ev.sig.to_string(),
    }
}

#[tokio::test]
async fn prune_authors_removes_all_nine_projections_and_preserves_kept_authors() {
    let store = Arc::new(MemoryStore::new());
    let events = NostrEventStore::new(store);

    let bad_keys = Keys::generate();
    let keep_keys = Keys::generate();
    let other_bad_keys = Keys::generate();
    let bad_pk = bad_keys.public_key().to_hex();
    let keep_pk = keep_keys.public_key().to_hex();
    let other_bad_pk = other_bad_keys.public_key().to_hex();

    let bad_note = sign_event(
        &bad_keys,
        1,
        1_700_000_010,
        "bad note #nostr",
        vec![
            Tag::parse(["t", "nostr"]).unwrap(),
            Tag::parse(["p", &keep_pk]).unwrap(),
        ],
    );
    let bad_profile = sign_event(&bad_keys, 0, 1_700_000_020, r#"{"name":"bad"}"#, vec![]);
    let bad_article = sign_event(
        &bad_keys,
        30023,
        1_700_000_030,
        "bad article",
        vec![
            Tag::parse(["d", "slug-1"]).unwrap(),
            Tag::parse(["t", "nostr"]).unwrap(),
        ],
    );
    let other_bad_note = sign_event(
        &other_bad_keys,
        1,
        1_700_000_035,
        "other bad note",
        vec![Tag::parse(["t", "nostr"]).unwrap()],
    );

    let keep_note = sign_event(
        &keep_keys,
        1,
        1_700_000_040,
        "good note #nostr",
        vec![
            Tag::parse(["t", "nostr"]).unwrap(),
            Tag::parse(["p", &bad_pk]).unwrap(),
        ],
    );
    let keep_profile = sign_event(&keep_keys, 0, 1_700_000_050, r#"{"name":"good"}"#, vec![]);
    let keep_article = sign_event(
        &keep_keys,
        30023,
        1_700_000_060,
        "good article",
        vec![
            Tag::parse(["d", "slug-1"]).unwrap(),
            Tag::parse(["t", "nostr"]).unwrap(),
        ],
    );

    let all_events = vec![
        bad_note.clone(),
        bad_profile.clone(),
        bad_article.clone(),
        other_bad_note.clone(),
        keep_note.clone(),
        keep_profile.clone(),
        keep_article.clone(),
    ];

    let root = events
        .build(None, all_events)
        .await
        .expect("build index")
        .expect("non-empty root");

    let mut indexed_before = events
        .list_indexed_authors(&root)
        .await
        .expect("list authors");
    indexed_before.sort();
    let mut expected_before = vec![bad_pk.clone(), keep_pk.clone(), other_bad_pk.clone()];
    expected_before.sort();
    assert_eq!(indexed_before, expected_before);

    // Nonexistent author is a no-op returning the exact original root.
    let missing_pk = "f".repeat(64);
    let noop = events
        .prune_authors(&root, &[missing_pk], 16)
        .await
        .expect("noop prune");
    assert_eq!(noop.root.as_ref(), Some(&root));
    assert_eq!(noop.events_removed, 0);
    assert_eq!(noop.authors_with_events, 0);

    // Prune both bad authors with batch_size=1 to exercise multi-batch flushes.
    let report = events
        .prune_authors(&root, &[bad_pk.to_uppercase(), other_bad_pk.clone()], 1)
        .await
        .expect("prune authors");
    let pruned_root = report.root.clone().expect("kept author remains");
    assert_ne!(pruned_root, root);
    assert_eq!(report.authors_requested, 2);
    assert_eq!(report.authors_with_events, 2);
    assert_eq!(report.events_removed, 4);
    assert_eq!(report.by_id_removed, 4);
    assert_eq!(report.replaceable_removed, 1);
    assert_eq!(report.parameterized_replaceable_removed, 1);
    assert!(report.by_tag_removed >= 4);

    // Distinct authors now contains ONLY keep_pk.
    assert_eq!(
        events.list_indexed_authors(&pruned_root).await.unwrap(),
        vec![keep_pk.clone()]
    );

    // Every projection for bad_pk & other_bad_pk is completely empty.
    for dropped in [&bad_note, &bad_profile, &bad_article, &other_bad_note] {
        assert!(events
            .get_by_id(Some(&pruned_root), &dropped.id)
            .await
            .unwrap()
            .is_none());
    }
    assert!(events
        .list_by_author(Some(&pruned_root), &bad_pk, ListEventsOptions::default())
        .await
        .unwrap()
        .is_empty());
    assert!(events
        .list_by_author_and_kind(Some(&pruned_root), &bad_pk, 1, ListEventsOptions::default())
        .await
        .unwrap()
        .is_empty());
    assert!(events
        .get_replaceable(Some(&pruned_root), &bad_pk, 0)
        .await
        .unwrap()
        .is_none());
    assert!(events
        .get_parameterized_replaceable(Some(&pruned_root), &bad_pk, 30023, "slug-1")
        .await
        .unwrap()
        .is_none());

    // Every projection for keep_pk is 100% intact.
    for kept in [&keep_note, &keep_profile, &keep_article] {
        assert_eq!(
            events
                .get_by_id(Some(&pruned_root), &kept.id)
                .await
                .unwrap(),
            Some(kept.clone())
        );
    }
    let recent = events
        .list_recent(Some(&pruned_root), ListEventsOptions::default())
        .await
        .unwrap();
    assert_eq!(recent.len(), 3);
    assert!(recent.iter().all(|e| e.pubkey == keep_pk));

    let kind1 = events
        .list_by_kind(Some(&pruned_root), 1, ListEventsOptions::default())
        .await
        .unwrap();
    assert_eq!(kind1, vec![keep_note.clone()]);

    let by_tag = events
        .list_by_tag(
            Some(&pruned_root),
            "t",
            "nostr",
            ListEventsOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(by_tag.len(), 2);
    assert!(by_tag.iter().all(|e| e.pubkey == keep_pk));

    assert_eq!(
        events
            .get_replaceable(Some(&pruned_root), &keep_pk, 0)
            .await
            .unwrap(),
        Some(keep_profile.clone())
    );
    assert_eq!(
        events
            .get_parameterized_replaceable(Some(&pruned_root), &keep_pk, 30023, "slug-1")
            .await
            .unwrap(),
        Some(keep_article.clone())
    );

    // Original immutable root remains completely readable (safe for in-flight readers).
    assert_eq!(
        events.get_by_id(Some(&root), &bad_note.id).await.unwrap(),
        Some(bad_note)
    );
}
