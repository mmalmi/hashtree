use super::*;
use crate::git::object::{GitObject, ObjectType};
use std::io::Read;

#[test]
fn force_upload_repairs_unchanged_tip_from_local_history() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _, master, dev) = create_repo_with_diverged_master_and_dev();
    let _home = HomeGuard::set(home.path());
    let _cwd = CwdGuard::set(repo.path());
    let _git_dir = EnvGuard::clear("GIT_DIR");
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let data = TempDir::new().unwrap();
    let _data = EnvGuard::set("HTREE_DATA_DIR", data.path().to_str().unwrap());
    let blossom = CountingBlossomServer::new();
    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = config.blossom.read_servers.clone();
    config.blossom.force_upload = true;
    config.server.bind_address = blossom.base_url().trim_start_matches("http://").to_string();
    let keys = nostr::Keys::generate();
    let mut helper = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    let refs = HashMap::from([
        ("refs/heads/master".to_string(), master.clone()),
        ("refs/heads/dev".to_string(), dev.clone()),
        ("refs/tags/retained".to_string(), dev.clone()),
    ]);
    let expected = helper
        .list_objects_for_shas(&[master.clone(), dev], &[])
        .unwrap()
        .into_iter()
        .collect::<HashSet<_>>();
    assert_eq!(
        helper.handle_command("list for-push").unwrap().unwrap(),
        vec![String::new()]
    );
    // Existing refs are readable, but this publisher and server have none of
    // their objects. Re-uploading the same tip must reconstruct full history.
    helper
        .nostr
        .force_fetch_refs_success_for_test(refs.clone(), None, None);
    helper
        .queue_push("refs/heads/master:refs/heads/master")
        .unwrap();
    let result = helper.execute_push().unwrap().unwrap();
    // No relay is configured: exercise the real upload before the metadata gate.
    assert!(
        blossom.get_upload_request_count() + blossom.get_batch_upload_request_count() > 0,
        "{result:?}"
    );
    assert_eq!(blossom.get_upload_check_request_count(), 0);
    let root = helper.storage.get_root_cid().unwrap().unwrap();

    let fresh_data = TempDir::new().unwrap();
    let _fresh_data = EnvGuard::set("HTREE_DATA_DIR", fresh_data.path().to_str().unwrap());
    let fresh = create_test_helper_with_config(config).unwrap();
    let fetched =
        block_on_result(fresh.fetch_git_objects_async(&hex::encode(root.hash), root.key.as_ref()))
            .unwrap();
    assert_eq!(
        fetched
            .into_iter()
            .map(|(oid, _)| oid)
            .collect::<HashSet<_>>(),
        expected
    );
    let fetched_refs = block_on_result(
        fresh
            .nostr
            .fetch_refs_from_hashtree(&hex::encode(root.hash), root.key.as_ref()),
    )
    .unwrap();
    for (name, value) in refs {
        assert_eq!(fetched_refs.get(&name), Some(&value));
    }
}

#[test]
fn git_storage_upload_includes_chunked_objects_and_multilevel_descendants() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = TempDir::new().unwrap();
    let _home = HomeGuard::set(home.path());
    let source_data = TempDir::new().unwrap();
    let _data = EnvGuard::set("HTREE_DATA_DIR", source_data.path().to_str().unwrap());
    let _progress = EnvGuard::set("HTREE_VERBOSE", "1");
    let blossom = CountingBlossomServer::new();
    write_test_config(home.path(), blossom.base_url(), true);
    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = config.blossom.read_servers.clone();
    let helper = create_signed_test_helper(config.clone());
    let mut expected = HashMap::new();
    // Incompressible content exercises the real GitStorage writer: a file below
    // the core default chunk size, and a file with multiple chunk-tree levels.
    for size in [128 * 1024, 12 * 1024 * 1024] {
        let mut bytes = Vec::with_capacity(size);
        for counter in 0..size / 32 {
            bytes.extend_from_slice(&Sha256::digest(counter.to_le_bytes()));
        }
        let oid = helper
            .storage
            .write_raw_object(ObjectType::Blob, &bytes)
            .unwrap();
        expected.insert(oid.to_hex(), bytes);
    }
    let root = helper.storage.build_tree().unwrap();
    let hashes = block_on_result(async {
        let tree = HashTree::new(HashTreeConfig::new(helper.storage.store().clone()));
        for (oid, bytes) in &expected {
            let path = format!(".git/objects/{}/{}", &oid[..2], &oid[2..]);
            let cid = tree.resolve_path(&root, &path).await?.unwrap();
            let encrypted = helper.storage.store().get(&cid.hash).await?.unwrap();
            let plaintext = hashtree_core::decrypt_object(&encrypted, cid.key.as_ref().unwrap())?;
            let node = hashtree_core::decode_tree_node(&plaintext)?;
            assert_eq!(node.node_type, LinkType::File);
            assert_eq!(
                node.links
                    .iter()
                    .any(|link| link.link_type == LinkType::File),
                bytes.len() > hashtree_core::DEFAULT_CHUNK_SIZE,
                "the larger Git object must exercise multiple encrypted tree levels"
            );
        }
        Ok(collect_hashes(&tree, &root, 4).await?)
    })
    .unwrap();

    let result = helper.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    let missing = hashes.iter().filter(|hash| !blossom.has_blob(hash)).count();
    assert_eq!(missing, 0, "upload omitted descendants of real Git objects");

    // A different, empty local store must read every byte over HTTP. The source
    // store remains intact, so accidental shared-cache reuse cannot hide misses.
    let fresh_data = TempDir::new().unwrap();
    let _fresh_data = EnvGuard::set("HTREE_DATA_DIR", fresh_data.path().to_str().unwrap());
    let fresh = create_test_helper_with_config(config).unwrap();
    for hash in &hashes {
        assert!(fresh.storage.store().get_sync(hash).unwrap().is_none());
    }
    let fetched =
        block_on_result(fresh.fetch_git_objects_async(&hex::encode(root.hash), root.key.as_ref()))
            .unwrap();
    assert_eq!(fetched.len(), expected.len());
    for (oid, compressed) in fetched {
        let mut loose = Vec::new();
        flate2::read::ZlibDecoder::new(compressed.as_slice())
            .read_to_end(&mut loose)
            .unwrap();
        let object = GitObject::from_loose_format(&loose).unwrap();
        assert_eq!(object.obj_type, ObjectType::Blob);
        assert_eq!(object.id().to_hex(), oid);
        assert_eq!(object.content, expected.remove(&oid).unwrap());
    }
    assert!(expected.is_empty());
    assert!(blossom.get_request_count() > 0);
}

