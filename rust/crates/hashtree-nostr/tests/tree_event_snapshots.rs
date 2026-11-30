use std::sync::Arc;

use futures::executor::block_on;
use hashtree_core::{from_hex, nhash_encode, xor_keys, Cid, MemoryStore};
use hashtree_nostr::{
    compare_tree_event_snapshots, is_newer_tree_event_snapshot,
    parse_tree_event_snapshot_permalink, read_tree_event_snapshot, resolve_snapshot_root_cid,
    serialize_tree_event_snapshot_permalink, store_tree_event_snapshot,
    stored_event_from_nostr_sdk_event, StoredNostrEvent, TreeEventSnapshotInfo,
    TreeEventSnapshotPermalink, HASHTREE_ROOT_KIND,
};
use nostr_sdk::{EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp, ToBech32};

fn event(overrides: Option<Vec<Vec<String>>>) -> StoredNostrEvent {
    let keys = Keys::generate();
    let tags = overrides
        .unwrap_or_else(|| {
            vec![
                vec!["d".to_string(), "videos/demo".to_string()],
                vec!["l".to_string(), "hashtree".to_string()],
                vec!["hash".to_string(), "3".repeat(64)],
                vec!["key".to_string(), "4".repeat(64)],
            ]
        })
        .into_iter()
        .map(|raw| Tag::parse(raw).expect("tag"))
        .collect::<Vec<_>>();
    let signed = EventBuilder::new(Kind::Custom(HASHTREE_ROOT_KIND as u16), "")
        .tags(tags)
        .custom_created_at(Timestamp::from_secs(1_700_000_000))
        .sign_with_keys(&keys)
        .expect("sign root event");
    stored_event_from_nostr_sdk_event(&signed)
}

fn snapshot(overrides: impl FnOnce(&mut TreeEventSnapshotInfo)) -> TreeEventSnapshotInfo {
    let snapshot_hash = from_hex(&"6".repeat(64)).expect("snapshot hash");
    let mut snapshot = TreeEventSnapshotInfo {
        event: event(None),
        tree_name: "videos/demo".to_string(),
        root_cid: Cid {
            hash: from_hex(&"3".repeat(64)).expect("root hash"),
            key: Some(from_hex(&"4".repeat(64)).expect("root key").into()),
        },
        visibility: hashtree_core::TreeVisibility::Public,
        labels: vec!["hashtree".to_string()],
        encrypted_key: None,
        key_id: None,
        self_encrypted_key: None,
        self_encrypted_link_key: None,
        snapshot_cid: Cid {
            hash: snapshot_hash,
            key: None,
        },
        snapshot_nhash: nhash_encode(&snapshot_hash).expect("snapshot nhash"),
        npub: PublicKey::from_hex(&"2".repeat(64))
            .expect("pubkey")
            .to_bech32()
            .expect("npub"),
    };
    overrides(&mut snapshot);
    snapshot
}

#[test]
fn stores_and_reads_tree_event_snapshots_with_npub_and_snapshot_nhash() {
    block_on(async {
        let store = Arc::new(MemoryStore::new());
        let event = event(None);

        let snapshot = store_tree_event_snapshot(Arc::clone(&store), &event)
            .await
            .expect("store snapshot")
            .expect("parsed snapshot");
        let restored = read_tree_event_snapshot(store, &snapshot.snapshot_cid, None)
            .await
            .expect("read snapshot")
            .expect("restored snapshot");

        assert!(snapshot.snapshot_nhash.starts_with("nhash1"));
        assert_eq!(
            snapshot.npub,
            PublicKey::from_hex(&event.pubkey)
                .expect("pubkey")
                .to_bech32()
                .expect("npub")
        );
        assert_eq!(restored, snapshot);
    });
}

