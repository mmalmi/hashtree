use super::tests::spawn_test_server_with_auth;
use crate::storage::HashtreeStore;
use anyhow::Result;
use hashtree_config::StorageBackend;
use hashtree_core::{
    nhash_encode, nhash_encode_full, sha256, to_hex, DirEntry, HashTree, HashTreeConfig, LinkType,
    NHashData,
};
use hashtree_lmdb::{
    ExternalBlobOptions, LmdbBlobStore, PoolMemberConfig, PoolStore, PoolStoreConfig,
    SHARED_BLOB_POOL_DIR_NAME,
};
use serde_json::json;
use std::sync::Arc;
use tempfile::TempDir;

#[derive(Clone, Copy, Debug)]
enum Damage {
    MissingFile,
    CorruptFile,
    MissingMemberEntry,
}

async fn reject_stale_payload(link_type: Option<LinkType>) -> Result<()> {
    for damage in [
        Damage::MissingFile,
        Damage::CorruptFile,
        Damage::MissingMemberEntry,
    ] {
        let temp = TempDir::new()?;
        let data_dir = temp.path().join("db");
        let member_dir = temp.path().join("member");
        let external_dir = temp.path().join("payloads");
        let map_size = 32 * 1024 * 1024;
        {
            let pool = PoolStore::open(
                data_dir.join(SHARED_BLOB_POOL_DIR_NAME),
                PoolStoreConfig::default(),
            )?;
            pool.add_member(
                PoolMemberConfig::new(member_dir.clone(), map_size).with_external_blobs(
                    external_dir.clone(),
                    1,
                    true,
                    None,
                ),
            )?;
        }
        let store = Arc::new(HashtreeStore::with_options_and_backend(
            &data_dir,
            None,
            map_size,
            false,
            &StorageBackend::Lmdb,
        )?);
        let member = LmdbBlobStore::with_exact_map_size_and_external_blob_options(
            &member_dir,
            map_size as usize,
            Some(ExternalBlobOptions {
                base_path: external_dir.clone(),
                min_bytes: 1,
                sync: true,
                pack_target_bytes: None,
            }),
        )?;
        let tree = HashTree::new(HashTreeConfig::new(store.store_arc()));
        let (leaf, size) = tree
            .put(b"encrypted payload that must remain readable")
            .await?;
        let root = match link_type {
            Some(kind) => {
                tree.put_directory(vec![DirEntry::from_cid("leaf", &leaf)
                    .with_size(size)
                    .with_link_type(kind)])
                    .await?
            }
            None => leaf.clone(),
        };
        let raw = member
            .get_sync(&leaf.hash)?
            .expect("stored fixture payload");
        let hash = to_hex(&leaf.hash);
        let payload_path = external_dir
            .join(&hash[..2])
            .join(&hash[2..4])
            .join(&hash[4..]);
        assert_eq!(std::fs::read(&payload_path)?, raw);
        match damage {
            Damage::MissingFile => std::fs::remove_file(&payload_path)?,
            Damage::CorruptFile => {
                let mut corrupt = raw.clone();
                corrupt[0] ^= 1;
                std::fs::write(&payload_path, corrupt)?;
            }
            Damage::MissingMemberEntry => assert!(member.delete_sync(&leaf.hash)?),
        }
        // Deliberately retain the Pool catalog entry: metadata alone is not proof
        // that a stored payload still exists and matches its content address.
        assert_eq!(
            store.router().blob_size_sync(&leaf.hash)?,
            Some(raw.len() as u64)
        );
        let nhash = nhash_encode_full(&NHashData {
            hash: root.hash,
            decrypt_key: root.key,
        })?;
        let (port, handle) = spawn_test_server_with_auth(Arc::clone(&store)).await?;
        let client = reqwest::Client::new();
        let request = || {
            client
                .post(format!("http://127.0.0.1:{port}/api/pin-tree"))
                .basic_auth("test-user", Some("test-password"))
                .json(&json!({ "nhash": nhash }))
        };
        let response = request().send().await?;
        assert_eq!(
            response.status(),
            match damage {
                Damage::MissingMemberEntry if link_type.is_none() => reqwest::StatusCode::NOT_FOUND,
                Damage::MissingMemberEntry => reqwest::StatusCode::UNPROCESSABLE_ENTITY,
                _ => reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            },
            "unexpected response for {link_type:?} with {damage:?}"
        );
        assert!(!store.is_pinned(&root.hash)?);
        assert!(store.get_tree_meta(&root.hash)?.is_none());
        assert!(store.list_indexed_trees()?.is_empty());

        match damage {
            Damage::MissingMemberEntry => {
                assert!(member.put_sync(leaf.hash, &raw)?);
            }
            _ => std::fs::write(payload_path, &raw)?,
        }
        let response = request().send().await?;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let result: serde_json::Value = response.json().await?;
        assert_eq!(
            result["indexed_hashes"],
            if link_type.is_some() { 2 } else { 1 }
        );
        assert!(store.is_pinned(&root.hash)?);
        handle.abort();
    }
    Ok(())
}