#[test]
fn multi_ref_push_batches_ancestor_branches_and_tags_into_one_upload() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, base_sha, master_sha, dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home = HomeGuard::set(home.path());
    let _cwd = CwdGuard::set(repo.path());
    let _git_dir = EnvGuard::clear("GIT_DIR");
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let data = TempDir::new().unwrap();
    let _data = EnvGuard::set("HTREE_DATA_DIR", data.path().to_str().unwrap());

    // Create an ancestor branch pointing to `base_sha` and two tags at `master_sha`.
    for args in [
        vec!["branch", "ancestor", &base_sha],
        vec!["tag", "v0.1", &master_sha],
        vec!["tag", "v0.2", &master_sha],
    ] {
        let out = std::process::Command::new("git")
            .args(&args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    let blossom = CountingBlossomServer::new();
    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = config.blossom.read_servers.clone();
    config.server.bind_address = blossom.base_url().trim_start_matches("http://").to_string();
    let keys = nostr::Keys::generate();
    let helper = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();

    // Seed initial remote tree containing `refs/heads/master`.
    let master_objects = helper
        .list_objects_for_shas(std::slice::from_ref(&master_sha), &[])
        .unwrap();
    let master_contents = helper.read_git_objects_batch(&master_objects).unwrap();
    helper
        .storage
        .write_raw_objects_batch(&master_contents)
        .unwrap();
    helper
        .storage
        .import_ref("refs/heads/master", &master_sha)
        .unwrap();
    helper
        .storage
        .import_ref("HEAD", "ref: refs/heads/master")
        .unwrap();
    let initial_root = helper.storage.build_tree().unwrap();
    let seed_upload =
        helper.push_to_file_servers(&hex::encode(initial_root.hash), initial_root.key.as_ref());
    assert!(seed_upload.failed.is_empty(), "{:?}", seed_upload.failed);

    // Fresh helper pushing 4 refs together (ancestor branch + diverged dev + 2 tags).
    let mut pusher = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    let remote_refs = HashMap::from([
        ("HEAD".to_string(), "ref: refs/heads/master".to_string()),
        ("refs/heads/master".to_string(), master_sha.clone()),
    ]);
    pusher.nostr.force_fetch_refs_success_for_test(
        remote_refs,
        Some(hex::encode(initial_root.hash)),
        initial_root.key,
    );
    pusher
        .queue_push("refs/heads/ancestor:refs/heads/ancestor")
        .unwrap();
    pusher.queue_push("refs/heads/dev:refs/heads/dev").unwrap();
    pusher.queue_push("refs/tags/v0.1:refs/tags/v0.1").unwrap();
    pusher.queue_push("refs/tags/v0.2:refs/tags/v0.2").unwrap();

    let batch_before = blossom.get_batch_upload_request_count();
    let _ = pusher.execute_push().unwrap();
    let batch_after = blossom.get_batch_upload_request_count();
    assert_eq!(
        batch_after - batch_before,
        1,
        "4-ref push should upload in a single batched tree publish, not 4 separate uploads"
    );

    let new_root = pusher.storage.get_root_cid().unwrap().unwrap();
    let fresh_data = TempDir::new().unwrap();
    let _fresh_data = EnvGuard::set("HTREE_DATA_DIR", fresh_data.path().to_str().unwrap());
    let fresh = create_test_helper_with_config(config).unwrap();
    let fetched_refs = block_on_result(
        fresh
            .nostr
            .fetch_refs_from_hashtree(&hex::encode(new_root.hash), new_root.key.as_ref()),
    )
    .unwrap();
    assert_eq!(fetched_refs.get("refs/heads/master"), Some(&master_sha));
    assert_eq!(fetched_refs.get("refs/heads/ancestor"), Some(&base_sha));
    assert_eq!(fetched_refs.get("refs/heads/dev"), Some(&dev_sha));
    assert_eq!(fetched_refs.get("refs/tags/v0.1"), Some(&master_sha));
    assert_eq!(fetched_refs.get("refs/tags/v0.2"), Some(&master_sha));
}

#[test]
#[ignore = "benchmark for push_to_file_servers archive_hashes on warm and cold local LMDB cache"]
fn measure_archive_hashes_warm_and_cold_cache() {
    use std::time::Instant;

    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = TempDir::new().unwrap();
    let _home = HomeGuard::set(home.path());
    let blossom = CountingBlossomServer::new();
    blossom.enable_hashtree_extensions();
    write_test_config(home.path(), blossom.base_url(), true);

    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = vec![blossom.base_url().to_string()];
    config.blossom.upload_concurrency = 4;

    let keys = nostr::Keys::generate();
    let pubkey_hex = keys.public_key().to_hex();
    let secret_hex = hex::encode(keys.secret_key().to_secret_bytes());

    let warm_data = TempDir::new().unwrap();
    let _warm_env = EnvGuard::set("HTREE_DATA_DIR", warm_data.path().to_str().unwrap());
    let helper = RemoteHelper::new(
        &pubkey_hex,
        "bench-repo",
        Some(secret_hex.clone()),
        None,
        false,
        config.clone(),
    )
    .unwrap();

    // Seed an encrypted tree with 64 subdirectories x 32 leaf blobs (~2,113 blocks, ~16 MiB).
    let root = block_on_result(async {
        let store = helper.storage.store().clone();
        let buffered = Arc::new(hashtree_core::store::BufferedStore::new_optimistic(store));
        let tree = HashTree::new(HashTreeConfig::new(buffered.clone()).with_chunk_size(64 * 1024));
        let mut dir_entries = Vec::with_capacity(64);
        for d in 0..64usize {
            let mut file_entries = Vec::with_capacity(32);
            for f in 0..32usize {
                let mut data = vec![0u8; 8 * 1024];
                data[..8].copy_from_slice(&((d * 32 + f) as u64).to_le_bytes());
                data[8..16].copy_from_slice(&(0xdead_beef_u64 ^ (f as u64)).to_le_bytes());
                let (cid, size) = tree.put(&data).await?;
                file_entries.push(DirEntry::from_cid(format!("f{f:02}"), &cid).with_size(size));
            }
            let sub_cid = tree.put_directory(file_entries).await?;
            dir_entries.push(
                DirEntry::from_cid(format!("{d:02x}"), &sub_cid).with_link_type(LinkType::Dir),
            );
        }
        let root = tree.put_directory(dir_entries).await?;
        buffered.flush().await?;
        Ok(root)
    })
    .unwrap();

    // Initial upload seeds the Blossom server & owner claims.
    let initial = helper.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    assert!(initial.succeeded.len() == 1, "{initial:?}");

    // 1. Warm local LMDB cache push (all blocks already locally cached and owned on server).
    let warm_gets_before = blossom.get_request_count();
    let warm_batch_before = blossom.get_batch_download_request_count();
    let warm_start = Instant::now();
    let warm_res = helper.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    let warm_ms = warm_start.elapsed().as_secs_f64() * 1000.0;
    assert!(warm_res.succeeded.len() == 1, "{warm_res:?}");
    let warm_gets = blossom.get_request_count() - warm_gets_before;
    let warm_batches = blossom.get_batch_download_request_count() - warm_batch_before;

    // 2. Cold local LMDB cache push (evicted locally, all blocks exist on Blossom with /blob/batch).
    let cold_data = TempDir::new().unwrap();
    let _cold_env = EnvGuard::set("HTREE_DATA_DIR", cold_data.path().to_str().unwrap());
    let cold_helper = RemoteHelper::new(
        &pubkey_hex,
        "bench-repo",
        Some(secret_hex.clone()),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    let cold_gets_before = blossom.get_request_count();
    let cold_batch_before = blossom.get_batch_download_request_count();
    let cold_start = Instant::now();
    let cold_res = cold_helper.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    let cold_ms = cold_start.elapsed().as_secs_f64() * 1000.0;
    assert!(cold_res.succeeded.len() == 1, "{cold_res:?}");
    let cold_gets = blossom.get_request_count() - cold_gets_before;
    let cold_batches = blossom.get_batch_download_request_count() - cold_batch_before;

    // 3. Cold local LMDB cache push against plain Blossom (no /blob/batch, no /list/check).
    {
        let mut st = blossom.state.lock().unwrap();
        st.support_batch_download = false;
        st.support_owner_check = false;
    }
    let plain_data = TempDir::new().unwrap();
    let _plain_env = EnvGuard::set("HTREE_DATA_DIR", plain_data.path().to_str().unwrap());
    let plain_helper = RemoteHelper::new(
        &pubkey_hex,
        "bench-repo",
        Some(secret_hex),
        None,
        false,
        config,
    )
    .unwrap();
    let plain_gets_before = blossom.get_request_count();
    let plain_start = Instant::now();
    let plain_res = plain_helper.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    let plain_ms = plain_start.elapsed().as_secs_f64() * 1000.0;
    assert!(plain_res.succeeded.len() == 1, "{plain_res:?}");
    let plain_gets = blossom.get_request_count() - plain_gets_before;

    println!(
        "PUSH_BENCH warm_ms={warm_ms:.1} warm_gets={warm_gets} warm_batches={warm_batches} cold_batch_ms={cold_ms:.1} cold_gets={cold_gets} cold_batches={cold_batches} cold_plain_ms={plain_ms:.1} plain_gets={plain_gets}"
    );
}

#[test]
fn push_to_file_servers_cold_cache_uses_batch_prefetch_and_recovers_corrupt_local_blob() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = TempDir::new().unwrap();
    let _home = HomeGuard::set(home.path());
    let blossom = CountingBlossomServer::new();
    blossom.enable_hashtree_extensions();
    write_test_config(home.path(), blossom.base_url(), true);

    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = vec![blossom.base_url().to_string()];

    let keys = nostr::Keys::generate();
    let pubkey_hex = keys.public_key().to_hex();
    let secret_hex = hex::encode(keys.secret_key().to_secret_bytes());

    let seed_data = TempDir::new().unwrap();
    let _seed_env = EnvGuard::set("HTREE_DATA_DIR", seed_data.path().to_str().unwrap());
    let seeder = RemoteHelper::new(
        &pubkey_hex,
        "batch-prefetch-repo",
        Some(secret_hex.clone()),
        None,
        false,
        config.clone(),
    )
    .unwrap();

    let (root, sample_leaf) = block_on_result(async {
        let store = seeder.storage.store().clone();
        let buffered = Arc::new(hashtree_core::store::BufferedStore::new_optimistic(store));
        let tree = HashTree::new(HashTreeConfig::new(buffered.clone()).with_chunk_size(64 * 1024));
        let mut dir_entries = Vec::new();
        let mut sample_leaf = None;
        for d in 0..8usize {
            let mut file_entries = Vec::new();
            for f in 0..16usize {
                let payload = format!("dir-{d:02}-file-{f:02}-payload").into_bytes();
                let (cid, size) = tree.put(&payload).await?;
                if sample_leaf.is_none() {
                    sample_leaf = Some(cid.hash);
                }
                file_entries.push(DirEntry::from_cid(format!("f{f:02}"), &cid).with_size(size));
            }
            let sub = tree.put_directory(file_entries).await?;
            dir_entries
                .push(DirEntry::from_cid(format!("d{d:02}"), &sub).with_link_type(LinkType::Dir));
        }
        let root = tree.put_directory(dir_entries).await?;
        buffered.flush().await?;
        Ok((root, sample_leaf.unwrap()))
    })
    .unwrap();

    let seeded = seeder.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    assert_eq!(seeded.succeeded.len(), 1, "{seeded:?}");

    // Cold local LMDB cache should fetch directory and leaf levels via /blob/batch
    // (only the single-hash root level uses individual GET).
    let cold_data = TempDir::new().unwrap();
    let _cold_env = EnvGuard::set("HTREE_DATA_DIR", cold_data.path().to_str().unwrap());
    let cold = RemoteHelper::new(
        &pubkey_hex,
        "batch-prefetch-repo",
        Some(secret_hex.clone()),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    let gets_before = blossom.get_request_count();
    let batches_before = blossom.get_batch_download_request_count();
    let cold_res = cold.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    assert_eq!(cold_res.succeeded.len(), 1, "{cold_res:?}");
    assert!(cold_res.local_complete);
    let cold_gets = blossom.get_request_count() - gets_before;
    let cold_batches = blossom.get_batch_download_request_count() - batches_before;
    assert!(
        cold_batches >= 2,
        "expected /blob/batch prefetch for multi-item levels, got batches={cold_batches} gets={cold_gets}"
    );
    assert!(
        cold_gets <= 1,
        "only the 1-hash root level should use single GET, got gets={cold_gets}"
    );

    // A corrupt local cache entry must still be detected by get_many SHA-256 verification
    // and transparently recovered from Blossom.
    block_on_result(async {
        let store = cold.storage.store().clone();
        store.delete(&sample_leaf).await?;
        store.put(sample_leaf, b"corrupted bytes".to_vec()).await?;
        Ok(())
    })
    .unwrap();
    let gets_before_corrupt = blossom.get_request_count();
    let recovered = cold.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    assert_eq!(recovered.succeeded.len(), 1, "{recovered:?}");
    assert!(recovered.local_complete);
    assert_eq!(
        blossom.get_request_count() - gets_before_corrupt,
        1,
        "corrupt local blob should trigger single fallback fetch from Blossom"
    );
}

#[test]
fn delete_only_push_publishes_new_root_without_deleted_ref_and_preserves_worktree() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _base_sha, master_sha, dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home = HomeGuard::set(home.path());
    let _cwd = CwdGuard::set(repo.path());
    let _git_dir = EnvGuard::clear("GIT_DIR");
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let data = TempDir::new().unwrap();
    let _data = EnvGuard::set("HTREE_DATA_DIR", data.path().to_str().unwrap());

    let blossom = CountingBlossomServer::new();
    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = config.blossom.read_servers.clone();
    config.server.bind_address = blossom.base_url().trim_start_matches("http://").to_string();
    let keys = nostr::Keys::generate();
    let helper = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();

    // Seed initial remote tree containing master (HEAD) and dev.
    let all_objects = helper
        .list_objects_for_shas(&[master_sha.clone(), dev_sha.clone()], &[])
        .unwrap();
    let all_contents = helper.read_git_objects_batch(&all_objects).unwrap();
    helper
        .storage
        .write_raw_objects_batch(&all_contents)
        .unwrap();
    helper
        .storage
        .import_ref("refs/heads/master", &master_sha)
        .unwrap();
    helper
        .storage
        .import_ref("refs/heads/dev", &dev_sha)
        .unwrap();
    helper
        .storage
        .import_ref("HEAD", "ref: refs/heads/master")
        .unwrap();
    let initial_root = helper.storage.build_tree().unwrap();
    let seed_upload =
        helper.push_to_file_servers(&hex::encode(initial_root.hash), initial_root.key.as_ref());
    assert!(seed_upload.failed.is_empty(), "{:?}", seed_upload.failed);

    // Perform a delete-only push of `refs/heads/dev`.
    let mut deleter = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    let remote_refs = HashMap::from([
        ("HEAD".to_string(), "ref: refs/heads/master".to_string()),
        ("refs/heads/master".to_string(), master_sha.clone()),
        ("refs/heads/dev".to_string(), dev_sha.clone()),
    ]);
    deleter.nostr.force_fetch_refs_success_for_test(
        remote_refs,
        Some(hex::encode(initial_root.hash)),
        initial_root.key,
    );
    deleter.queue_push(":refs/heads/dev").unwrap();

    // Without configured relays, Nostr publish fails — and unlike before, the
    // helper MUST NOT falsely emit `ok refs/heads/dev` when publication failed,
    // while still having built and uploaded the updated root without `dev`.
    let results = deleter
        .execute_push()
        .unwrap()
        .expect("push should return status lines");
    assert!(
        results
            .iter()
            .any(|line| line.starts_with("error refs/heads/dev ")),
        "failed delete publish must report error rather than false ok, got: {results:?}"
    );

    let new_root = deleter
        .storage
        .get_root_cid()
        .unwrap()
        .expect("delete-only push must build and publish a new root");
    assert_ne!(
        new_root.hash, initial_root.hash,
        "published root hash must change after deleting a ref"
    );

    // Fresh reader confirms `refs/heads/dev` is gone while `refs/heads/master`
    // and working-tree files remain intact.
    let fresh_data = TempDir::new().unwrap();
    let _fresh_data = EnvGuard::set("HTREE_DATA_DIR", fresh_data.path().to_str().unwrap());
    let fresh = create_test_helper_with_config(config).unwrap();
    let fetched_refs = block_on_result(
        fresh
            .nostr
            .fetch_refs_from_hashtree(&hex::encode(new_root.hash), new_root.key.as_ref()),
    )
    .unwrap();
    assert_eq!(fetched_refs.get("refs/heads/master"), Some(&master_sha));
    assert_eq!(fetched_refs.get("refs/heads/dev"), None);
    let (tree, _) = fresh.build_cached_fetch_tree().unwrap();
    assert!(
        crate::runtime::block_on(tree.resolve_path(&new_root, "master-only.txt"))
            .unwrap()
            .unwrap()
            .is_some(),
        "working tree must remain intact after delete-only push"
    );
    assert!(
        crate::runtime::block_on(tree.resolve_path(&new_root, ".git/index"))
            .unwrap()
            .unwrap()
            .is_some(),
        ".git/index must remain intact after delete-only push"
    );
}

#[test]
fn forked_branch_uses_merge_base_delta_and_packs_only_fork_objects() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, base_sha, master_sha, dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home = HomeGuard::set(home.path());
    let _cwd = CwdGuard::set(repo.path());
    let _git_dir = EnvGuard::clear("GIT_DIR");
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let _min_objects = EnvGuard::set("HTREE_GIT_PACK_CHECKPOINT_MIN_OBJECTS", "3");
    let _underfull = EnvGuard::set("HTREE_GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS", "3");
    let data = TempDir::new().unwrap();
    let _data = EnvGuard::set("HTREE_DATA_DIR", data.path().to_str().unwrap());

    let blossom = CountingBlossomServer::new();
    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = config.blossom.read_servers.clone();
    config.server.bind_address = blossom.base_url().trim_start_matches("http://").to_string();
    let keys = nostr::Keys::generate();

    // Initial push of `master` creates a pack checkpoint.
    let mut initial = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    initial
        .nostr
        .force_fetch_refs_success_for_test(HashMap::new(), None, None);
    initial
        .queue_push("refs/heads/master:refs/heads/master")
        .unwrap();
    let _ = initial.execute_push().unwrap();
    let master_root = initial.storage.get_root_cid().unwrap().unwrap();
    let (tree, _) = initial.build_cached_fetch_tree().unwrap();
    let master_pack_cid =
        crate::runtime::block_on(tree.resolve_path(&master_root, ".git/objects/pack"))
            .unwrap()
            .unwrap()
            .expect("initial master push should have a pack checkpoint");
    let master_pack_names: Vec<String> =
        crate::runtime::block_on(tree.list_directory(&master_pack_cid))
            .unwrap()
            .unwrap()
            .into_iter()
            .filter(|e| e.name.ends_with(".pack"))
            .map(|e| e.name)
            .collect();
    assert!(
        !master_pack_names.is_empty(),
        "initial master push should have pack checkpoint(s)"
    );

    // Push forked `dev` alone (forked off `base_sha`, so `master_sha` is NOT its ancestor).
    let mut fork_pusher = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    let remote_refs = HashMap::from([
        ("HEAD".to_string(), "ref: refs/heads/master".to_string()),
        ("refs/heads/master".to_string(), master_sha.clone()),
    ]);
    fork_pusher.nostr.force_fetch_refs_success_for_test(
        remote_refs,
        Some(hex::encode(master_root.hash)),
        master_root.key,
    );
    fork_pusher
        .remote_refs
        .insert("refs/heads/master".to_string(), master_sha.clone());
    assert_eq!(
        fork_pusher.delta_base_for_push(&dev_sha, false, None),
        Some(base_sha.clone()),
        "forked branch must resolve merge-base with remote ref as delta_base"
    );

    fork_pusher
        .queue_push("refs/heads/dev:refs/heads/dev")
        .unwrap();
    let _ = fork_pusher.execute_push().unwrap();
    assert_eq!(
        fork_pusher
            .cached_root_build_attempts
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "same-HEAD fork push over pack-only base must not fall back to repair hydration"
    );

    let fork_root = fork_pusher.storage.get_root_cid().unwrap().unwrap();
    let (tree2, _) = fork_pusher.build_cached_fetch_tree().unwrap();
    let fork_pack_cid =
        crate::runtime::block_on(tree2.resolve_path(&fork_root, ".git/objects/pack"))
            .unwrap()
            .unwrap()
            .expect("fork push should preserve and add pack checkpoints");
    let fork_pack_names: Vec<String> =
        crate::runtime::block_on(tree2.list_directory(&fork_pack_cid))
            .unwrap()
            .unwrap()
            .into_iter()
            .filter(|e| e.name.ends_with(".pack"))
            .map(|e| e.name)
            .collect();
    assert_eq!(
        fork_pack_names.len(),
        master_pack_names.len() + 1,
        "expected inherited master packs plus new fork delta pack, got: {fork_pack_names:?}"
    );
    assert!(
        crate::runtime::block_on(tree2.resolve_path(&fork_root, "master-only.txt"))
            .unwrap()
            .unwrap()
            .is_some(),
        "master working tree must remain intact after pushing forked branch"
    );
    assert!(
        crate::runtime::block_on(tree2.resolve_path(&fork_root, "dev-only.txt"))
            .unwrap()
            .unwrap()
            .is_none(),
        "forked branch files must not replace HEAD working tree"
    );
}

