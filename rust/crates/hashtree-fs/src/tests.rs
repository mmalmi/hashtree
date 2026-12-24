use super::*;
use hashtree_core::sha256;
use tempfile::TempDir;

#[tokio::test]
async fn test_put_get() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let data = b"hello filesystem";
    let hash = sha256(data);
    store.put(hash, data.to_vec()).await.unwrap();

    assert!(store.has(&hash).await.unwrap());
    assert_eq!(store.get(&hash).await.unwrap(), Some(data.to_vec()));
}

#[tokio::test]
async fn test_get_missing() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let hash = [0u8; 32];
    assert!(!store.has(&hash).await.unwrap());
    assert_eq!(store.get(&hash).await.unwrap(), None);
}

#[tokio::test]
async fn test_delete() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let data = b"delete me";
    let hash = sha256(data);
    store.put(hash, data.to_vec()).await.unwrap();
    assert!(store.has(&hash).await.unwrap());

    assert!(store.delete(&hash).await.unwrap());
    assert!(!store.has(&hash).await.unwrap());
    assert!(!store.delete(&hash).await.unwrap());
}

#[tokio::test]
async fn test_deduplication() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let data = b"same content";
    let hash = sha256(data);

    // First put returns true (newly stored)
    assert!(store.put(hash, data.to_vec()).await.unwrap());
    // Second put returns false (already existed)
    assert!(!store.put(hash, data.to_vec()).await.unwrap());

    assert_eq!(store.list().unwrap().len(), 1);
}

#[tokio::test]
async fn test_list() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let d1 = b"one";
    let d2 = b"two";
    let d3 = b"three";
    let h1 = sha256(d1);
    let h2 = sha256(d2);
    let h3 = sha256(d3);

    store.put(h1, d1.to_vec()).await.unwrap();
    store.put(h2, d2.to_vec()).await.unwrap();
    store.put(h3, d3.to_vec()).await.unwrap();

    let hashes = store.list().unwrap();
    assert_eq!(hashes.len(), 3);
    assert!(hashes.contains(&h1));
    assert!(hashes.contains(&h2));
    assert!(hashes.contains(&h3));
}

#[tokio::test]
async fn test_stats() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let d1 = b"hello";
    let d2 = b"world";
    let h1 = sha256(d1);
    store.put(h1, d1.to_vec()).await.unwrap();
    store.put(sha256(d2), d2.to_vec()).await.unwrap();

    let stats = store.stats().unwrap();
    assert_eq!(stats.count, 2);
    assert_eq!(stats.total_bytes, 10);
    assert_eq!(stats.pinned_count, 0);
    assert_eq!(stats.pinned_bytes, 0);

    // Pin one item and check stats
    store.pin(&h1).await.unwrap();
    let stats = store.stats().unwrap();
    assert_eq!(stats.pinned_count, 1);
    assert_eq!(stats.pinned_bytes, 5);
}

#[tokio::test]
async fn test_directory_structure() {
    let temp = TempDir::new().unwrap();
    let blobs_path = temp.path().join("blobs");
    let store = FsBlobStore::new(&blobs_path).unwrap();

    let data = b"test data";
    let hash = sha256(data);
    let hex = hex::encode(hash);

    store.put(hash, data.to_vec()).await.unwrap();

    // Verify the file exists at the correct path
    let prefix = &hex[..2];
    let subdir = &hex[2..4];
    let rest = &hex[4..];
    let expected_path = blobs_path.join(prefix).join(subdir).join(rest);

    assert!(
        expected_path.exists(),
        "Blob should be at {:?}",
        expected_path
    );
    assert_eq!(fs::read(&expected_path).unwrap(), data);
}

#[test]
fn test_blob_path_format() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path()).unwrap();

    // Hash: 0x00112233...
    let mut hash = [0u8; 32];
    hash[0] = 0x00;
    hash[1] = 0x11;
    hash[2] = 0x22;

    let path = store.blob_path(&hash);
    let components: Vec<_> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let len = components.len();
    assert!(len >= 3, "Path should have shard directories: {:?}", path);
    // Should have "00" as first-level directory prefix
    assert_eq!(
        components[len - 3],
        "00",
        "Path should contain 00 directory: {:?}",
        path
    );
    // Should also include a second shard level based on the next byte.
    assert_eq!(
        components[len - 2],
        "11",
        "Path should contain 11 directory: {:?}",
        path
    );
    // File name should be remaining 60 chars
    assert_eq!(components[len - 1].len(), 60);
}

