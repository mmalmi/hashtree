use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use base64::Engine;
use hashtree_blossom::BlossomClient;
use hashtree_config::StorageBackend;
use hashtree_core::{sha256, DirEntry, HashTree, HashTreeConfig, MemoryStore, Store};
use nostr::{EventBuilder, Keys, Kind, Tag, TagKind, Timestamp};

use super::BLOSSOM_AUTH_KIND;
use crate::{HashtreeServer, HashtreeStore};

fn delete_auth(keys: &Keys, hash: &str) -> Result<String> {
    let expires = Timestamp::now().as_secs() + 300;
    let event = EventBuilder::new(Kind::Custom(BLOSSOM_AUTH_KIND), "")
        .tags([
            Tag::custom(TagKind::Custom("t".into()), ["delete"]),
            Tag::custom(TagKind::Custom("x".into()), [hash]),
            Tag::custom(TagKind::Custom("expiration".into()), [expires.to_string()]),
        ])
        .sign_with_keys(keys)?;
    Ok(format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event)?)
    ))
}

#[tokio::test]
async fn two_uploaders_retain_one_backup_after_delete_and_eviction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let capacity = 1024 * 1024;
    let open_store = || {
        HashtreeStore::with_options_and_backend(
            dir.path(),
            None,
            capacity,
            true,
            &StorageBackend::Fs,
        )
    };
    let store = Arc::new(open_store()?);
    let alice = Keys::generate();
    let bob = Keys::generate();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = HashtreeServer::new(store.clone(), addr.to_string())
        .with_allowed_pubkeys([alice.public_key().to_hex(), bob.public_key().to_hex()].into())
        .with_optimistic_blossom_uploads(true);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.run_with_listener_until(listener, async {
        let _ = stopped.await;
    }));
    let url = format!("http://{addr}");
    let client = |keys| {
        BlossomClient::new_empty(keys)
            .with_servers(vec![url.clone()])
            .with_confirmed_upload_receipts()
    };
    let alice_client = client(alice.clone());
    let bob_client = client(bob.clone());

    let source = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(source.clone()));
    let file = b"same encrypted backup for two uploaders";
    let (file_cid, size) = tree.put(file).await?;
    let root = tree
        .put_directory(vec![
            DirEntry::from_cid("shared.txt", &file_cid).with_size(size)
        ])
        .await?;
    let hashes: HashSet<_> = source.keys().into_iter().collect();
    assert!(hashes.len() >= 2);
    for hash in &hashes {
        let bytes = source.get(hash).await?.unwrap();
        tokio::try_join!(alice_client.upload(&bytes), bob_client.upload(&bytes))?;
    }
    assert_eq!(store.router().writable_stats()?.count, hashes.len());
    for writer in [&alice_client, &bob_client] {
        assert!(writer
            .unconfirmed_owners_on_server(&url, &hashes)
            .await?
            .is_empty());
    }

    let http = reqwest::Client::new();
    for hash in &hashes {
        let hex = hex::encode(hash);
        http.delete(format!("{url}/{hex}"))
            .header("Authorization", delete_auth(&alice, &hex)?)
            .send()
            .await?
            .error_for_status()?;
    }
    assert_eq!(
        alice_client
            .unconfirmed_owners_on_server(&url, &hashes)
            .await?,
        hashes
    );
    assert!(bob_client
        .unconfirmed_owners_on_server(&url, &hashes)
        .await?
        .is_empty());
    let disposable = b"cache eviction witness";
    store.put_cached_blob(disposable)?;
    assert!(store.make_room_for_cached_blob(capacity)? > 0);
    assert!(!store.blob_exists(&sha256(disposable))?);

    let _ = stop.send(());
    task.await??;
    drop(store);

    // Reopen the store and restore through a cold HTTP server and a fresh client.
    let reopened = Arc::new(open_store()?);
    let (port, server) = crate::server::tests::spawn_test_server(reopened).await?;
    let url = format!("http://127.0.0.1:{port}");
    let bob_client = BlossomClient::new_empty(bob).with_servers(vec![url.clone()]);
    assert!(bob_client
        .unconfirmed_owners_on_server(&url, &hashes)
        .await?
        .is_empty());
    let restored = Arc::new(MemoryStore::new());
    for hash in &hashes {
        let bytes = bob_client.download(&hex::encode(hash)).await?;
        assert_eq!(sha256(&bytes), *hash);
        restored.put(*hash, bytes).await?;
    }
    let reader = HashTree::new(HashTreeConfig::new(restored));
    let entry = reader.resolve(&root, "shared.txt").await?.unwrap();
    assert_eq!(reader.get(&entry, None).await?.unwrap(), file);
    server.abort();
    Ok(())
}

