use super::*;
use hashtree_core::sha256;
use std::time::Instant;
use tempfile::TempDir;

fn make_blobs(count: usize, size: usize, salt: u64) -> (Vec<(Hash, Vec<u8>)>, Vec<Hash>) {
    let mut items = Vec::with_capacity(count);
    let mut hashes = Vec::with_capacity(count);
    for i in 0..count {
        let mut buf = vec![0u8; size];
        let v = (i as u64).wrapping_add(salt.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        buf[..8].copy_from_slice(&v.to_le_bytes());
        let tail = v ^ 0x5a5a_5a5a_a5a5_a5a5;
        buf[size - 8..].copy_from_slice(&tail.to_le_bytes());
        let hash = sha256(&buf);
        hashes.push(hash);
        items.push((hash, buf));
    }
    (items, hashes)
}

#[tokio::test]
#[ignore = "benchmark for FsBlobStore operations"]
async fn measure_fs_blob_store_operations() {
    const COUNT: usize = 4096;
    const BLOB_SIZE: usize = 16 * 1024;
    const SMALL_SIZE: usize = 512;
    const RANGE_BLOB_COUNT: usize = 256;
    const RANGE_BLOB_SIZE: usize = 64 * 1024;
    const RANGE_READS: usize = 4096;

    let (items_16k, hashes_16k) = make_blobs(COUNT, BLOB_SIZE, 1);
    let (_, missing_hashes) = make_blobs(COUNT, 64, 99);
    let (items_small, _) = make_blobs(COUNT, SMALL_SIZE, 2);
    let (items_range, range_hashes) = make_blobs(RANGE_BLOB_COUNT, RANGE_BLOB_SIZE, 3);

    // 1. Sequential put_sync (4096 x 16 KiB = 64 MiB)
    let dir_main = TempDir::new().expect("tempdir");
    let store = FsBlobStore::new(dir_main.path().join("blobs")).expect("create store");
    let t = Instant::now();
    let mut inserted = 0usize;
    for (hash, data) in &items_16k {
        if store.put_sync(*hash, data).expect("put_sync") {
            inserted += 1;
        }
    }
    let put_sync_16k_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(inserted, COUNT);

    // 2. Duplicate put_sync (4096 duplicates)
    let t = Instant::now();
    let mut dup_inserted = 0usize;
    for (hash, data) in &items_16k {
        if store.put_sync(*hash, data).expect("dup put_sync") {
            dup_inserted += 1;
        }
    }
    let put_dup_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(dup_inserted, 0);

    // 3. Sequential put_sync small blobs (4096 x 512 B)
    let dir_small = TempDir::new().expect("tempdir");
    let small_store = FsBlobStore::new(dir_small.path().join("blobs")).expect("small store");
    let t = Instant::now();
    for (hash, data) in &items_small {
        assert!(small_store.put_sync(*hash, data).expect("put_sync small"));
    }
    let put_sync_small_ms = t.elapsed().as_secs_f64() * 1000.0;
    drop(small_store);
    drop(dir_small);

    // 4. Batch Store::put_many (4096 x 16 KiB = 64 MiB)
    let dir_batch = TempDir::new().expect("tempdir");
    let batch_store = FsBlobStore::new(dir_batch.path().join("blobs")).expect("batch store");
    let batch_items = items_16k.clone();
    let t = Instant::now();
    let batch_inserted = batch_store.put_many(batch_items).await.expect("put_many");
    let put_many_16k_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(batch_inserted, COUNT);

    // 5. exists (hits & misses)
    let t = Instant::now();
    let mut hits = 0usize;
    for hash in &hashes_16k {
        if store.exists(hash) {
            hits += 1;
        }
    }
    let exists_hit_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(hits, COUNT);

    let t = Instant::now();
    let mut misses = 0usize;
    for hash in &missing_hashes {
        if !store.exists(hash) {
            misses += 1;
        }
    }
    let exists_miss_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(misses, COUNT);

    let t = Instant::now();
    let batch_hits = store.has_many_sync(&hashes_16k).expect("has_many hit");
    let has_many_hit_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(batch_hits.iter().filter(|&&b| b).count(), COUNT);

    let t = Instant::now();
    let batch_misses = store.has_many_sync(&missing_hashes).expect("has_many miss");
    let has_many_miss_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(batch_misses.iter().filter(|&&b| !b).count(), COUNT);

    // 6. get_sync (hits & misses)
    let t = Instant::now();
    let mut total_read = 0usize;
    for hash in &hashes_16k {
        total_read += store
            .get_sync(hash)
            .expect("get_sync")
            .expect("present")
            .len();
    }
    let get_sync_hit_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(total_read, COUNT * BLOB_SIZE);

    let t = Instant::now();
    let mut get_misses = 0usize;
    for hash in &missing_hashes {
        if store.get_sync(hash).expect("get_sync miss").is_none() {
            get_misses += 1;
        }
    }
    let get_sync_miss_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(get_misses, COUNT);

    let t = Instant::now();
    let batch_reads = store.get_many_sync(&hashes_16k).expect("get_many hit");
    let get_many_hit_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        batch_reads
            .iter()
            .map(|v| v.as_ref().expect("present").len())
            .sum::<usize>(),
        COUNT * BLOB_SIZE
    );

    // 7. blob_size_sync (hits & misses)
    let t = Instant::now();
    let mut size_sum = 0u64;
    for hash in &hashes_16k {
        size_sum += store
            .blob_size_sync(hash)
            .expect("blob_size")
            .expect("present");
    }
    let blob_size_hit_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(size_sum, (COUNT * BLOB_SIZE) as u64);

    let t = Instant::now();
    let mut size_misses = 0usize;
    for hash in &missing_hashes {
        if store
            .blob_size_sync(hash)
            .expect("blob_size miss")
            .is_none()
        {
            size_misses += 1;
        }
    }
    let blob_size_miss_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(size_misses, COUNT);

    // 8. get_range_sync (4096 x 4 KiB reads from 256 x 64 KiB blobs)
    let dir_range = TempDir::new().expect("tempdir");
    let range_store = FsBlobStore::new(dir_range.path().join("blobs")).expect("range store");
    for (hash, data) in &items_range {
        range_store.put_sync(*hash, data).expect("put range blob");
    }
    let t = Instant::now();
    let mut range_bytes = 0usize;
    for i in 0..RANGE_READS {
        let hash = &range_hashes[i % RANGE_BLOB_COUNT];
        let start = ((i % 15) * 4096) as u64;
        let slice = range_store
            .get_range_sync(hash, start, start + 4095)
            .expect("get_range")
            .expect("present");
        range_bytes += slice.len();
    }
    let get_range_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(range_bytes, RANGE_READS * 4096);
    drop(range_store);
    drop(dir_range);

    // 9. Pin 100 blobs, measure pin_count (40,960 calls), list(), stats()
    for hash in &hashes_16k[..100] {
        store.pin(hash).await.expect("pin");
    }

    let t = Instant::now();
    let mut pin_sum = 0u64;
    for _ in 0..10 {
        for hash in &hashes_16k {
            pin_sum += store.pin_count(hash) as u64;
        }
    }
    let pin_count_40960_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(pin_sum, 1000);

    let t = Instant::now();
    let listed = store.list().expect("list");
    let list_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(listed.len(), COUNT);

    let t = Instant::now();
    let stats = store.stats().expect("stats");
    let stats_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(stats.count, COUNT);
    assert_eq!(stats.total_bytes, (COUNT * BLOB_SIZE) as u64);
    assert_eq!(stats.pinned_count, 100);
    assert_eq!(stats.pinned_bytes, (100 * BLOB_SIZE) as u64);

    // 10. evict_if_needed when under limit
    store.set_max_bytes(stats.total_bytes + 1024);
    let t = Instant::now();
    let freed_under = store.evict_if_needed().await.expect("evict under");
    let evict_under_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(freed_under, 0);

    // 11. evict_if_needed when over limit (evict ~half the store = ~32 MiB)
    // max_bytes set so target (90% of max) is ~half of total_bytes
    let max_for_half = (stats.total_bytes / 2) * 10 / 9;
    store.set_max_bytes(max_for_half);
    let t = Instant::now();
    let freed_over = store.evict_if_needed().await.expect("evict over");
    let evict_over_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert!(freed_over >= stats.total_bytes - (max_for_half * 9 / 10));
    // All 100 pinned items must remain
    for hash in &hashes_16k[..100] {
        assert!(store.exists(hash), "pinned blob must survive eviction");
    }

    // 12. Sequential Store::delete (1024 unpinned blobs while 100 other blobs are pinned)
    for hash in &hashes_16k[..100] {
        batch_store.pin(hash).await.expect("pin batch_store");
    }
    let t = Instant::now();
    let mut seq_deleted = 0usize;
    for hash in &hashes_16k[100..1124] {
        if batch_store.delete(hash).await.expect("delete") {
            seq_deleted += 1;
        }
    }
    let delete_seq_1024_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(seq_deleted, 1024);

    // 13. Batch Store::delete_many (2048 unpinned blobs)
    let to_delete = hashes_16k[1124..3172].to_vec();
    let t = Instant::now();
    let batch_deleted = batch_store
        .delete_many(to_delete)
        .await
        .expect("delete_many");
    let delete_many_2048_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(batch_deleted, 2048);

    println!(
        "FS_BENCH \
         put_sync_16k_ms={put_sync_16k_ms:.2} \
         put_dup_ms={put_dup_ms:.2} \
         put_sync_small_ms={put_sync_small_ms:.2} \
         put_many_16k_ms={put_many_16k_ms:.2} \
         exists_hit_ms={exists_hit_ms:.2} \
         exists_miss_ms={exists_miss_ms:.2} \
         has_many_hit_ms={has_many_hit_ms:.2} \
         has_many_miss_ms={has_many_miss_ms:.2} \
         get_sync_hit_ms={get_sync_hit_ms:.2} \
         get_sync_miss_ms={get_sync_miss_ms:.2} \
         get_many_hit_ms={get_many_hit_ms:.2} \
         blob_size_hit_ms={blob_size_hit_ms:.2} \
         blob_size_miss_ms={blob_size_miss_ms:.2} \
         get_range_ms={get_range_ms:.2} \
         pin_count_40960_ms={pin_count_40960_ms:.2} \
         list_ms={list_ms:.2} \
         stats_ms={stats_ms:.2} \
         evict_under_ms={evict_under_ms:.2} \
         evict_over_ms={evict_over_ms:.2} \
         delete_seq_1024_ms={delete_seq_1024_ms:.2} \
         delete_many_2048_ms={delete_many_2048_ms:.2}"
    );
}