#[tokio::test]
async fn test_legacy_single_level_layout_remains_readable() {
    let temp = TempDir::new().unwrap();
    let blobs_path = temp.path().join("blobs");
    let store = FsBlobStore::new(&blobs_path).unwrap();

    let data = b"legacy blob";
    let hash = sha256(data);
    let hex = hex::encode(hash);
    let legacy_path = blobs_path.join(&hex[..2]).join(&hex[2..]);
    fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    fs::write(&legacy_path, data).unwrap();

    assert!(store.has(&hash).await.unwrap());
    assert_eq!(store.get(&hash).await.unwrap(), Some(data.to_vec()));

    let listed = store.list().unwrap();
    assert_eq!(listed, vec![hash]);

    let stats = store.stats().unwrap();
    assert_eq!(stats.count, 1);
    assert_eq!(stats.total_bytes, data.len() as u64);

    assert!(!store.put(hash, data.to_vec()).await.unwrap());
    assert!(store.delete(&hash).await.unwrap());
    assert!(!legacy_path.exists());
}

#[tokio::test]
async fn test_empty_store_stats() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let stats = store.stats().unwrap();
    assert_eq!(stats.count, 0);
    assert_eq!(stats.total_bytes, 0);
}

#[tokio::test]
async fn test_empty_store_list() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let hashes = store.list().unwrap();
    assert!(hashes.is_empty());
}

#[tokio::test]
async fn test_pin_and_unpin() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let data = b"pin me";
    let hash = sha256(data);
    store.put(hash, data.to_vec()).await.unwrap();

    // Initially not pinned
    assert!(!store.is_pinned(&hash));
    assert_eq!(store.pin_count(&hash), 0);

    // Pin
    store.pin(&hash).await.unwrap();
    assert!(store.is_pinned(&hash));
    assert_eq!(store.pin_count(&hash), 1);

    // Unpin
    store.unpin(&hash).await.unwrap();
    assert!(!store.is_pinned(&hash));
    assert_eq!(store.pin_count(&hash), 0);
}

#[tokio::test]
async fn test_pin_ref_counting() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let data = b"multi pin";
    let hash = sha256(data);
    store.put(hash, data.to_vec()).await.unwrap();

    // Pin multiple times
    store.pin(&hash).await.unwrap();
    store.pin(&hash).await.unwrap();
    store.pin(&hash).await.unwrap();
    assert_eq!(store.pin_count(&hash), 3);

    // Unpin once
    store.unpin(&hash).await.unwrap();
    assert_eq!(store.pin_count(&hash), 2);
    assert!(store.is_pinned(&hash));

    // Unpin remaining
    store.unpin(&hash).await.unwrap();
    store.unpin(&hash).await.unwrap();
    assert_eq!(store.pin_count(&hash), 0);
}

#[tokio::test]
async fn test_pins_persist_across_reload() {
    let temp = TempDir::new().unwrap();
    let blobs_path = temp.path().join("blobs");

    let data = b"persist me";
    let hash = sha256(data);

    // Create store and pin
    {
        let store = FsBlobStore::new(&blobs_path).unwrap();
        store.put(hash, data.to_vec()).await.unwrap();
        store.pin(&hash).await.unwrap();
        store.pin(&hash).await.unwrap();
        assert_eq!(store.pin_count(&hash), 2);
    }

    // Reload store
    {
        let store = FsBlobStore::new(&blobs_path).unwrap();
        assert_eq!(store.pin_count(&hash), 2);
        assert!(store.is_pinned(&hash));
    }
}

#[tokio::test]
async fn test_max_bytes() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    assert!(store.max_bytes().is_none());

    store.set_max_bytes(1000);
    assert_eq!(store.max_bytes(), Some(1000));

    store.set_max_bytes(0);
    assert!(store.max_bytes().is_none());
}

#[tokio::test]
async fn test_with_max_bytes() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::with_max_bytes(temp.path().join("blobs"), 500).unwrap();
    assert_eq!(store.max_bytes(), Some(500));
}