fn blossom_auth(keys: &Keys, verb: &str, hash: Option<&str>) -> Result<String> {
    let expires = Timestamp::now().as_secs() + 300;
    let mut tags = vec![
        Tag::custom(TagKind::Custom("t".into()), [verb]),
        Tag::custom(TagKind::Custom("expiration".into()), [expires.to_string()]),
    ];
    if let Some(hash) = hash {
        tags.push(Tag::custom(TagKind::Custom("x".into()), [hash]));
    }
    let event = EventBuilder::new(Kind::Custom(BLOSSOM_AUTH_KIND), "")
        .tags(tags)
        .sign_with_keys(keys)?;
    Ok(format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event)?)
    ))
}

#[tokio::test]
async fn operator_grants_enforce_dedup_quotas_downtime_expiry_pins_and_audiences() -> Result<()> {
    use hashtree_buckets::{
        BucketConfig, BucketManager, BucketRole, GrantState, ManualClock, PhysicalStoreConfig,
        ReadAudience, RestoreTerms, DEFAULT_BUCKET_HOSTED, DEFAULT_BUCKET_OWN, DEFAULT_STORE_ID,
    };

    let dir = tempfile::tempdir()?;
    let t0 = 1_700_000_000u64;
    let clock = Arc::new(ManualClock::new(t0));
    let capacity = 2 * 1024 * 1024u64;
    let open_store = || {
        HashtreeStore::with_options_and_backend(
            dir.path(),
            None,
            capacity,
            true,
            &StorageBackend::Fs,
        )
    };
    let open_buckets = |clock: Arc<ManualClock>| {
        let mut buckets = BucketConfig::default_buckets();
        buckets.push(BucketConfig {
            name: "owner-only".into(),
            store_id: DEFAULT_STORE_ID.into(),
            role: BucketRole::Hosted,
            max_size_bytes: None,
            read_audience: ReadAudience::OwnerOnly,
            require_encrypted: true,
            mirror_targets: vec![],
        });
        BucketManager::open_with_clock(
            dir.path().join("buckets"),
            vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, capacity)],
            buckets,
            clock,
        )
    };

    let alice = Keys::generate();
    let bob = Keys::generate();
    let stranger = Keys::generate();
    let alice_pk = alice.public_key().to_bytes();
    let bob_pk = bob.public_key().to_bytes();

    // Prepare an encrypted backup tree for Alice & Bob (shared ciphertext) plus
    // unique encrypted blobs so we can test quotas, retries, pins, and expiry.
    let source = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(source.clone()));
    let shared_payload = b"shared encrypted backup payload across two grant holders";
    let (file_cid, size) = tree.put(shared_payload).await?;
    let root = tree
        .put_directory(vec![
            DirEntry::from_cid("backup.bin", &file_cid).with_size(size)
        ])
        .await?;
    let shared_hashes: HashSet<_> = source.keys().into_iter().collect();
    let mut shared_total_bytes = 0u64;
    for h in &shared_hashes {
        shared_total_bytes += source.get(h).await?.unwrap().len() as u64;
    }
    // Two high-entropy blobs of 2048 bytes each (one unique to Alice, one locally pinned).
    let alice_unique: Vec<u8> = (0..2048).map(|i| ((i * 73 + 17) & 0xff) as u8).collect();
    let alice_pinned: Vec<u8> = (0..2048).map(|i| ((i * 131 + 41) & 0xff) as u8).collect();
    let alice_overflow: Vec<u8> = (0..2048).map(|i| ((i * 197 + 9) & 0xff) as u8).collect();
    let own_private_blob: Vec<u8> = (0..512).map(|i| ((i * 59 + 3) & 0xff) as u8).collect();
    let owner_only_blob: Vec<u8> = (0..512).map(|i| ((i * 83 + 5) & 0xff) as u8).collect();

    let alice_unique_hash = sha256(&alice_unique);
    let alice_pinned_hash = sha256(&alice_pinned);
    let own_private_hash = sha256(&own_private_blob);
    let owner_only_hash = sha256(&owner_only_blob);

    // Exact quota for Alice: shared tree + alice_unique + alice_pinned (no room for alice_overflow!).
    let alice_quota = shared_total_bytes + 4096;

    // --- Phase 1: Live uploads, dedup, zero-byte retries, quota enforcement, read audiences ---
    {
        let store = Arc::new(open_store()?);
        let buckets = Arc::new(open_buckets(clock.clone())?);

        // Store a local private blob in "own" bucket.
        store.put_blob(&own_private_blob)?;
        buckets.record_private_blob(
            DEFAULT_BUCKET_OWN,
            own_private_hash,
            own_private_blob.len() as u64,
        )?;

        // Operator issues time-bounded grant to Alice (expires t0+100, grace 50s)
        // and longer grant to Bob (expires t0+1000, grace 50s), plus an owner-only grant to Alice.
        buckets.issue_operator_grant(
            Some("op-alice".into()),
            DEFAULT_BUCKET_HOSTED,
            alice_pk,
            alice_quota,
            Some(t0 + 100),
            RestoreTerms {
                grace_secs: 50,
                ..RestoreTerms::default()
            },
            None,
        )?;
        buckets.issue_operator_grant(
            Some("op-bob".into()),
            DEFAULT_BUCKET_HOSTED,
            bob_pk,
            alice_quota,
            Some(t0 + 1_000),
            RestoreTerms {
                grace_secs: 50,
                ..RestoreTerms::default()
            },
            None,
        )?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        // public_writes = false and allowed_pubkeys = empty: ONLY grants authorize upload!
        let server = HashtreeServer::new(store.clone(), addr.to_string())
            .with_public_writes(false)
            .with_buckets(buckets.clone())
            .with_optimistic_blossom_uploads(true);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_listener_until(listener, async {
            let _ = stopped.await;
        }));
        let url = format!("http://{addr}");
        let http = reqwest::Client::new();

        // Stranger without grant is rejected (403).
        let stranger_resp = http
            .put(format!("{url}/upload"))
            .header("Authorization", blossom_auth(&stranger, "upload", None)?)
            .body(alice_unique.clone())
            .send()
            .await?;
        assert_eq!(stranger_resp.status(), reqwest::StatusCode::FORBIDDEN);

        // Alice and Bob upload the identical encrypted tree over standard signed Blossom.
        let alice_client = BlossomClient::new_empty(alice.clone())
            .with_servers(vec![url.clone()])
            .with_confirmed_upload_receipts();
        let bob_client = BlossomClient::new_empty(bob.clone())
            .with_servers(vec![url.clone()])
            .with_confirmed_upload_receipts();
        for hash in &shared_hashes {
            let bytes = source.get(hash).await?.unwrap();
            tokio::try_join!(alice_client.upload(&bytes), bob_client.upload(&bytes))?;
        }
        // Physical store holds 1 copy of each shared hash (+ 1 private own blob).
        assert_eq!(
            store.router().writable_stats()?.count,
            shared_hashes.len() + 1
        );
        assert_eq!(
            buckets.get_grant("op-alice").unwrap().used_bytes,
            shared_total_bytes
        );
        assert_eq!(
            buckets.get_grant("op-bob").unwrap().used_bytes,
            shared_total_bytes
        );

        // Alice uploads unique + pinned blobs (filling exact quota).
        alice_client.upload(&alice_unique).await?;
        alice_client.upload(&alice_pinned).await?;
        store.pin(&alice_pinned_hash)?;
        assert_eq!(
            buckets.get_grant("op-alice").unwrap().used_bytes,
            alice_quota
        );

        // Duplicate retry of an existing claim costs 0 additional bytes even at 100% full quota!
        let retry_resp = http
            .put(format!("{url}/upload"))
            .header("Authorization", blossom_auth(&alice, "upload", None)?)
            .body(alice_unique.clone())
            .send()
            .await?;
        assert!(retry_resp.status().is_success());
        assert_eq!(
            buckets.get_grant("op-alice").unwrap().used_bytes,
            alice_quota
        );

        // Over-quota upload fails with 507 Insufficient Storage and does not store bytes.
        let over_resp = http
            .put(format!("{url}/upload"))
            .header("Authorization", blossom_auth(&alice, "upload", None)?)
            .body(alice_overflow.clone())
            .send()
            .await?;
        assert_eq!(
            over_resp.status(),
            reqwest::StatusCode::INSUFFICIENT_STORAGE
        );
        assert!(!store.blob_exists(&sha256(&alice_overflow))?);

        // Private "own" blob is never served over public GET/HEAD.
        let priv_hex = hex::encode(own_private_hash);
        assert_eq!(
            http.get(format!("{url}/{priv_hex}")).send().await?.status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            http.head(format!("{url}/{priv_hex}"))
                .send()
                .await?
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );

        // Upload into owner-only bucket: readable by Alice with auth, 404 for anonymous or Bob.
        buckets.issue_operator_grant(
            Some("op-alice-private".into()),
            "owner-only",
            alice_pk,
            4096,
            Some(t0 + 1_000),
            RestoreTerms::default(),
            None,
        )?;
        let oo_resp = http
            .put(format!("{url}/upload"))
            .header("Authorization", blossom_auth(&alice, "upload", None)?)
            .header("X-Hashtree-Bucket", "owner-only")
            .body(owner_only_blob.clone())
            .send()
            .await?;
        assert!(oo_resp.status().is_success());
        let oo_hex = hex::encode(owner_only_hash);
        assert_eq!(
            http.get(format!("{url}/{oo_hex}")).send().await?.status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            http.get(format!("{url}/{oo_hex}"))
                .header("Authorization", blossom_auth(&bob, "get", Some(&oo_hex))?)
                .send()
                .await?
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
        let alice_get = http
            .get(format!("{url}/{oo_hex}"))
            .header("Authorization", blossom_auth(&alice, "get", Some(&oo_hex))?)
            .send()
            .await?;
        assert_eq!(alice_get.status(), reqwest::StatusCode::OK);
        assert_eq!(
            alice_get.bytes().await?.as_ref(),
            owner_only_blob.as_slice()
        );

        let _ = stop.send(());
        task.await??;
    }

    // --- Phase 2: Node stopped while Alice enters grace (t0 + 120 in [100, 150)) ---
    clock.set(t0 + 120);
    {
        let store = Arc::new(open_store()?);
        let buckets = Arc::new(open_buckets(clock.clone())?);
        let sweep = crate::storage_buckets::run_bucket_expiry_sweep(&buckets, &store)?;
        assert!(sweep.expired_grant_ids.is_empty());
        assert_eq!(
            buckets.get_grant("op-alice").unwrap().state,
            GrantState::Grace
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = HashtreeServer::new(store.clone(), addr.to_string())
            .with_public_writes(false)
            .with_buckets(buckets.clone());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_listener_until(listener, async {
            let _ = stopped.await;
        }));
        let url = format!("http://{addr}");
        let http = reqwest::Client::new();

        // New uploads in "hosted" are closed during grace (403), while restore succeeds!
        let grace_upload = http
            .put(format!("{url}/upload"))
            .header("Authorization", blossom_auth(&alice, "upload", None)?)
            .header("X-Hashtree-Bucket", DEFAULT_BUCKET_HOSTED)
            .body(alice_overflow.clone())
            .send()
            .await?;
        assert_eq!(grace_upload.status(), reqwest::StatusCode::FORBIDDEN);

        let unique_hex = hex::encode(alice_unique_hash);
        let grace_restore = http.get(format!("{url}/{unique_hex}")).send().await?;
        assert_eq!(grace_restore.status(), reqwest::StatusCode::OK);
        assert_eq!(
            grace_restore.bytes().await?.as_ref(),
            alice_unique.as_slice()
        );

        let _ = stop.send(());
        task.await??;
    }

    // --- Phase 3: Node stopped past Alice's grace (t0 + 160 >= 150) ---
    clock.set(t0 + 160);
    {
        let store = Arc::new(open_store()?);
        let buckets = Arc::new(open_buckets(clock.clone())?);
        let sweep = crate::storage_buckets::run_bucket_expiry_sweep(&buckets, &store)?;
        assert_eq!(sweep.expired_grant_ids, vec!["op-alice".to_string()]);
        assert_eq!(
            buckets.get_grant("op-alice").unwrap().state,
            GrantState::Purged
        );

        // Alice's unpinned unique blob was removed, while her locally pinned blob
        // and the shared tree claimed by Bob both survived!
        assert!(!store.blob_exists(&alice_unique_hash)?);
        assert!(store.blob_exists(&alice_pinned_hash)?);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = HashtreeServer::new(store.clone(), addr.to_string())
            .with_public_writes(false)
            .with_buckets(buckets.clone());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_listener_until(listener, async {
            let _ = stopped.await;
        }));
        let url = format!("http://{addr}");

        // Cold restore by Bob from an empty store verifies exact plaintext recovery.
        let bob_client = BlossomClient::new_empty(bob).with_servers(vec![url.clone()]);
        assert!(bob_client
            .unconfirmed_owners_on_server(&url, &shared_hashes)
            .await?
            .is_empty());
        let restored = Arc::new(MemoryStore::new());
        for hash in &shared_hashes {
            let bytes = bob_client.download(&hex::encode(hash)).await?;
            assert_eq!(sha256(&bytes), *hash);
            restored.put(*hash, bytes).await?;
        }
        let reader = HashTree::new(HashTreeConfig::new(restored));
        let entry = reader.resolve(&root, "backup.bin").await?.unwrap();
        assert_eq!(reader.get(&entry, None).await?.unwrap(), shared_payload);

        let _ = stop.send(());
        task.await??;
    }

    Ok(())
}