#[test]
fn batch_multi_ref_push_builds_pack_checkpoints_for_initial_and_incremental_refs() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _base_sha, master_sha, dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home = HomeGuard::set(home.path());
    let _cwd = CwdGuard::set(repo.path());
    let _git_dir = EnvGuard::clear("GIT_DIR");
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let _min_objects = EnvGuard::set("HTREE_GIT_PACK_CHECKPOINT_MIN_OBJECTS", "3");
    let _underfull = EnvGuard::set("HTREE_GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS", "3");
    let data = TempDir::new().unwrap();
    let _data = EnvGuard::set("HTREE_DATA_DIR", data.path().to_str().unwrap());

    // Add an annotated tag on `dev` so we have a multi-ref batch with branch + tag.
    let tag_out = std::process::Command::new("git")
        .args(["tag", "-a", "v-dev", "-m", "annotated dev tag", &dev_sha])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert!(tag_out.status.success());

    let blossom = CountingBlossomServer::new();
    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = config.blossom.read_servers.clone();
    config.server.bind_address = blossom.base_url().trim_start_matches("http://").to_string();
    let keys = nostr::Keys::generate();

    // Case 1: Initial batch push of `master`, `dev`, and `v-dev` together.
    let mut initial_batch = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo-initial-batch",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    initial_batch
        .nostr
        .force_fetch_refs_success_for_test(HashMap::new(), None, None);
    initial_batch
        .queue_push("refs/heads/master:refs/heads/master")
        .unwrap();
    initial_batch
        .queue_push("refs/heads/dev:refs/heads/dev")
        .unwrap();
    initial_batch
        .queue_push("refs/tags/v-dev:refs/tags/v-dev")
        .unwrap();
    let _ = initial_batch.execute_push().unwrap();

    let root1 = initial_batch.storage.get_root_cid().unwrap().unwrap();
    let (tree1, _) = initial_batch.build_cached_fetch_tree().unwrap();
    let pack1_cid = crate::runtime::block_on(tree1.resolve_path(&root1, ".git/objects/pack"))
        .unwrap()
        .unwrap()
        .expect("initial multi-ref batch push must build pack checkpoint(s)");
    let pack1_names: Vec<String> = crate::runtime::block_on(tree1.list_directory(&pack1_cid))
        .unwrap()
        .unwrap()
        .into_iter()
        .filter(|e| e.name.ends_with(".pack"))
        .map(|e| e.name)
        .collect();
    assert!(
        pack1_names.len() >= 2,
        "expected bucketed master pack plus extra-ref batch pack, got: {pack1_names:?}"
    );

    // Case 2: Push `master` first, then batch-push `dev` + `v-dev` onto pack-checkpointed `master`.
    let mut step1 = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo-incremental-batch",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    step1
        .nostr
        .force_fetch_refs_success_for_test(HashMap::new(), None, None);
    step1
        .queue_push("refs/heads/master:refs/heads/master")
        .unwrap();
    let _ = step1.execute_push().unwrap();
    let master_root = step1.storage.get_root_cid().unwrap().unwrap();
    let (step1_tree, _) = step1.build_cached_fetch_tree().unwrap();
    let step1_pack_cid =
        crate::runtime::block_on(step1_tree.resolve_path(&master_root, ".git/objects/pack"))
            .unwrap()
            .unwrap()
            .expect("step1 master push should have pack checkpoint(s)");
    let step1_pack_count = crate::runtime::block_on(step1_tree.list_directory(&step1_pack_cid))
        .unwrap()
        .unwrap()
        .into_iter()
        .filter(|e| e.name.ends_with(".pack"))
        .count();

    let mut step2 = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo-incremental-batch",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    step2.nostr.force_fetch_refs_success_for_test(
        HashMap::from([
            ("HEAD".to_string(), "ref: refs/heads/master".to_string()),
            ("refs/heads/master".to_string(), master_sha.clone()),
        ]),
        Some(hex::encode(master_root.hash)),
        master_root.key,
    );
    step2.queue_push("refs/heads/dev:refs/heads/dev").unwrap();
    step2.queue_push("refs/tags/v-dev:refs/tags/v-dev").unwrap();
    let _ = step2.execute_push().unwrap();
    assert_eq!(
        step2
            .cached_root_build_attempts
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "incremental non-HEAD batch push over pack-only master must not trigger repair hydration"
    );

    let root2 = step2.storage.get_root_cid().unwrap().unwrap();
    let (tree2, _) = step2.build_cached_fetch_tree().unwrap();
    let pack2_cid = crate::runtime::block_on(tree2.resolve_path(&root2, ".git/objects/pack"))
        .unwrap()
        .unwrap()
        .expect("incremental batch push must preserve and add pack checkpoints");
    let pack2_names: Vec<String> = crate::runtime::block_on(tree2.list_directory(&pack2_cid))
        .unwrap()
        .unwrap()
        .into_iter()
        .filter(|e| e.name.ends_with(".pack"))
        .map(|e| e.name)
        .collect();
    assert_eq!(
        pack2_names.len(),
        step1_pack_count + 1,
        "expected inherited master packs plus new incremental batch pack, got: {pack2_names:?}"
    );
    assert!(
        crate::runtime::block_on(tree2.resolve_path(&root2, "master-only.txt"))
            .unwrap()
            .unwrap()
            .is_some(),
        "master working tree must remain intact after incremental batch push"
    );
}