#[tokio::test]
async fn test_eviction_respects_pins() {
    let temp = TempDir::new().unwrap();
    // 20 byte limit
    let store = FsBlobStore::with_max_bytes(temp.path().join("blobs"), 20).unwrap();

    // Add items (5 bytes each = 15 total)
    let d1 = b"aaaaa"; // oldest - will be pinned
    let d2 = b"bbbbb";
    let d3 = b"ccccc";
    let h1 = sha256(d1);
    let h2 = sha256(d2);
    let h3 = sha256(d3);

    store.put(h1, d1.to_vec()).await.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(10)); // Ensure different mtime
    store.put(h2, d2.to_vec()).await.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(10));
    store.put(h3, d3.to_vec()).await.unwrap();

    // Pin the oldest
    store.pin(&h1).await.unwrap();

    // Add more to exceed limit (15 + 5 = 20, at limit)
    let d4 = b"ddddd";
    let h4 = sha256(d4);
    std::thread::sleep(std::time::Duration::from_millis(10));
    store.put(h4, d4.to_vec()).await.unwrap();

    // Add one more to exceed (20 + 5 = 25 > 20)
    let d5 = b"eeeee";
    let h5 = sha256(d5);
    std::thread::sleep(std::time::Duration::from_millis(10));
    store.put(h5, d5.to_vec()).await.unwrap();

    // Evict
    let freed = store.evict_if_needed().await.unwrap();
    assert!(freed > 0, "Should have freed some bytes");

    // Pinned item should still exist
    assert!(store.has(&h1).await.unwrap(), "Pinned item should exist");
    // Oldest unpinned (h2) should be evicted
    assert!(
        !store.has(&h2).await.unwrap(),
        "Oldest unpinned should be evicted"
    );
    // Newest should exist
    assert!(store.has(&h5).await.unwrap(), "Newest should exist");
}

#[test]
fn test_eviction_keeps_blobs_the_caller_retains() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::with_max_bytes(temp.path().join("blobs"), 10).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let hashes: Vec<Hash> = [b"aaaaa", b"bbbbb", b"ccccc"]
        .iter()
        .enumerate()
        .map(|(age, data)| {
            let hash = sha256(*data);
            store.put_sync(hash, *data).unwrap();
            fs::File::options()
                .write(true)
                .open(store.blob_path(&hash))
                .unwrap()
                .set_modified(old + std::time::Duration::from_secs(age as u64))
                .unwrap();
            hash
        })
        .collect();

    let retained = [hashes[0]].into_iter().collect();
    assert_eq!(store.evict_if_needed_retaining(&retained).unwrap(), 10);
    assert!(store.exists(&hashes[0]), "retained although it is oldest");
    assert!(!store.exists(&hashes[1]));
    assert!(!store.exists(&hashes[2]));
    assert_eq!(
        store.pin_count(&hashes[0]),
        0,
        "retention lasts for one pass"
    );
}

#[tokio::test]
async fn test_no_eviction_when_under_limit() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::with_max_bytes(temp.path().join("blobs"), 1000).unwrap();

    let data = b"small";
    let hash = sha256(data);
    store.put(hash, data.to_vec()).await.unwrap();

    let freed = store.evict_if_needed().await.unwrap();
    assert_eq!(freed, 0);
    assert!(store.has(&hash).await.unwrap());
}

#[tokio::test]
async fn test_no_eviction_without_limit() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    for i in 0..10u8 {
        let data = vec![i; 100];
        let hash = sha256(&data);
        store.put(hash, data).await.unwrap();
    }

    let freed = store.evict_if_needed().await.unwrap();
    assert_eq!(freed, 0);
    assert_eq!(store.list().unwrap().len(), 10);
}

#[tokio::test]
async fn test_delete_removes_pin() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    let data = b"delete pinned";
    let hash = sha256(data);
    store.put(hash, data.to_vec()).await.unwrap();
    store.pin(&hash).await.unwrap();
    assert!(store.is_pinned(&hash));

    store.delete(&hash).await.unwrap();
    assert_eq!(store.pin_count(&hash), 0);
}