#[tokio::test]
async fn concurrent_http_uploads_and_batches_enforce_quota_without_overshoot() -> Result<()> {
    use hashtree_buckets::{
        BucketConfig, BucketManager, PhysicalStoreConfig, RestoreTerms, DEFAULT_BUCKET_HOSTED,
        DEFAULT_STORE_ID,
    };

    let dir = tempfile::tempdir()?;
    let capacity = 1024 * 1024u64;
    let store = Arc::new(HashtreeStore::with_options_and_backend(
        dir.path(),
        None,
        capacity,
        true,
        &StorageBackend::Lmdb,
    )?);
    let buckets = Arc::new(BucketManager::open(
        dir.path().join("buckets"),
        vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, capacity)],
        BucketConfig::default_buckets(),
    )?);

    let alice = Keys::generate();
    let bob = Keys::generate();
    let alice_pk = alice.public_key().to_bytes();
    let bob_pk = bob.public_key().to_bytes();

    // Alice's quota fits 1500 bytes: one 1024-byte blob fits, two concurrent 1024-byte blobs do not.
    buckets.issue_operator_grant(
        Some("race-alice".into()),
        DEFAULT_BUCKET_HOSTED,
        alice_pk,
        1500,
        None,
        RestoreTerms::default(),
        None,
    )?;
    // Bob gets 4096 bytes for batch upload testing on the same PoolStore/LMDB backend.
    buckets.issue_operator_grant(
        Some("batch-bob".into()),
        DEFAULT_BUCKET_HOSTED,
        bob_pk,
        4096,
        None,
        RestoreTerms::default(),
        None,
    )?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = HashtreeServer::new(store.clone(), addr.to_string())
        .with_public_writes(false)
        .with_buckets(buckets.clone())
        .with_optimistic_blossom_uploads(true);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.run_with_listener_until(listener, async {
        let _ = stopped.await;
    }));
    let url = format!("http://{addr}");
    let http = reqwest::Client::new();

    let blob_a: Vec<u8> = (0..1024).map(|i| ((i * 37 + 11) & 0xff) as u8).collect();
    let blob_b: Vec<u8> = (0..1024).map(|i| ((i * 53 + 29) & 0xff) as u8).collect();
    let blob_c: Vec<u8> = (0..3072).map(|i| ((i * 97 + 7) & 0xff) as u8).collect();

    // Race two concurrent 1024-byte uploads against Alice's 1500-byte quota.
    let auth_a = blossom_auth(&alice, "upload", None)?;
    let auth_b = blossom_auth(&alice, "upload", None)?;
    let (resp_a, resp_b) = tokio::try_join!(
        http.put(format!("{url}/upload"))
            .header("Authorization", auth_a)
            .body(blob_a.clone())
            .send(),
        http.put(format!("{url}/upload"))
            .header("Authorization", auth_b)
            .body(blob_b.clone())
            .send(),
    )?;
    let statuses = [resp_a.status(), resp_b.status()];
    let ok_count = statuses.iter().filter(|s| s.is_success()).count();
    let full_count = statuses
        .iter()
        .filter(|s| **s == reqwest::StatusCode::INSUFFICIENT_STORAGE)
        .count();
    assert_eq!(ok_count, 1, "expected exactly 1 winner, got {:?}", statuses);
    assert_eq!(
        full_count, 1,
        "expected exactly 1 507 rejection, got {:?}",
        statuses
    );
    let alice_grant = buckets.get_grant("race-alice").unwrap();
    assert_eq!(alice_grant.used_bytes, 1024);
    assert_eq!(alice_grant.reserved_bytes, 0);

    // Build a binary batch payload matching HTBBV1 framing.
    fn encode_batch(blobs: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(super::BINARY_BATCH_UPLOAD_MAGIC);
        out.extend_from_slice(&(blobs.len() as u32).to_be_bytes());
        for b in blobs {
            let hash = sha256(b);
            out.extend_from_slice(&hash);
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&(b.len() as u64).to_be_bytes());
            out.extend_from_slice(b);
        }
        out
    }

    // Bob uploads both blob_a and blob_b via batch-binary (deduping whichever Alice won on PoolStore/LMDB).
    let batch_ok = http
        .post(format!("{url}/upload/batch-binary"))
        .header("Authorization", blossom_auth(&bob, "upload", None)?)
        .body(encode_batch(&[&blob_a, &blob_b]))
        .send()
        .await?;
    assert!(
        batch_ok.status().is_success(),
        "batch upload failed: {}",
        batch_ok.status()
    );
    assert_eq!(buckets.get_grant("batch-bob").unwrap().used_bytes, 2048);
    // Physical LMDB/PoolStore holds only 2 blobs total even though Alice holds 1 claim and Bob holds 2.
    assert_eq!(store.router().writable_stats()?.count, 2);

    // Retrying the exact same batch costs 0 extra bytes.
    let batch_retry = http
        .post(format!("{url}/upload/batch-binary"))
        .header("Authorization", blossom_auth(&bob, "upload", None)?)
        .body(encode_batch(&[&blob_a, &blob_b]))
        .send()
        .await?;
    assert!(batch_retry.status().is_success());
    assert_eq!(buckets.get_grant("batch-bob").unwrap().used_bytes, 2048);

    // A batch with blob_c (3072 bytes) exceeds Bob's remaining 2048 bytes -> 507 and 0 new claims.
    let batch_over = http
        .post(format!("{url}/upload/batch-binary"))
        .header("Authorization", blossom_auth(&bob, "upload", None)?)
        .body(encode_batch(&[&blob_c]))
        .send()
        .await?;
    assert_eq!(
        batch_over.status(),
        reqwest::StatusCode::INSUFFICIENT_STORAGE
    );
    assert_eq!(buckets.get_grant("batch-bob").unwrap().used_bytes, 2048);
    assert_eq!(buckets.get_grant("batch-bob").unwrap().reserved_bytes, 0);
    assert!(!store.blob_exists(&sha256(&blob_c))?);

    let _ = stop.send(());
    task.await??;
    Ok(())
}