#[tokio::test]
async fn pin_tree_rejects_stale_blob_payloads() -> Result<()> {
    reject_stale_payload(Some(LinkType::Blob)).await
}

#[tokio::test]
async fn pin_tree_rejects_stale_file_payloads() -> Result<()> {
    reject_stale_payload(Some(LinkType::File)).await
}

#[tokio::test]
async fn pin_tree_rejects_stale_root_payloads() -> Result<()> {
    reject_stale_payload(None).await
}

#[tokio::test]
async fn pin_tree_verifies_payload_hash_without_pool_validation() -> Result<()> {
    let temp = TempDir::new()?;
    let store = Arc::new(HashtreeStore::with_options_and_backend(
        temp.path(),
        None,
        1024 * 1024,
        false,
        &StorageBackend::Fs,
    )?);
    let original = b"correct bytes";
    let hash = sha256(original);
    // The filesystem adapter returns bytes without hash verification. Keep a
    // same-length corrupt payload under the expected address to test the pin
    // boundary itself, independently of PoolStore's verified-read protection.
    store.router().put_sync(hash, b"damaged bytes")?;
    let (port, handle) = spawn_test_server_with_auth(Arc::clone(&store)).await?;
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/api/pin-tree"))
        .basic_auth("test-user", Some("test-password"))
        .json(&json!({ "nhash": nhash_encode(&hash)? }))
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!store.is_pinned(&hash)?);
    assert!(store.get_tree_meta(&hash)?.is_none());
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn pin_tree_reuses_verified_subtrees_invalidates_on_delete_and_honors_cancel() -> Result<()> {
    use crate::storage::{PinTreeError, PRIORITY_OWN};
    use std::sync::atomic::AtomicBool;

    let temp = TempDir::new()?;
    let store = Arc::new(HashtreeStore::with_options_and_backend(
        temp.path(),
        None,
        64 * 1024 * 1024,
        false,
        &StorageBackend::Lmdb,
    )?);
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());

    let (blob_a, size_a) = tree.put(b"run-00 payload alpha").await?;
    let (blob_b, size_b) = tree.put(b"run-00 payload beta").await?;
    let run_0 = tree
        .put_directory(vec![
            DirEntry::from_cid("a", &blob_a)
                .with_size(size_a)
                .with_link_type(LinkType::Blob),
            DirEntry::from_cid("b", &blob_b)
                .with_size(size_b)
                .with_link_type(LinkType::Blob),
        ])
        .await?;
    let root_1 = tree
        .put_directory(vec![
            DirEntry::from_cid("run-00", &run_0).with_link_type(LinkType::Dir)
        ])
        .await?;

    let limits = store.tree_index_limits();
    // Cancellation aborts before writing any pin/index state.
    let cancelled = AtomicBool::new(true);
    let err = store
        .pin_and_index_tree_cancellable(
            &root_1,
            "pinned",
            Some("r1"),
            PRIORITY_OWN,
            limits,
            Some(&cancelled),
        )
        .unwrap_err();
    assert!(matches!(err, PinTreeError::Cancelled));
    assert!(!store.is_pinned(&root_1.hash)?);
    assert!(store.get_tree_meta(&root_1.hash)?.is_none());

    // First full pin verifies and caches the run-00 subtree.
    let res_1 = store.pin_and_index_tree(&root_1, "pinned", Some("r1"), PRIORITY_OWN, limits)?;
    assert_eq!(res_1.indexed_hashes, 4);
    assert_eq!(res_1.total_size, size_a + size_b);
    assert!(!res_1.already_pinned);

    // Second catalog root shares immutable run-00 nested inside a rewritten `runs` dir.
    let (blob_c, size_c) = tree.put(b"run-01 payload gamma").await?;
    let run_1 = tree
        .put_directory(vec![DirEntry::from_cid("c", &blob_c)
            .with_size(size_c)
            .with_link_type(LinkType::Blob)])
        .await?;
    let runs_v1 = tree
        .put_directory(vec![
            DirEntry::from_cid("run-00", &run_0).with_link_type(LinkType::Dir)
        ])
        .await?;
    let nested_root_1 = tree
        .put_directory(vec![
            DirEntry::from_cid("runs", &runs_v1).with_link_type(LinkType::Dir)
        ])
        .await?;
    let nested_res_1 =
        store.pin_and_index_tree(&nested_root_1, "pinned", Some("nr1"), PRIORITY_OWN, limits)?;
    assert_eq!(nested_res_1.indexed_hashes, 5);
    assert_eq!(nested_res_1.total_size, size_a + size_b);

    let runs_v2 = tree
        .put_directory(vec![
            DirEntry::from_cid("run-00", &run_0).with_link_type(LinkType::Dir),
            DirEntry::from_cid("run-01", &run_1).with_link_type(LinkType::Dir),
        ])
        .await?;
    let root_2 = tree
        .put_directory(vec![
            DirEntry::from_cid("runs", &runs_v2).with_link_type(LinkType::Dir)
        ])
        .await?;
    let res_2 = store.pin_and_index_tree(&root_2, "pinned", Some("r2"), PRIORITY_OWN, limits)?;
    assert_eq!(res_2.indexed_hashes, 7);
    assert_eq!(res_2.total_size, size_a + size_b + size_c);
    assert!(!res_2.already_pinned);

    // Deleting a blob through the router invalidates the cached subtree so a
    // new root referencing it is rejected as MissingDescendant.
    assert!(store.router().delete_sync(&blob_a.hash)?);
    let (blob_d, size_d) = tree.put(b"run-02 payload delta").await?;
    let root_3 = tree
        .put_directory(vec![
            DirEntry::from_cid("run-00", &run_0).with_link_type(LinkType::Dir),
            DirEntry::from_cid("d", &blob_d)
                .with_size(size_d)
                .with_link_type(LinkType::Blob),
        ])
        .await?;
    let missing = store
        .pin_and_index_tree(&root_3, "pinned", Some("r3"), PRIORITY_OWN, limits)
        .unwrap_err();
    assert!(matches!(missing, PinTreeError::MissingDescendant { .. }));
    assert!(!store.is_pinned(&root_3.hash)?);
    Ok(())
}