#[tokio::test]
async fn test_put_many_report_order_and_dedup() {
    let temp = TempDir::new().unwrap();
    let store = FsBlobStore::new(temp.path().join("blobs")).unwrap();

    // Seed one pre-existing blob before the batch.
    let preexisting = b"already stored".to_vec();
    let preexisting_hash = sha256(&preexisting);
    assert!(store.put_sync(preexisting_hash, &preexisting).unwrap());

    // Build a batch exceeding PARALLEL_PUT_THRESHOLD with duplicates and a pre-existing blob.
    let mut items = Vec::new();
    let mut expected_hashes = Vec::new();
    let mut expected_bytes = 0u64;
    for i in 0..80usize {
        let data = format!("batch-item-{i:04}-payload").into_bytes();
        let hash = sha256(&data);
        if i == 10 {
            items.push((preexisting_hash, preexisting.clone()));
        }
        items.push((hash, data.clone()));
        expected_hashes.push(hash);
        expected_bytes += data.len() as u64;
        if i % 7 == 0 {
            // Duplicate within the same batch must only be counted once at its first index.
            items.push((hash, data));
        }
    }

    let report = store.put_many_report_sync(&items).unwrap();
    assert_eq!(report.total, items.len());
    assert_eq!(report.inserted, 80);
    assert_eq!(report.inserted_bytes, expected_bytes);
    assert_eq!(report.inserted_hashes, expected_hashes);

    // Repeating via Store::put_many inserts zero new blobs.
    assert_eq!(store.put_many(items).await.unwrap(), 0);
}

#[tokio::test]
async fn test_has_many_and_get_many_order_duplicates_and_legacy() {
    let temp = TempDir::new().unwrap();
    let blobs_path = temp.path().join("blobs");
    let store = FsBlobStore::new(&blobs_path).unwrap();

    let mut primary_items = Vec::new();
    for i in 0..90usize {
        let data = format!("primary-blob-{i:04}").into_bytes();
        primary_items.push((sha256(&data), data));
    }
    assert_eq!(store.put_many_sync(&primary_items).unwrap(), 90);

    // Add a legacy single-level blob directly on disk.
    let legacy_data = b"legacy-batch-blob".to_vec();
    let legacy_hash = sha256(&legacy_data);
    let legacy_hex = hex::encode(legacy_hash);
    let legacy_path = blobs_path.join(&legacy_hex[..2]).join(&legacy_hex[2..]);
    fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    fs::write(&legacy_path, &legacy_data).unwrap();

    let missing_a = sha256(b"missing-a");
    let missing_b = sha256(b"missing-b");

    // Mix present, legacy, missing, and duplicate hashes in arbitrary order (> threshold).
    let mut query = Vec::new();
    let mut expected_has = Vec::new();
    let mut expected_get = Vec::new();

    for (i, (hash, data)) in primary_items.iter().enumerate() {
        query.push(*hash);
        expected_has.push(true);
        expected_get.push(Some(data.clone()));

        if i == 5 || i == 55 {
            query.push(legacy_hash);
            expected_has.push(true);
            expected_get.push(Some(legacy_data.clone()));
        }
        if i % 15 == 0 {
            query.push(missing_a);
            expected_has.push(false);
            expected_get.push(None);
        }
        if i % 20 == 0 {
            // Duplicate query for an earlier hash
            query.push(primary_items[0].0);
            expected_has.push(true);
            expected_get.push(Some(primary_items[0].1.clone()));
        }
    }
    query.push(missing_b);
    expected_has.push(false);
    expected_get.push(None);

    assert_eq!(store.has_many_sync(&query).unwrap(), expected_has);
    assert_eq!(
        store.has_committed_many(&query).await.unwrap(),
        expected_has
    );
    assert_eq!(store.get_many_sync(&query).unwrap(), expected_get);
}

#[tokio::test]
async fn test_delete_many_dedup_pins_and_unpinned_does_not_rewrite_pins() {
    let temp = TempDir::new().unwrap();
    let blobs_path = temp.path().join("blobs");
    let store = FsBlobStore::new(&blobs_path).unwrap();

    let mut items = Vec::new();
    for i in 0..80usize {
        let data = format!("del-item-{i:04}").into_bytes();
        items.push((sha256(&data), data));
    }
    store.put_many_sync(&items).unwrap();

    // Pin item 0 and item 1 so pins.json exists.
    store.pin(&items[0].0).await.unwrap();
    store.pin(&items[1].0).await.unwrap();
    let pins_path = blobs_path.join("pins.json");
    let before_pins = fs::read(&pins_path).unwrap();

    // Overwrite pins.json sentinel mtime isn't always needed; check content + ensure
    // deleting unpinned blobs leaves pins.json untouched by making a marker check.
    let unpinned_batch: Vec<Hash> = items[2..50].iter().map(|(h, _)| *h).collect();
    let mut dup_batch = unpinned_batch.clone();
    dup_batch.push(items[2].0); // duplicate in batch
    dup_batch.push(sha256(b"never-existed"));

    let deleted = store.delete_many(dup_batch).await.unwrap();
    assert_eq!(deleted, 48);
    assert_eq!(fs::read(&pins_path).unwrap(), before_pins);
    assert_eq!(store.pin_count(&items[0].0), 1);
    assert_eq!(store.pin_count(&items[1].0), 1);

    // Now delete pinned item 0 alongside remaining unpinned items.
    let mut batch_with_pin = vec![items[0].0];
    batch_with_pin.extend(items[50..80].iter().map(|(h, _)| *h));
    assert_eq!(store.delete_many_sync(&batch_with_pin).unwrap(), 31);
    assert_eq!(store.pin_count(&items[0].0), 0);
    assert_eq!(store.pin_count(&items[1].0), 1);

    // Reload and verify pin state persisted accurately.
    let reopened = FsBlobStore::new(&blobs_path).unwrap();
    assert_eq!(reopened.pin_count(&items[0].0), 0);
    assert_eq!(reopened.pin_count(&items[1].0), 1);
}