#[test]
fn storage_config_roundtrips_buckets_mirror_targets_and_leases() -> Result<()> {
    let raw = r#"
[storage]
max_size_gb = 20
reserved_non_hosted_gb = 4

[[storage.stores]]
store_id = "default"
capacity_bytes = 21474836480
reserved_non_hosted_bytes = 4294967296

[[storage.buckets]]
name = "hosted"
store_id = "default"
role = "hosted"
read_audience = "public"
require_encrypted = true

[[storage.buckets.mirror_targets]]
kind = "blossom"
url = "https://mirror.example"
label = "offsite"

[[storage.buckets.mirror_targets]]
kind = "fs"
path = "/var/backups/mirror"

[storage.leases]
provider_id = "node-test"
accepted_mints = ["https://mint.example"]
quote_ttl_secs = 300

[[storage.leases.plans]]
plan_id = "1gb-30d"
label = "1 GiB / 30 days"
bucket = "hosted"
quota_bytes = 1073741824
term_secs = 2592000
price_sat = 1000
"#;
    let cfg: crate::config::Config = toml::from_str(raw)?;
    assert_eq!(cfg.storage.reserved_non_hosted_gb, 4);
    assert_eq!(cfg.storage.stores.len(), 1);
    assert_eq!(cfg.storage.buckets.len(), 1);
    assert_eq!(cfg.storage.buckets[0].mirror_targets.len(), 2);
    let leases = cfg.storage.leases.expect("leases configured");
    assert_eq!(leases.provider_id, "node-test");
    assert_eq!(leases.plans.len(), 1);
    assert_eq!(leases.plans[0].plan_id, "1gb-30d");
    Ok(())
}