#[test]
fn same_second_tree_event_snapshots_prefer_the_lowest_id() {
    let low = snapshot(|snapshot| {
        snapshot.event.id = "0".repeat(64);
    });
    let high = snapshot(|snapshot| {
        snapshot.event.id = "f".repeat(64);
    });

    assert!(compare_tree_event_snapshots(&low, &high).is_gt());
    assert!(is_newer_tree_event_snapshot(&low, &high));
    assert!(!is_newer_tree_event_snapshot(&high, &low));
}

#[test]
fn resolves_link_visible_snapshot_roots_with_link_keys() {
    block_on(async {
        let link_key = from_hex(&"7".repeat(64)).expect("link key");
        let content_key = from_hex(&"8".repeat(64)).expect("content key");
        let encrypted_key = xor_keys(&content_key, &link_key);
        let snapshot = snapshot(|snapshot| {
            snapshot.visibility = hashtree_core::TreeVisibility::LinkVisible;
            snapshot.root_cid = Cid {
                hash: from_hex(&"3".repeat(64)).expect("root hash"),
                key: None,
            };
            snapshot.encrypted_key = Some(hex::encode(encrypted_key));
        });

        let resolved = resolve_snapshot_root_cid(&snapshot, Some(&"7".repeat(64)))
            .expect("resolve snapshot root");

        assert_eq!(
            resolved,
            Some(Cid {
                hash: from_hex(&"3".repeat(64)).expect("root hash"),
                key: Some(content_key.into()),
            })
        );
    });
}

#[test]
fn legacy_sharing_link_can_open_an_updated_chk_root() {
    use hashtree_core::{decrypt_object, encrypt_object, mask_object_key, EncryptionMode};
    let (stored, root_key) = encrypt_object(b"updated root", EncryptionMode::ChkV1).unwrap();
    let secret = [7; 32];
    let masked = mask_object_key(&root_key, &secret).unwrap();
    let snapshot = snapshot(|snapshot| {
        snapshot.visibility = hashtree_core::TreeVisibility::LinkVisible;
        snapshot.root_cid = Cid::public(hashtree_core::sha256(&stored));
        snapshot.encrypted_key = Some(hex::encode(masked));
    });
    let resolved = resolve_snapshot_root_cid(&snapshot, Some(&hex::encode(secret)))
        .unwrap()
        .unwrap();
    let key = resolved.key.unwrap();
    assert_eq!(key.mode(), EncryptionMode::LegacyChk);
    assert_eq!(decrypt_object(&stored, &key).unwrap(), b"updated root");
    let (_, random_key) = encrypt_object(b"updated root", EncryptionMode::RndV1).unwrap();
    assert!(mask_object_key(&random_key, &secret).is_err());
}

#[test]
fn serializes_and_parses_tree_event_snapshot_permalinks() {
    let snapshot_nhash =
        nhash_encode(&from_hex(&"6".repeat(64)).expect("snapshot hash")).expect("snapshot nhash");
    let serialized = serialize_tree_event_snapshot_permalink(&TreeEventSnapshotPermalink {
        snapshot_nhash: snapshot_nhash.clone(),
        path: vec!["nested folder".to_string(), "video.mp4".to_string()],
        link_key: Some("a".repeat(64)),
    })
    .expect("serialize permalink");

    assert_eq!(
        serialized,
        format!(
            "{}/nested%20folder/video.mp4?snapshot=1&k={}",
            snapshot_nhash,
            "a".repeat(64)
        )
    );

    assert_eq!(
        parse_tree_event_snapshot_permalink(&format!(
            "https://sites.iris.to/#/{}/index.html?snapshot=1&k={}",
            snapshot_nhash,
            "b".repeat(64)
        )),
        Some(TreeEventSnapshotPermalink {
            snapshot_nhash: snapshot_nhash.clone(),
            path: vec!["index.html".to_string()],
            link_key: Some("b".repeat(64)),
        })
    );

    assert_eq!(
        parse_tree_event_snapshot_permalink(&format!(
            "https://sites.iris.to/#/{}/%2e%2e/secret?snapshot=1",
            snapshot_nhash
        )),
        None
    );
}