#[tokio::test]
async fn test_get_range_blob_size_and_many_last_accessed_at() {
    let temp = TempDir::new().unwrap();
    let blobs_path = temp.path().join("blobs");
    let store = FsBlobStore::new(&blobs_path).unwrap();

    let payload: Vec<u8> = (0..1024u32).map(|i| (i % 251) as u8).collect();
    let hash = sha256(&payload);
    store.put_sync(hash, &payload).unwrap();

    let empty_hash = sha256(b"");
    store.put_sync(empty_hash, b"").unwrap();

    let legacy_data = b"0123456789abcdef".to_vec();
    let legacy_hash = sha256(&legacy_data);
    let legacy_hex = hex::encode(legacy_hash);
    let legacy_path = blobs_path.join(&legacy_hex[..2]).join(&legacy_hex[2..]);
    fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    fs::write(&legacy_path, &legacy_data).unwrap();

    let missing = sha256(b"missing-range");

    assert_eq!(store.blob_size_sync(&hash).unwrap(), Some(1024));
    assert_eq!(store.blob_size_sync(&empty_hash).unwrap(), Some(0));
    assert_eq!(store.blob_size_sync(&legacy_hash).unwrap(), Some(16));
    assert_eq!(store.blob_size_sync(&missing).unwrap(), None);

    assert_eq!(
        store.get_range_sync(&hash, 0, 9).unwrap(),
        Some(payload[0..=9].to_vec())
    );
    assert_eq!(
        store.get_range_sync(&hash, 100, 199).unwrap(),
        Some(payload[100..=199].to_vec())
    );
    assert_eq!(
        store.get_range_sync(&hash, 1020, 5000).unwrap(),
        Some(payload[1020..1024].to_vec())
    );
    assert_eq!(
        store.get_range_sync(&hash, 1024, 2000).unwrap(),
        Some(Vec::new())
    );
    assert_eq!(
        store.get_range_sync(&hash, 50, 10).unwrap(),
        Some(Vec::new())
    );
    assert_eq!(
        store.get_range_sync(&empty_hash, 0, 10).unwrap(),
        Some(Vec::new())
    );
    assert_eq!(
        store.get_range_sync(&legacy_hash, 4, 9).unwrap(),
        Some(b"456789".to_vec())
    );
    assert_eq!(store.get_range_sync(&missing, 0, 10).unwrap(), None);

    // Exercise parallel many_last_accessed_at_sync (> threshold) preserving input order.
    let mut query = Vec::new();
    for i in 0..80usize {
        let data = format!("atime-{i:04}").into_bytes();
        let h = sha256(&data);
        store.put_sync(h, &data).unwrap();
        query.push(h);
        if i == 40 {
            query.push(missing);
        }
    }
    let times = store.many_last_accessed_at_sync(&query).unwrap();
    assert_eq!(times.len(), 80);
    let returned_hashes: Vec<Hash> = times.iter().map(|(h, _)| *h).collect();
    let expected_hashes: Vec<Hash> = query.into_iter().filter(|h| *h != missing).collect();
    assert_eq!(returned_hashes, expected_hashes);
}