#[test]
fn multi_ref_push_preserves_rejected_and_up_to_date_branches() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, base_sha, master_sha, dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home = HomeGuard::set(home.path());
    let _cwd = CwdGuard::set(repo.path());
    let _git_dir = EnvGuard::clear("GIT_DIR");
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let data = TempDir::new().unwrap();
    let _data = EnvGuard::set("HTREE_DATA_DIR", data.path().to_str().unwrap());

    // Create two extra branches: `pr1` pointing at `base_sha` locally while remote
    // has `pr1` at `dev_sha` (so pushing `pr1` is non-fast-forward), and `pr2` as
    // a new branch at `dev_sha`.
    for args in [
        vec!["branch", "pr1", &base_sha],
        vec!["branch", "pr2", &dev_sha],
    ] {
        assert!(git(repo.path(), &args).status.success());
    }

    let blossom = CountingBlossomServer::new();
    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = config.blossom.read_servers.clone();
    config.server.bind_address = blossom.base_url().trim_start_matches("http://").to_string();
    let keys = nostr::Keys::generate();

    // Seed remote root containing HEAD -> master (`master_sha`) and pr1 (`dev_sha`).
    let seeder = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "multi-ref-preserve",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    let all_objects = seeder
        .list_objects_for_shas(&[master_sha.clone(), dev_sha.clone()], &[])
        .unwrap();
    let all_contents = seeder.read_git_objects_batch(&all_objects).unwrap();
    seeder
        .storage
        .write_raw_objects_batch(&all_contents)
        .unwrap();
    seeder
        .storage
        .import_ref("HEAD", "ref: refs/heads/master")
        .unwrap();
    seeder
        .storage
        .import_ref("refs/heads/master", &master_sha)
        .unwrap();
    seeder
        .storage
        .import_ref("refs/heads/pr1", &dev_sha)
        .unwrap();
    let initial_root = seeder.storage.build_tree().unwrap();
    let seed_upload =
        seeder.push_to_file_servers(&hex::encode(initial_root.hash), initial_root.key.as_ref());
    assert!(seed_upload.failed.is_empty(), "{:?}", seed_upload.failed);

    // Push master (already up-to-date), pr1 (non-fast-forward rejected), and pr2 (new).
    let mut pusher = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "multi-ref-preserve",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    let remote_refs = HashMap::from([
        ("HEAD".to_string(), "ref: refs/heads/master".to_string()),
        ("refs/heads/master".to_string(), master_sha.clone()),
        ("refs/heads/pr1".to_string(), dev_sha.clone()),
    ]);
    pusher.nostr.force_fetch_refs_success_for_test(
        remote_refs,
        Some(hex::encode(initial_root.hash)),
        initial_root.key,
    );
    pusher
        .queue_push("refs/heads/master:refs/heads/master")
        .unwrap();
    pusher.queue_push("refs/heads/pr1:refs/heads/pr1").unwrap();
    pusher.queue_push("refs/heads/pr2:refs/heads/pr2").unwrap();

    let statuses = pusher.execute_push().unwrap().unwrap();
    assert!(
        statuses.iter().any(|s| s == "ok refs/heads/master"),
        "up-to-date master should report ok: {statuses:?}"
    );
    assert!(
        statuses
            .iter()
            .any(|s| s.starts_with("error refs/heads/pr1 non-fast-forward")),
        "diverged pr1 should be rejected as non-fast-forward: {statuses:?}"
    );

    let new_root = pusher
        .storage
        .get_root_cid()
        .unwrap()
        .expect("push should build updated tree for pr2");
    let fresh_data = TempDir::new().unwrap();
    let _fresh_data = EnvGuard::set("HTREE_DATA_DIR", fresh_data.path().to_str().unwrap());
    let fresh = create_test_helper_with_config(config).unwrap();
    let fetched_refs = block_on_result(
        fresh
            .nostr
            .fetch_refs_from_hashtree(&hex::encode(new_root.hash), new_root.key.as_ref()),
    )
    .unwrap();
    assert_eq!(
        fetched_refs.get("HEAD").map(String::as_str),
        Some("ref: refs/heads/master"),
        "HEAD must stay on refs/heads/master"
    );
    assert_eq!(
        fetched_refs.get("refs/heads/master"),
        Some(&master_sha),
        "up-to-date master must not be deleted"
    );
    assert_eq!(
        fetched_refs.get("refs/heads/pr1"),
        Some(&dev_sha),
        "rejected non-fast-forward pr1 must remain at its remote SHA and not be deleted"
    );
    assert_eq!(
        fetched_refs.get("refs/heads/pr2"),
        Some(&dev_sha),
        "new pr2 branch must be present"
    );
}