#[tokio::test]
async fn pin_tree_ref_key_replaces_superseded_pin_and_unpin_tree_clears_metadata() -> Result<()> {
    let temp = TempDir::new()?;
    let store = Arc::new(HashtreeStore::new(temp.path())?);
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let (shared, shared_size) = tree.put(b"shared shard payload").await?;
    let (v1_only, v1_size) = tree.put(b"catalog v1 delta").await?;
    let (v2_only, v2_size) = tree.put(b"catalog v2 delta").await?;

    let root_1 = tree
        .put_directory(vec![
            DirEntry::from_cid("shared", &shared)
                .with_size(shared_size)
                .with_link_type(LinkType::Blob),
            DirEntry::from_cid("delta", &v1_only)
                .with_size(v1_size)
                .with_link_type(LinkType::Blob),
        ])
        .await?;
    let root_2 = tree
        .put_directory(vec![
            DirEntry::from_cid("shared", &shared)
                .with_size(shared_size)
                .with_link_type(LinkType::Blob),
            DirEntry::from_cid("delta", &v2_only)
                .with_size(v2_size)
                .with_link_type(LinkType::Blob),
        ])
        .await?;
    let nhash_1 = nhash_encode_full(&NHashData {
        hash: root_1.hash,
        decrypt_key: root_1.key,
    })?;
    let nhash_2 = nhash_encode_full(&NHashData {
        hash: root_2.hash,
        decrypt_key: root_2.key,
    })?;

    let (port, handle) = spawn_test_server_with_auth(Arc::clone(&store)).await?;
    let client = reqwest::Client::new();

    // Pin v1 under ref_key.
    let resp1 = client
        .post(format!("http://127.0.0.1:{port}/api/pin-tree"))
        .basic_auth("test-user", Some("test-password"))
        .json(&json!({ "nhash": nhash_1, "ref_key": "post-search/pub/nostr-post-search" }))
        .send()
        .await?;
    assert_eq!(resp1.status(), reqwest::StatusCode::OK);
    assert!(store.is_pinned(&root_1.hash)?);
    assert!(store.get_tree_meta(&root_1.hash)?.is_some());

    // Pin v2 under the same ref_key: v2 becomes pinned and v1's pin + metadata are cleared
    // without deleting v1's blobs (in-flight readers remain safe).
    let resp2 = client
        .post(format!("http://127.0.0.1:{port}/api/pin-tree"))
        .basic_auth("test-user", Some("test-password"))
        .json(&json!({ "nhash": nhash_2, "ref_key": "post-search/pub/nostr-post-search" }))
        .send()
        .await?;
    assert_eq!(resp2.status(), reqwest::StatusCode::OK);
    assert!(!store.is_pinned(&root_1.hash)?);
    assert!(store.get_tree_meta(&root_1.hash)?.is_none());
    assert!(store.is_pinned(&root_2.hash)?);
    assert!(store.get_tree_meta(&root_2.hash)?.is_some());
    assert_eq!(
        store.get_tree_ref("post-search/pub/nostr-post-search")?,
        Some(root_2.hash)
    );
    assert!(store.router().get_sync(&v1_only.hash)?.is_some());
    assert!(store.router().get_sync(&shared.hash)?.is_some());

    // Explicit POST /api/unpin-tree clears v2's pin + metadata cleanly.
    let resp3 = client
        .post(format!("http://127.0.0.1:{port}/api/unpin-tree"))
        .basic_auth("test-user", Some("test-password"))
        .json(&json!({ "nhash": nhash_2 }))
        .send()
        .await?;
    assert_eq!(resp3.status(), reqwest::StatusCode::OK);
    let body3: serde_json::Value = resp3.json().await?;
    assert_eq!(body3["success"], true);
    assert_eq!(body3["removed_edges"], 3);
    assert!(!store.is_pinned(&root_2.hash)?);
    assert!(store.get_tree_meta(&root_2.hash)?.is_none());

    // Bulk POST /api/unpin-trees clears multiple pinned roots in one linear scan
    // while leaving unrelated pinned roots intact.
    let p1 = client
        .post(format!("http://127.0.0.1:{port}/api/pin-tree"))
        .basic_auth("test-user", Some("test-password"))
        .json(&json!({ "nhash": nhash_1 }))
        .send()
        .await?;
    assert_eq!(p1.status(), reqwest::StatusCode::OK);
    let p2 = client
        .post(format!("http://127.0.0.1:{port}/api/pin-tree"))
        .basic_auth("test-user", Some("test-password"))
        .json(&json!({ "nhash": nhash_2 }))
        .send()
        .await?;
    assert_eq!(p2.status(), reqwest::StatusCode::OK);
    let bulk = client
        .post(format!("http://127.0.0.1:{port}/api/unpin-trees"))
        .basic_auth("test-user", Some("test-password"))
        .json(&json!({ "nhashes": [nhash_1] }))
        .send()
        .await?;
    assert_eq!(bulk.status(), reqwest::StatusCode::OK);
    let bulk_body: serde_json::Value = bulk.json().await?;
    assert_eq!(bulk_body["success"], true);
    assert_eq!(bulk_body["trees"], 1);
    assert_eq!(bulk_body["removed_edges"], 3);
    assert!(!store.is_pinned(&root_1.hash)?);
    assert!(store.get_tree_meta(&root_1.hash)?.is_none());
    assert!(store.is_pinned(&root_2.hash)?);
    assert!(store.get_tree_meta(&root_2.hash)?.is_some());

    handle.abort();
    Ok(())
}