#[tokio::test]
async fn test_put_recovers_after_external_shard_dir_removal() {
    let temp = TempDir::new().unwrap();
    let blobs_path = temp.path().join("blobs");
    let store = FsBlobStore::new(&blobs_path).unwrap();

    // Craft two distinct blobs that map to the same shard prefix (hash[0], hash[1]).
    let d1 = b"first blob in shard";
    let h1 = sha256(d1);
    store.put_sync(h1, d1).unwrap();
    let l2_dir = store.blob_path(&h1).parent().unwrap().to_path_buf();
    let l1_dir = l2_dir.parent().unwrap().to_path_buf();

    // Remove the blob and externally prune both l2 and l1 directories while the cache remembers them.
    assert!(store.delete_sync(&h1).unwrap());
    fs::remove_dir(&l2_dir).unwrap();
    fs::remove_dir(&l1_dir).unwrap();

    // Writing the same hash (or any hash in the same shard) must recover cleanly.
    assert!(store.put_sync(h1, d1).unwrap());
    assert_eq!(store.get_sync(&h1).unwrap(), Some(d1.to_vec()));
}

#[tokio::test]
async fn test_parallel_list_stats_and_eviction_with_legacy_and_junk_files() {
    let temp = TempDir::new().unwrap();
    let blobs_path = temp.path().join("blobs");
    let store = FsBlobStore::new(&blobs_path).unwrap();

    // Insert 64 older blobs (100 bytes each = 6400 bytes) across many shards.
    let mut old_hashes = Vec::new();
    for i in 0..64u8 {
        let data = vec![i; 100];
        let hash = sha256(&data);
        store.put_sync(hash, &data).unwrap();
        old_hashes.push(hash);
    }

    // Add a legacy blob (100 bytes) and pin it alongside 8 primary blobs.
    let legacy_data = vec![0xee; 100];
    let legacy_hash = sha256(&legacy_data);
    let legacy_hex = hex::encode(legacy_hash);
    let legacy_path = blobs_path.join(&legacy_hex[..2]).join(&legacy_hex[2..]);
    fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    fs::write(&legacy_path, &legacy_data).unwrap();

    store.pin(&legacy_hash).await.unwrap();
    for hash in &old_hashes[..8] {
        store.pin(hash).await.unwrap();
    }

    // Add junk non-blob files that must be ignored by list, stats, and eviction.
    fs::write(blobs_path.join("notes.txt"), b"ignore me").unwrap();
    fs::create_dir_all(blobs_path.join("nothex")).unwrap();
    fs::write(blobs_path.join("nothex").join("file"), b"ignore me too").unwrap();
    let first_shard = store
        .blob_path(&old_hashes[0])
        .parent()
        .unwrap()
        .to_path_buf();
    fs::write(first_shard.join("temp.123.tmp"), b"stale temp").unwrap();

    std::thread::sleep(std::time::Duration::from_millis(25));

    // Insert 64 newer blobs (100 bytes each = 6400 bytes).
    let mut new_hashes = Vec::new();
    for i in 64..128u8 {
        let data = vec![i; 100];
        let hash = sha256(&data);
        store.put_sync(hash, &data).unwrap();
        new_hashes.push(hash);
    }

    // Total blobs = 129 (12,900 bytes), pinned = 9 (900 bytes).
    let listed = store.list().unwrap();
    assert_eq!(listed.len(), 129);
    assert!(listed.contains(&legacy_hash));

    let stats = store.stats().unwrap();
    assert_eq!(stats.count, 129);
    assert_eq!(stats.total_bytes, 12_900);
    assert_eq!(stats.pinned_count, 9);
    assert_eq!(stats.pinned_bytes, 900);

    // Reopened store must see identical state and deduplicate existing puts.
    let reopened = FsBlobStore::new(&blobs_path).unwrap();
    assert!(!reopened.put_sync(old_hashes[0], &[0u8; 100]).unwrap());
    assert_eq!(reopened.stats().unwrap().count, 129);

    // Set max_bytes = 8000 -> target 7200 -> must free >= 5700 bytes (>= 57 blobs).
    reopened.set_max_bytes(8_000);
    let freed = reopened.evict_if_needed().await.unwrap();
    assert!(freed >= 5_700, "expected >= 5700 bytes freed, got {freed}");

    // All pinned blobs (including legacy) must survive.
    assert!(reopened.exists(&legacy_hash));
    for hash in &old_hashes[..8] {
        assert!(reopened.exists(hash));
    }

    let after = reopened.stats().unwrap();
    assert!(
        after.total_bytes <= 7_200,
        "got {} bytes",
        after.total_bytes
    );
}