#[test]
fn multi_ref_push_rejects_ref_path_conflict_without_corrupting_existing_ref() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _base_sha, master_sha, dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home = HomeGuard::set(home.path());
    let _cwd = CwdGuard::set(repo.path());
    let _git_dir = EnvGuard::clear("GIT_DIR");
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let data = TempDir::new().unwrap();
    let _data = EnvGuard::set("HTREE_DATA_DIR", data.path().to_str().unwrap());

    let blossom = CountingBlossomServer::new();
    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = config.blossom.read_servers.clone();
    config.server.bind_address = blossom.base_url().trim_start_matches("http://").to_string();
    let keys = nostr::Keys::generate();

    let seeder = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "ref-conflict-repo",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    let objects = seeder
        .list_objects_for_shas(std::slice::from_ref(&master_sha), &[])
        .unwrap();
    let contents = seeder.read_git_objects_batch(&objects).unwrap();
    seeder.storage.write_raw_objects_batch(&contents).unwrap();
    seeder
        .storage
        .import_ref("HEAD", "ref: refs/heads/master")
        .unwrap();
    seeder
        .storage
        .import_ref("refs/heads/master", &master_sha)
        .unwrap();
    seeder
        .storage
        .import_ref("refs/heads/pr", &master_sha)
        .unwrap();
    let initial_root = seeder.storage.build_tree().unwrap();
    let seed_upload =
        seeder.push_to_file_servers(&hex::encode(initial_root.hash), initial_root.key.as_ref());
    assert!(seed_upload.failed.is_empty(), "{:?}", seed_upload.failed);

    let mut pusher = RemoteHelper::new(
        &keys.public_key().to_hex(),
        "ref-conflict-repo",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config.clone(),
    )
    .unwrap();
    pusher.nostr.force_fetch_refs_success_for_test(
        HashMap::from([
            ("HEAD".to_string(), "ref: refs/heads/master".to_string()),
            ("refs/heads/master".to_string(), master_sha.clone()),
            ("refs/heads/pr".to_string(), master_sha.clone()),
        ]),
        Some(hex::encode(initial_root.hash)),
        initial_root.key,
    );
    pusher.queue_push("refs/heads/dev:refs/heads/pr/1").unwrap();
    pusher.queue_push("refs/heads/dev:refs/heads/dev").unwrap();

    let statuses = pusher.execute_push().unwrap().unwrap();
    assert!(
        statuses
            .iter()
            .any(|s| s.starts_with("error refs/heads/pr/1 ref-conflict")),
        "expected ref-conflict rejection for refs/heads/pr/1, got: {statuses:?}"
    );
    let new_root = pusher.storage.get_root_cid().unwrap().unwrap();
    let fresh_data = TempDir::new().unwrap();
    let _fresh_data = EnvGuard::set("HTREE_DATA_DIR", fresh_data.path().to_str().unwrap());
    let fresh = create_test_helper_with_config(config).unwrap();
    let fetched_refs = block_on_result(
        fresh
            .nostr
            .fetch_refs_from_hashtree(&hex::encode(new_root.hash), new_root.key.as_ref()),
    )
    .unwrap();
    assert_eq!(fetched_refs.get("refs/heads/pr"), Some(&master_sha));
    assert_eq!(fetched_refs.get("refs/heads/dev"), Some(&dev_sha));
    assert!(!fetched_refs.contains_key("refs/heads/pr/1"));
}