#[tokio::test]
async fn existing_install_upgrade_preserves_legacy_config_unbucketed_blobs_and_allowed_npubs(
) -> Result<()> {
    use hashtree_buckets::{
        BucketConfig, BucketManager, ManualClock, PhysicalStoreConfig, RestoreTerms,
        DEFAULT_BUCKET_HOSTED, DEFAULT_STORE_ID,
    };
    // 1. Legacy v0.5.5/v0.5.6 config.toml (zero bucket/lease fields) parses cleanly with defaults.
    let legacy_toml = r#"
[server]
bind_address = "127.0.0.1:8080"
enable_auth = false
public_writes = false

[storage]
data_dir = "/tmp/legacy-htree"
max_size_gb = 10
"#;
    let legacy_cfg: crate::config::Config = toml::from_str(legacy_toml)?;
    assert_eq!(legacy_cfg.storage.max_size_gb, 10);
    assert_eq!(legacy_cfg.storage.reserved_non_hosted_gb, 0);
    assert!(legacy_cfg.storage.stores.is_empty());
    assert!(legacy_cfg.storage.buckets.is_empty());
    assert!(legacy_cfg.storage.leases.is_none());

    // 2. Existing on-disk store populated BEFORE BucketManager existed (no buckets/journal.wal).
    let dir = tempfile::tempdir()?;
    let store = Arc::new(HashtreeStore::with_options_and_backend(
        dir.path(),
        None,
        64 * 1024 * 1024,
        true,
        &StorageBackend::Fs,
    )?);
    let legacy_author = Keys::generate();
    let legacy_author_hex = legacy_author.public_key().to_hex();
    let legacy_author_pk = legacy_author.public_key().to_bytes();

    let pre_existing_blob = b"pre-existing blob stored before buckets existed".to_vec();
    let pre_existing_hash = sha256(&pre_existing_blob);
    store.put_blob(&pre_existing_blob)?;
    store.set_blob_owner(&pre_existing_hash, &legacy_author_pk)?;
    assert!(!dir.path().join("buckets").exists());

    // 3. Upgrade opens BucketManager in-place without touching existing blobs.
    let clock = Arc::new(ManualClock::new(1_700_000_000));
    let buckets = Arc::new(BucketManager::open_with_clock(
        dir.path().join("buckets"),
        vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 64 * 1024 * 1024)],
        BucketConfig::default_buckets(),
        clock.clone(),
    )?);

    let mut allowed = HashSet::new();
    allowed.insert(legacy_author_hex.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = HashtreeServer::new(store.clone(), addr.to_string())
        .with_public_writes(false)
        .with_allowed_pubkeys(allowed)
        .with_buckets(buckets.clone());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.run_with_listener_until(listener, async {
        let _ = stopped.await;
    }));
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // Pre-existing unbucketed blob remains readable via GET, HEAD, and /list/<pubkey>/check.
    let pre_hex = hex::encode(pre_existing_hash);
    assert_eq!(
        http.head(format!("{base}/{pre_hex}"))
            .send()
            .await?
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        http.get(format!("{base}/{pre_hex}"))
            .send()
            .await?
            .bytes()
            .await?
            .as_ref(),
        pre_existing_blob.as_slice()
    );

    let client = BlossomClient::new_empty(legacy_author.clone()).with_servers(vec![base.clone()]);
    assert!(
        client
            .unconfirmed_owners_on_server(&base, &[pre_existing_hash].into_iter().collect())
            .await?
            .is_empty(),
        "pre-existing blob ownership must remain confirmed after upgrade"
    );

    // Allowed author uploads without any storage grant (100% legacy behavior).
    let fresh_blob = b"new upload from existing allowed_npub without grant".to_vec();
    let fresh_hash = sha256(&fresh_blob);
    let fresh_hex = hex::encode(fresh_hash);
    let upload_resp = http
        .put(format!("{base}/upload"))
        .header(
            "Authorization",
            blossom_auth(&legacy_author, "upload", Some(&fresh_hex))?,
        )
        .header("Content-Type", "application/octet-stream")
        .body(fresh_blob.clone())
        .send()
        .await?;
    assert!(
        upload_resp.status().is_success(),
        "allowed_npub upload failed: {}",
        upload_resp.status()
    );

    // Even if an allowed_npub had a temporary grant that expired, allowlist authority still works.
    let _expired = buckets.issue_operator_grant(
        Some("temp-grant".into()),
        DEFAULT_BUCKET_HOSTED,
        legacy_author_pk,
        1024,
        Some(10),
        RestoreTerms {
            grace_secs: 5,
            ..RestoreTerms::default()
        },
        None,
    )?;
    clock.set(1_700_000_100);
    let post_expiry_blob = b"upload after temp grant expired for allowed_npub".to_vec();
    let post_expiry_hex = hex::encode(sha256(&post_expiry_blob));
    let post_resp = http
        .put(format!("{base}/upload"))
        .header(
            "Authorization",
            blossom_auth(&legacy_author, "upload", Some(&post_expiry_hex))?,
        )
        .header("Content-Type", "application/octet-stream")
        .body(post_expiry_blob)
        .send()
        .await?;
    assert!(
        post_resp.status().is_success(),
        "expired grant must not lock out an existing allowed_npub (got {})",
        post_resp.status()
    );

    let _ = stop.send(());
    task.await??;
    Ok(())
}