#[test]
fn pushing_pr_branch_without_remote_head_locally_preserves_remote_head_and_packs() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo_a, base_sha, master_sha, _dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home = HomeGuard::set(home.path());
    let _git_dir = EnvGuard::clear("GIT_DIR");
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let _min_objects = EnvGuard::set("HTREE_GIT_PACK_CHECKPOINT_MIN_OBJECTS", "3");
    let _underfull = EnvGuard::set("HTREE_GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS", "3");

    // Create a second independent repo `repo_b` that only knows `base_sha` + a
    // local PR branch `pr-2`, and does NOT have `master_sha` in its object store.
    // Create a branch pointing at `base_sha` in repo_a so repo_b can fetch only
    // `base_sha` without fetching `master_sha`.
    assert!(git(repo_a.path(), &["branch", "base-only", &base_sha])
        .status
        .success());
    let repo_b = TempDir::new().unwrap();
    assert!(git(repo_b.path(), &["init", "-b", "master"])
        .status
        .success());
    assert!(
        git(repo_b.path(), &["config", "user.email", "test@example.com"])
            .status
            .success()
    );
    assert!(git(repo_b.path(), &["config", "user.name", "Test User"])
        .status
        .success());
    assert!(git(
        repo_b.path(),
        &[
            "fetch",
            repo_a.path().to_str().unwrap(),
            "refs/heads/base-only:refs/heads/base-only",
        ]
    )
    .status
    .success());
    assert!(git(
        repo_b.path(),
        &["checkout", "-q", "-b", "pr-2", "base-only"]
    )
    .status
    .success());
    std::fs::write(repo_b.path().join("pr2.txt"), "pr 2 content\n").unwrap();
    assert!(git(repo_b.path(), &["add", "pr2.txt"]).status.success());
    assert!(git(repo_b.path(), &["commit", "-q", "-m", "Add pr2"])
        .status
        .success());
    let pr2_sha = String::from_utf8(git(repo_b.path(), &["rev-parse", "pr-2"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    assert!(
        !git(
            repo_b.path(),
            &["cat-file", "-e", &format!("{master_sha}^{{commit}}")]
        )
        .status
        .success(),
        "repo_b must not have remote master_sha locally"
    );

    let blossom = CountingBlossomServer::new();
    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.read_servers = vec![blossom.base_url().to_string()];
    config.blossom.write_servers = config.blossom.read_servers.clone();
    config.server.bind_address = blossom.base_url().trim_start_matches("http://").to_string();
    let keys = nostr::Keys::generate();

    // Seed remote from repo_a with pack-checkpointed `master_sha`.
    let seed_data = TempDir::new().unwrap();
    let master_root = {
        let _cwd_a = CwdGuard::set(repo_a.path());
        let _data_a = EnvGuard::set("HTREE_DATA_DIR", seed_data.path().to_str().unwrap());
        let mut initial = RemoteHelper::new(
            &keys.public_key().to_hex(),
            "remote-head-preserve",
            Some(hex::encode(keys.secret_key().to_secret_bytes())),
            None,
            false,
            config.clone(),
        )
        .unwrap();
        initial
            .nostr
            .force_fetch_refs_success_for_test(HashMap::new(), None, None);
        initial
            .queue_push("refs/heads/master:refs/heads/master")
            .unwrap();
        let _ = initial.execute_push().unwrap();
        initial.storage.get_root_cid().unwrap().unwrap()
    };

    // From repo_b with a completely COLD local cache (empty HTREE_DATA_DIR),
    // push `pr-2` while remote HEAD is at `master_sha` (absent from repo_b).
    let cold_data = TempDir::new().unwrap();
    let next_root = {
        let _cwd_b = CwdGuard::set(repo_b.path());
        let _data_b = EnvGuard::set("HTREE_DATA_DIR", cold_data.path().to_str().unwrap());
        let mut pusher = RemoteHelper::new(
            &keys.public_key().to_hex(),
            "remote-head-preserve",
            Some(hex::encode(keys.secret_key().to_secret_bytes())),
            None,
            false,
            config.clone(),
        )
        .unwrap();
        pusher.nostr.force_fetch_refs_success_for_test(
            HashMap::from([
                ("HEAD".to_string(), "ref: refs/heads/master".to_string()),
                ("refs/heads/master".to_string(), master_sha.clone()),
            ]),
            Some(hex::encode(master_root.hash)),
            master_root.key,
        );
        pusher
            .queue_push("refs/heads/pr-2:refs/heads/pr-2")
            .unwrap();
        let _ = pusher.execute_push().unwrap();
        pusher
            .storage
            .get_root_cid()
            .unwrap()
            .expect("pr-2 push over cold cache must succeed without losing remote HEAD")
    };

    let verify_data = TempDir::new().unwrap();
    let _verify_data = EnvGuard::set("HTREE_DATA_DIR", verify_data.path().to_str().unwrap());
    let fresh = create_test_helper_with_config(config).unwrap();
    let fetched_refs = block_on_result(
        fresh
            .nostr
            .fetch_refs_from_hashtree(&hex::encode(next_root.hash), next_root.key.as_ref()),
    )
    .unwrap();
    assert_eq!(
        fetched_refs.get("HEAD").map(String::as_str),
        Some("ref: refs/heads/master"),
        "pushing pr-2 without remote HEAD locally must NOT hijack HEAD"
    );
    assert_eq!(fetched_refs.get("refs/heads/master"), Some(&master_sha));
    assert_eq!(fetched_refs.get("refs/heads/pr-2"), Some(&pr2_sha));

    let (tree, _) = fresh.build_cached_fetch_tree().unwrap();
    assert!(
        crate::runtime::block_on(tree.resolve_path(&next_root, "master-only.txt"))
            .unwrap()
            .unwrap()
            .is_some(),
        "remote HEAD working tree files must be preserved"
    );
    assert!(
        crate::runtime::block_on(tree.resolve_path(&next_root, "pr2.txt"))
            .unwrap()
            .unwrap()
            .is_none(),
        "pr-2 files must not replace master's working tree"
    );
    let pack_cid = crate::runtime::block_on(tree.resolve_path(&next_root, ".git/objects/pack"))
        .unwrap()
        .unwrap()
        .expect("inherited master pack checkpoint must be preserved");
    let packs: Vec<_> = crate::runtime::block_on(tree.list_directory(&pack_cid))
        .unwrap()
        .unwrap()
        .into_iter()
        .filter(|e| e.name.ends_with(".pack"))
        .collect();
    assert!(
        !packs.is_empty(),
        "inherited remote pack checkpoint must remain intact"
    );
}
