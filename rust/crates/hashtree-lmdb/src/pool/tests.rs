use super::*;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use tempfile::TempDir;
#[cfg(target_os = "linux")]
use {
    crate::{StoreTotals, STORE_TOTALS_KEY},
    heed::{PinnedLmdbFileIdentity, PinnedLmdbIdentity},
    std::fs::File,
    std::os::fd::AsRawFd,
    std::os::unix::fs::MetadataExt,
};

const HELPER_MODE: &str = "HASHTREE_POOL_HELPER_MODE";
const HELPER_CATALOG: &str = "HASHTREE_POOL_HELPER_CATALOG";
const HELPER_READY: &str = "HASHTREE_POOL_HELPER_READY";
const HELPER_HASH: &str = "HASHTREE_POOL_HELPER_HASH";
const HELPER_SOURCE: &str = "HASHTREE_POOL_HELPER_SOURCE";
const HELPER_TARGET: &str = "HASHTREE_POOL_HELPER_TARGET";
const PENDING_DATA: &[u8] = b"pool pending crash recovery bytes";

#[cfg(target_os = "linux")]
fn test_lmdb_identity(path: &Path) -> PinnedLmdbIdentity {
    let data = fs::metadata(path.join("data.mdb")).expect("data metadata");
    let lock = fs::metadata(path.join("lock.mdb")).expect("lock metadata");
    PinnedLmdbIdentity {
        data: PinnedLmdbFileIdentity {
            device: data.dev(),
            inode: data.ino(),
        },
        lock: PinnedLmdbFileIdentity {
            device: lock.dev(),
            inode: lock.ino(),
        },
    }
}

#[cfg(target_os = "linux")]
fn generated_controlled_config(
    pool: &PoolStore,
    catalog: &Path,
    members: &[(PoolMemberId, PathBuf)],
) -> (PathBuf, PoolStoreConfig, Vec<File>) {
    let manifest_sha256 = pool
        .read_manifest_with_identity()
        .expect("read generated controlled manifest")
        .1;
    let mut retained = Vec::with_capacity(members.len() + 1);
    let catalog_file = File::open(catalog).expect("pin generated controlled catalog");
    let catalog_runtime = PathBuf::from(format!("/proc/self/fd/{}", catalog_file.as_raw_fd()));
    retained.push(catalog_file);
    let mut config = PoolStoreConfig::default();
    config.temperature.enabled = false;
    config.catalog_lmdb_identity = Some(test_lmdb_identity(catalog));
    config.expected_manifest_sha256 = Some(manifest_sha256);
    for (id, path) in members {
        let directory = File::open(path).expect("pin generated controlled member");
        let runtime_path = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        config.member_runtime_paths.push(PoolMemberRuntimePaths {
            id: *id,
            configured_path: path.clone(),
            runtime_path,
            configured_external_path: None,
            runtime_external_path: None,
            lmdb_identity: test_lmdb_identity(path),
        });
        retained.push(directory);
    }
    (catalog_runtime, config, retained)
}

#[derive(serde::Serialize)]
struct LegacyPoolMemberConfig {
    path: PathBuf,
    capacity_bytes: u64,
    map_size_bytes: u64,
    external_blob_dir: Option<PathBuf>,
    external_blob_min_bytes: Option<u64>,
    external_blob_sync: bool,
    external_pack_target_bytes: Option<u64>,
    max_read_concurrency: u32,
    max_write_concurrency: u32,
}

#[derive(serde::Serialize)]
struct LegacyMemberRecord {
    id: PoolMemberId,
    state: PoolMemberState,
    config: LegacyPoolMemberConfig,
}

#[derive(serde::Serialize)]
struct LegacyPoolManifest {
    version: u32,
    generation: u64,
    members: Vec<LegacyMemberRecord>,
}

#[test]
fn manifests_without_temperature_watermarks_use_safe_defaults() {
    let legacy = LegacyPoolManifest {
        version: 1,
        generation: 7,
        members: vec![LegacyMemberRecord {
            id: PoolMemberId([7; 16]),
            state: PoolMemberState::Active,
            config: LegacyPoolMemberConfig {
                path: PathBuf::from("member"),
                capacity_bytes: 1_000,
                map_size_bytes: MIN_MEMBER_MAP_SIZE_BYTES,
                external_blob_dir: None,
                external_blob_min_bytes: None,
                external_blob_sync: true,
                external_pack_target_bytes: None,
                max_read_concurrency: 8,
                max_write_concurrency: 4,
            },
        }],
    };
    let bytes = rmp_serde::to_vec_named(&legacy).expect("encode legacy manifest");
    let decoded = decode_manifest(&bytes).expect("decode legacy manifest");
    assert_eq!(decoded.generation, 7);
    assert_eq!(
        decoded.members[0].config.temperature_low_watermark_percent,
        70
    );
    assert_eq!(
        decoded.members[0].config.temperature_high_watermark_percent,
        85
    );
}

#[test]
fn ordinary_reopen_grows_catalog_to_page_aligned_explicit_size() {
    let temp = TempDir::new().expect("create generated catalog resize root");
    let catalog = temp.path().join("catalog");
    let mut initial = PoolStoreConfig::default();
    initial.catalog_map_size_bytes = MIN_MEMBER_MAP_SIZE_BYTES;
    initial.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, initial).expect("create generated catalog");
    drop(pool);

    let page_size = (page_size::get() as u64).max(4_096);
    let requested = MIN_MEMBER_MAP_SIZE_BYTES
        .checked_mul(2)
        .expect("generated requested map size")
        .checked_add(1)
        .expect("generated unaligned map size");
    let expected = requested + (page_size - requested % page_size);
    let mut resized = PoolStoreConfig::default();
    resized.catalog_map_size_bytes = requested;
    resized.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, resized).expect("grow generated catalog");

    assert_eq!(pool.catalog_map_size_bytes(), expected);
    assert_eq!(pool.catalog_map_size_bytes() % page_size, 0);
    drop(pool);

    let mut ordinary = PoolStoreConfig::default();
    ordinary.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, ordinary).expect("reopen grown generated catalog");
    assert_eq!(
        pool.catalog_map_size_bytes(),
        super::model::DEFAULT_CATALOG_MAP_SIZE_BYTES
    );
}

#[test]
fn drop_closes_pool_catalog_and_member_environments() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let member = temp.path().join("member");
    let pool = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("open pool");
    pool.add_member(PoolMemberConfig::new(member.clone(), 1024 * 1024))
        .expect("add member");
    let data = b"close pool environments";
    pool.put_sync(sha256(data), data).expect("write blob");
    let canonical_catalog = fs::canonicalize(&catalog).expect("canonical catalog");
    let canonical_member = fs::canonicalize(&member).expect("canonical member");

    drop(pool);

    assert!(
        heed::env_closing_event(canonical_catalog).is_none(),
        "pool catalog must close"
    );
    assert!(
        heed::env_closing_event(canonical_member).is_none(),
        "pool member must close"
    );
}

#[test]
#[ignore = "subprocess entry point for pool crash recovery tests"]
fn pool_pending_helper() {
    let Ok(mode) = std::env::var(HELPER_MODE) else {
        return;
    };
    let catalog = PathBuf::from(std::env::var_os(HELPER_CATALOG).expect("catalog path"));
    let ready = PathBuf::from(std::env::var_os(HELPER_READY).expect("ready path"));
    let hash = hashtree_core::from_hex(&std::env::var(HELPER_HASH).expect("hash hex"))
        .expect("32-byte hash");
    let pool = PoolStore::open(catalog, PoolStoreConfig::default()).expect("open pool");
    if mode == "cleanup" {
        let source = std::env::var(HELPER_SOURCE)
            .expect("source id")
            .parse()
            .expect("valid source id");
        let target = std::env::var(HELPER_TARGET)
            .expect("target id")
            .parse()
            .expect("valid target id");
        let expected = pool
            .read_location(&hash)
            .expect("source location")
            .expect("present source location");
        let moving = LocationRecord::Moving {
            source,
            target,
            size: PENDING_DATA.len() as u64,
        };
        assert!(pool
            .begin_move_record(hash, expected, moving)
            .expect("begin cleanup test move"));
        let target_store = pool.get_member(target).expect("open move target");
        pool.write_verified_member(target, &target_store, hash, PENDING_DATA)
            .expect("write move target");
        pool.finish_move_record(hash, source, target, PENDING_DATA.len() as u64)
            .expect("commit target and cleanup ownership");
        fs::write(ready, b"ready").expect("write ready marker");
        loop {
            thread::sleep(Duration::from_secs(1));
        }
    }
    let target = pool
        .choose_write_member(PENDING_DATA.len() as u64, None)
        .expect("choose member");
    let pending = LocationRecord::Pending {
        member: target,
        size: PENDING_DATA.len() as u64,
    };
    pool.reserve_if_absent(hash, pending)
        .expect("reserve pending location");
    if mode == "written" {
        let store = pool.get_member(target).expect("open target");
        pool.write_verified_member(target, &store, hash, PENDING_DATA)
            .expect("write pending member data");
    }
    fs::write(ready, b"ready").expect("write ready marker");
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(unix)]
#[test]
fn process_death_before_or_after_member_write_recovers_pending_location() {
    for mode in ["reserved", "written"] {
        let temp = TempDir::new().expect("temp dir");
        let catalog = temp.path().join("catalog");
        let pool = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("open pool");
        pool.add_member(PoolMemberConfig::new(
            temp.path().join("member"),
            1024 * 1024,
        ))
        .expect("add member");
        drop(pool);

        let ready = temp.path().join("ready");
        let hash = sha256(PENDING_DATA);
        let mut child = spawn_pending_helper(mode, &catalog, &ready, hash);
        wait_for_file(&ready, &mut child);
        child.kill().expect("kill pending helper");
        let output = child.wait_with_output().expect("reap pending helper");
        assert!(!output.status.success(), "helper must be killed");

        let recovered = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("reopen pool");
        let inserted = recovered
            .put_sync(hash, PENDING_DATA)
            .expect("recover pending put");
        assert_eq!(inserted, mode == "reserved");
        assert_eq!(
            recovered.get_sync(&hash).expect("read recovered blob"),
            Some(PENDING_DATA.to_vec())
        );
        assert!(matches!(
            recovered.read_location(&hash).expect("location"),
            Some(LocationRecord::Stored { .. })
        ));
    }
}

#[cfg(unix)]
#[test]
fn process_death_after_target_commit_preserves_cleanup_ownership_index() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let mut config = PoolStoreConfig::default();
    config.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, config.clone()).expect("open pool");
    let source = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("source"),
            1024 * 1024,
        ))
        .expect("source");
    let hash = sha256(PENDING_DATA);
    pool.put_sync(hash, PENDING_DATA).expect("seed source");
    let target = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("target"),
            1024 * 1024,
        ))
        .expect("target");
    pool.begin_drain(source).expect("begin drain");
    drop(pool);

    let ready = temp.path().join("cleanup-ready");
    let mut child = spawn_cleanup_helper(&catalog, &ready, hash, source, target);
    wait_for_file(&ready, &mut child);
    child.kill().expect("kill cleanup helper");
    let output = child.wait_with_output().expect("reap cleanup helper");
    assert!(!output.status.success(), "helper must be killed");

    let recovered = PoolStore::open(&catalog, config).expect("reopen pool");
    assert!(
        recovered.remove_member(source).is_err(),
        "cross-process cleanup ownership must block removal"
    );
    let report = recovered.maintain(1).expect("resume source cleanup");
    assert!(report.failed.is_empty(), "{report:?}");
    recovered
        .remove_member(source)
        .expect("remove after resumed cleanup");
    assert_eq!(
        recovered.get_sync(&hash).expect("read moved blob"),
        Some(PENDING_DATA.to_vec())
    );
}

#[test]
fn committed_candidate_lookup_skips_stored_but_retries_pending_locations() {
    let temp = TempDir::new().expect("temp dir");
    let pool = PoolStore::open(temp.path().join("catalog"), PoolStoreConfig::default())
        .expect("open pool");
    pool.add_member(PoolMemberConfig::new(
        temp.path().join("member"),
        1024 * 1024,
    ))
    .expect("add member");

    let stored_data = b"committed migration target";
    let stored = sha256(stored_data);
    pool.put_sync(stored, stored_data)
        .expect("store committed blob");

    let pending = sha256(PENDING_DATA);
    let target = pool
        .choose_write_member(PENDING_DATA.len() as u64, None)
        .expect("choose pending member");
    pool.reserve_if_absent(
        pending,
        LocationRecord::Pending {
            member: target,
            size: PENDING_DATA.len() as u64,
        },
    )
    .expect("reserve pending location");

    let missing = sha256(b"missing migration target");
    let mut hashes = vec![stored, pending, missing];
    hashes.sort_unstable();
    let committed = pool
        .committed_hashes_in_sorted_candidates(&hashes)
        .expect("lookup committed candidates");
    let status = hashes
        .into_iter()
        .zip(committed)
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(status.get(&stored), Some(&true));
    assert_eq!(status.get(&pending), Some(&false));
    assert_eq!(status.get(&missing), Some(&false));
}

#[test]
fn empty_draining_member_removal_uses_an_exact_index_probe() {
    let temp = TempDir::new().expect("temp dir");
    let pool = PoolStore::open(temp.path().join("catalog"), PoolStoreConfig::default())
        .expect("open pool");
    let source = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("source"),
            1024 * 1024,
        ))
        .expect("source");
    pool.add_member(PoolMemberConfig::new(
        temp.path().join("target"),
        1024 * 1024,
    ))
    .expect("target");
    pool.begin_drain(source).expect("begin drain");

    pool.remove_member(source).expect("remove empty member");
    assert!(pool.member(source).is_err());
}

#[test]
fn indexed_member_emptiness_rejects_pending_stored_and_moving_locations() {
    for state in ["pending", "stored", "moving"] {
        let temp = TempDir::new().expect("temp dir");
        let pool = PoolStore::open(temp.path().join("catalog"), PoolStoreConfig::default())
            .expect("open pool");
        let source = pool
            .add_member(PoolMemberConfig::new(
                temp.path().join("source"),
                1024 * 1024,
            ))
            .expect("source");
        let target = pool
            .add_member(PoolMemberConfig::new(
                temp.path().join("target"),
                1024 * 1024,
            ))
            .expect("target");
        pool.begin_drain(source).expect("begin drain");
        let hash = sha256(state.as_bytes());
        let location = match state {
            "pending" => LocationRecord::Pending {
                member: source,
                size: 1,
            },
            "stored" => LocationRecord::Stored {
                member: source,
                size: 1,
            },
            "moving" => LocationRecord::Moving {
                source,
                target,
                size: 1,
            },
            _ => unreachable!(),
        };
        let mut wtxn = pool.env.write_txn().expect("catalog write txn");
        pool.set_location_txn(&mut wtxn, hash, Some(location))
            .expect("install location");
        wtxn.commit().expect("commit location");

        let error = pool
            .remove_member(source)
            .expect_err("located member must not be removed");
        assert!(error.to_string().contains("still owns"), "{state}: {error}");
        assert_eq!(
            pool.read_location(&hash).expect("location after rejection"),
            Some(location)
        );
    }
}

#[test]
fn member_location_probe_respects_full_uuid_prefix_boundaries() {
    let temp = TempDir::new().expect("temp dir");
    let pool = PoolStore::open(temp.path().join("catalog"), PoolStoreConfig::default())
        .expect("open pool");
    let mut wanted_bytes = [0x40; 16];
    wanted_bytes[15] = 0x80;
    let wanted = PoolMemberId(wanted_bytes);
    let mut lower_bytes = wanted_bytes;
    lower_bytes[15] -= 1;
    let lower = PoolMemberId(lower_bytes);
    let mut upper_bytes = wanted_bytes;
    upper_bytes[15] += 1;
    let upper = PoolMemberId(upper_bytes);
    let hash = sha256(b"member prefix boundary");

    let mut wtxn = pool.env.write_txn().expect("catalog write txn");
    pool.by_member
        .put(&mut wtxn, &member_hash_key(lower, hash), &())
        .expect("lower index key");
    pool.by_member
        .put(&mut wtxn, &member_hash_key(upper, hash), &())
        .expect("upper index key");
    assert!(
        !pool
            .member_has_locations_txn(&wtxn, wanted)
            .expect("probe empty exact prefix"),
        "adjacent UUID prefixes must not alias"
    );
    pool.by_member
        .put(&mut wtxn, &member_hash_key(wanted, hash), &())
        .expect("wanted index key");
    assert!(pool
        .member_has_locations_txn(&wtxn, wanted)
        .expect("probe occupied exact prefix"));
    wtxn.commit().expect("commit boundary keys");
}

#[test]
fn pending_cleanup_ownership_rebuilds_after_crash_and_clears_before_removal() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let mut config = PoolStoreConfig::default();
    config.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, config.clone()).expect("open pool");
    let source = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("source"),
            1024 * 1024,
        ))
        .expect("source");
    let target = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("target"),
            1024 * 1024,
        ))
        .expect("target");
    pool.begin_drain(source).expect("begin drain");
    let hash = sha256(b"pending source cleanup");
    let moving = LocationRecord::Moving {
        source,
        target,
        size: 1,
    };
    let mut wtxn = pool.env.write_txn().expect("catalog write txn");
    pool.set_location_txn(&mut wtxn, hash, Some(moving))
        .expect("install moving location");
    wtxn.commit().expect("commit moving location");
    pool.finish_move_records(&[(hash, source, target, 1)])
        .expect("finish move and retain cleanup ownership");
    assert!(matches!(
        pool.read_location(&hash).expect("stored target location"),
        Some(LocationRecord::Stored { member, size: 1 }) if member == target
    ));
    let rtxn = pool.env.read_txn().expect("catalog read txn");
    assert!(pool
        .member_has_locations_txn(&rtxn, source)
        .expect("cleanup ownership prefix"));
    drop(rtxn);

    // Simulate a cleanup record committed by the pre-index format, then crash.
    let mut wtxn = pool.env.write_txn().expect("legacy cleanup write txn");
    pool.by_member
        .delete(&mut wtxn, &member_hash_key(source, hash))
        .expect("remove cleanup ownership index");
    wtxn.commit().expect("commit legacy cleanup state");
    drop(pool);

    let reopened = PoolStore::open(&catalog, config).expect("reopen after cleanup crash");
    let error = reopened
        .remove_member(source)
        .expect_err("cleanup source must remain configured");
    assert!(error.to_string().contains("still owns"));
    reopened
        .clear_move_cleanup_records(&[(hash, source, target, 1)])
        .expect("clear source cleanup");
    let rtxn = reopened.env.read_txn().expect("catalog read txn");
    assert!(!reopened
        .member_has_locations_txn(&rtxn, source)
        .expect("cleared cleanup ownership prefix"));
    drop(rtxn);
    reopened
        .remove_member(source)
        .expect("remove after cleanup ownership clears");
}

#[test]
fn sampled_reads_stay_in_memory_until_one_bounded_flush() {
    let temp = TempDir::new().expect("temp dir");
    let mut config = PoolStoreConfig::default();
    config.temperature.read_sample_rate = 4;
    config.temperature.access_flush_batch = 2;
    config.temperature.candidate_capacity = 4;
    let pool = PoolStore::open(temp.path().join("catalog"), config).expect("open pool");
    pool.add_member(PoolMemberConfig::new(
        temp.path().join("member"),
        1024 * 1024,
    ))
    .expect("add member");
    let data = b"sampled temperature access";
    let hash = sha256(data);
    pool.put_sync(hash, data).expect("put");
    pool.touch_accessed_sync(&hash, 42)
        .expect("seed access time");

    for _ in 0..3 {
        assert_eq!(pool.get_sync(&hash).expect("get"), Some(data.to_vec()));
    }
    assert_eq!(pool.last_accessed_at_sync(&hash).expect("access"), Some(42));
    assert_eq!(
        pool.temperature.lock().expect("temperature").samples.len(),
        0
    );

    assert_eq!(
        pool.get_sync(&hash).expect("sampled get"),
        Some(data.to_vec())
    );
    assert_eq!(pool.last_accessed_at_sync(&hash).expect("access"), Some(42));
    assert_eq!(
        pool.temperature.lock().expect("temperature").samples.len(),
        1
    );
    let flushed = pool
        .flush_sampled_accesses(unix_timestamp_now())
        .expect("flush samples");
    assert_eq!(flushed.len(), 1);
    assert_ne!(pool.last_accessed_at_sync(&hash).expect("access"), Some(42));
}

#[test]
fn incremental_temperature_cursor_is_bounded_and_persists_across_reopen() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let mut config = PoolStoreConfig::default();
    config.temperature.scan_items_per_cycle = 2;
    let pool = PoolStore::open(&catalog, config.clone()).expect("open pool");
    pool.add_member(PoolMemberConfig::new(
        temp.path().join("member"),
        1024 * 1024,
    ))
    .expect("add member");
    for value in 0..5u8 {
        let data = vec![value; 32];
        pool.put_sync(sha256(&data), &data).expect("put");
    }

    let first = pool
        .scan_temperature_candidates(unix_timestamp_now())
        .expect("first scan");
    let second = pool
        .scan_temperature_candidates(unix_timestamp_now())
        .expect("second scan");
    assert_eq!(first.len(), 2);
    assert_eq!(second.len(), 2);
    assert!(first
        .iter()
        .all(|candidate| second.iter().all(|other| candidate.hash != other.hash)));
    drop(pool);

    let reopened = PoolStore::open(&catalog, config).expect("reopen pool");
    let third = reopened
        .scan_temperature_candidates(unix_timestamp_now())
        .expect("resumed scan");
    assert_eq!(third.len(), 2);
    assert!(third.iter().any(|candidate| {
        first
            .iter()
            .chain(&second)
            .all(|other| candidate.hash != other.hash)
    }));
}

#[test]
fn writable_physical_stats_sum_real_member_totals_without_catalog_enumeration() {
    let temp = TempDir::new().expect("temp dir");
    let pool = PoolStore::open(temp.path().join("catalog"), PoolStoreConfig::default())
        .expect("open pool");
    let first = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("first"),
            1024 * 1024,
        ))
        .expect("add first member");
    let second = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("second"),
            1024 * 1024,
        ))
        .expect("add second member");

    let data = b"physical pool accounting";
    let hash = sha256(data);
    pool.put_sync(hash, data).expect("write catalog-owned blob");
    let duplicate_member = if pool.blob_location(&hash).expect("location") == Some(first) {
        second
    } else {
        first
    };
    pool.get_member(duplicate_member)
        .expect("open duplicate member")
        .put_sync(hash, data)
        .expect("write real duplicate");

    let logical = pool.stats().expect("logical stats");
    assert_eq!(logical.count, 1);
    assert_eq!(logical.bytes, data.len() as u64);

    let physical = pool
        .writable_physical_stats()
        .expect("physical member stats");
    assert_eq!(physical.count, 2);
    assert_eq!(physical.bytes, (data.len() * 2) as u64);
}

#[test]
fn writable_physical_stats_fail_closed_when_a_member_is_unavailable() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let member = temp.path().join("member");
    let pool = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("open pool");
    pool.add_member(PoolMemberConfig::new(member.clone(), 1024 * 1024))
        .expect("add member");
    drop(pool);

    fs::rename(&member, temp.path().join("member-offline")).expect("take member offline");
    let reopened = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("reopen catalog");
    let error = reopened
        .writable_physical_stats()
        .expect_err("quota accounting must fail closed");
    assert!(
        error.to_string().contains("unavailable"),
        "unexpected error: {error}"
    );
}

#[test]
fn temperature_lease_has_exact_multiprocess_ownership_and_expiry() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let first = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("first pool");
    let second = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("second pool");
    assert!(first
        .try_acquire_temperature_lease(100)
        .expect("first lease"));
    assert!(!second
        .try_acquire_temperature_lease(100)
        .expect("contended lease"));
    assert!(first
        .renew_temperature_lease(200)
        .expect("renew owned lease"));
    assert!(!second
        .try_acquire_temperature_lease(250)
        .expect("renewed lease remains contended"));
    first.release_temperature_lease().expect("release lease");
    assert!(second
        .try_acquire_temperature_lease(100)
        .expect("replacement lease"));
    assert!(first
        .try_acquire_temperature_lease(1_000)
        .expect("expired lease"));
}

#[test]
fn long_temperature_cycle_heartbeats_its_process_lease() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let mut config = PoolStoreConfig::default();
    config.temperature.interval = Duration::from_secs(60 * 60);
    config.temperature.lease_duration = Duration::from_secs(1);
    let first = PoolStore::open(&catalog, config.clone()).expect("first pool");
    let second = PoolStore::open(&catalog, config).expect("second pool");
    let now = unix_timestamp_now();
    assert!(first
        .try_acquire_temperature_lease(now)
        .expect("first lease"));
    let heartbeat = super::temperature_worker::TemperatureLeaseHeartbeat::start(
        std::sync::Arc::downgrade(&first.inner),
        Duration::from_secs(1),
    )
    .expect("start lease heartbeat");
    thread::sleep(Duration::from_millis(1_600));
    assert!(!second
        .try_acquire_temperature_lease(unix_timestamp_now())
        .expect("heartbeat preserves ownership"));
    drop(heartbeat);
}

#[test]
fn hot_blob_promotes_to_measurably_faster_member() {
    let temp = TempDir::new().expect("temp dir");
    let mut config = PoolStoreConfig::default();
    config.temperature.read_sample_rate = 1;
    config.temperature.minimum_residence = Duration::ZERO;
    config.temperature.scan_items_per_cycle = 16;
    let pool = PoolStore::open(temp.path().join("catalog"), config).expect("pool");
    let slow = pool
        .add_member(PoolMemberConfig::new(temp.path().join("slow"), 1024 * 1024))
        .expect("slow member");
    let data = b"hot promotion candidate".repeat(32);
    let hash = sha256(&data);
    pool.put_sync(hash, &data).expect("seed slow");
    let fast = pool
        .add_member(PoolMemberConfig::new(temp.path().join("fast"), 1024 * 1024))
        .expect("fast member");
    pool.record_read(slow, Duration::from_millis(100), true);
    pool.record_read(fast, Duration::from_millis(10), true);
    assert_eq!(pool.get_sync(&hash).expect("hot read"), Some(data.clone()));

    let report = pool.balance_temperature().expect("temperature balance");
    assert_eq!(report.moved, 1, "{report:?}");
    assert_eq!(pool.blob_location(&hash).expect("location"), Some(fast));
    assert_eq!(pool.get_sync(&hash).expect("read promoted"), Some(data));
}

#[test]
fn cold_blob_demotes_to_capacity_and_does_not_thrash() {
    let temp = TempDir::new().expect("temp dir");
    let mut config = PoolStoreConfig::default();
    config.temperature.minimum_residence = Duration::ZERO;
    config.temperature.scan_items_per_cycle = 16;
    let pool = PoolStore::open(temp.path().join("catalog"), config).expect("pool");
    let data = b"cold demotion candidate".repeat(32);
    let hash = sha256(&data);
    let small = pool
        .add_member(
            PoolMemberConfig::new(temp.path().join("small-fast"), data.len() as u64)
                .with_temperature_watermarks(25, 50),
        )
        .expect("small member");
    pool.put_sync(hash, &data).expect("seed small member");
    let large = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("large"),
            data.len() as u64 * 16,
        ))
        .expect("large member");

    let first = pool.balance_temperature().expect("cold balance");
    assert_eq!(first.moved, 1, "{first:?}");
    assert_eq!(pool.blob_location(&hash).expect("location"), Some(large));
    assert_eq!(pool.get_sync(&hash).expect("read"), Some(data));
    let second = pool.balance_temperature().expect("repeat balance");
    assert_eq!(second.moved, 0, "{second:?}");
    assert_ne!(pool.blob_location(&hash).expect("location"), Some(small));
}

#[test]
fn promotion_preserves_configured_fast_member_headroom() {
    let temp = TempDir::new().expect("temp dir");
    let mut config = PoolStoreConfig::default();
    config.temperature.read_sample_rate = 1;
    config.temperature.minimum_residence = Duration::ZERO;
    let pool = PoolStore::open(temp.path().join("catalog"), config).expect("pool");
    let data = b"headroom promotion candidate".repeat(32);
    let hash = sha256(&data);
    let slow = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("slow"),
            data.len() as u64 * 4,
        ))
        .expect("slow member");
    pool.put_sync(hash, &data).expect("seed slow");
    let fast = pool
        .add_member(
            PoolMemberConfig::new(temp.path().join("fast"), data.len() as u64)
                .with_temperature_watermarks(25, 50),
        )
        .expect("fast member");
    pool.record_read(slow, Duration::from_millis(100), true);
    pool.record_read(fast, Duration::from_millis(5), true);
    pool.get_sync(&hash).expect("hot read");

    let report = pool.balance_temperature().expect("balance");
    assert_eq!(report.moved, 0, "{report:?}");
    assert_eq!(pool.blob_location(&hash).expect("location"), Some(slow));
}

#[test]
fn high_watermark_pressure_demotes_until_low_watermark() {
    let temp = TempDir::new().expect("temp dir");
    let mut config = PoolStoreConfig::default();
    config.temperature.minimum_residence = Duration::ZERO;
    config.temperature.scan_items_per_cycle = 32;
    config.temperature.max_moves_per_cycle = 32;
    let pool = PoolStore::open(temp.path().join("catalog"), config).expect("pool");
    let blobs = (0..10u8)
        .map(|value| {
            let data = vec![value; 100];
            (sha256(&data), data)
        })
        .collect::<Vec<_>>();
    let source = pool
        .add_member(
            PoolMemberConfig::new(temp.path().join("source"), 1_000)
                .with_temperature_watermarks(40, 80),
        )
        .expect("source member");
    pool.put_many_sync(&blobs).expect("seed source");
    let target = pool
        .add_member(PoolMemberConfig::new(temp.path().join("capacity"), 10_000))
        .expect("target member");

    let report = pool.balance_temperature().expect("balance");
    assert_eq!(report.moved, 6, "{report:?}");
    assert_eq!(pool.member(source).expect("source").logical_bytes, 400);
    assert_eq!(pool.member(target).expect("target").logical_bytes, 600);
}

#[test]
fn interrupted_streamed_move_resumes_from_persisted_state() {
    for scenario in ["present", "deleted", "unavailable", "corrupt-target"] {
        let temp = TempDir::new().expect("temp dir");
        let catalog = temp.path().join("catalog");
        let source_path = temp.path().join("source");
        let mut config = PoolStoreConfig::default();
        config.temperature.minimum_residence = Duration::ZERO;
        config.temperature.copy_chunk_bytes = 4 * 1024;
        let pool = PoolStore::open(&catalog, config.clone()).expect("pool");
        let source = pool
            .add_member(PoolMemberConfig::new(source_path.clone(), 8 * 1024 * 1024))
            .expect("source");
        let data = vec![0x5a; 2 * 1024 * 1024];
        let hash = sha256(&data);
        pool.put_sync(hash, &data).expect("seed source");
        let target = pool
            .add_member(
                PoolMemberConfig::new(temp.path().join("target-db"), 8 * 1024 * 1024)
                    .with_external_blobs(temp.path().join("target-blobs"), 1, true, None),
            )
            .expect("target");
        let stored = pool
            .read_location(&hash)
            .expect("location")
            .expect("stored");
        let moving = LocationRecord::Moving {
            source,
            target,
            size: data.len() as u64,
        };
        assert!(pool
            .begin_move_record(hash, stored, moving)
            .expect("persist move"));
        let source_store = pool.get_member(source).expect("source store");
        let target_store = pool.get_member(target).expect("target store");
        source_store
            .copy_blob_to_sync(
                &target_store,
                &hash,
                data.len() as u64,
                config.temperature.copy_chunk_bytes,
            )
            .expect("stream target copy");
        if scenario == "corrupt-target" {
            target_store
                .delete_sync(&hash)
                .expect("delete valid target");
            target_store
                .put_sync(hash, &vec![0xa5; data.len()])
                .expect("install corrupt target");
        }
        if scenario == "deleted" {
            source_store.delete_sync(&hash).expect("delete source");
        }
        drop(source_store);
        drop(target_store);
        drop(pool);
        if scenario == "unavailable" {
            std::fs::rename(&source_path, temp.path().join("source-displaced"))
                .expect("displace source member");
            std::fs::create_dir(&source_path).expect("leave empty source mountpoint");
        }

        let reopened = PoolStore::open(&catalog, config).expect("reopen");
        let report = reopened.balance_temperature().expect("resume balance");
        assert_eq!(report.resumed, 1, "{report:?}");
        assert_eq!(
            reopened.blob_location(&hash).expect("location"),
            Some(target)
        );
        assert_eq!(reopened.get_sync(&hash).expect("read"), Some(data));
        assert!(reopened.active_moves(10).expect("active moves").is_empty());
    }
}

#[test]
fn automatic_worker_promotes_hot_blob_without_application_maintenance_calls() {
    let temp = TempDir::new().expect("temp dir");
    let mut config = PoolStoreConfig::default();
    config.temperature.interval = Duration::from_millis(10);
    config.temperature.read_sample_rate = 1;
    config.temperature.minimum_residence = Duration::ZERO;
    let pool = PoolStore::open(temp.path().join("catalog"), config).expect("pool");
    let setup = pool
        .temperature_cycle
        .lock()
        .expect("pause worker during setup");
    let slow = pool
        .add_member(PoolMemberConfig::new(temp.path().join("slow"), 1024 * 1024))
        .expect("slow");
    let data = b"automatic hot promotion".repeat(32);
    let hash = sha256(&data);
    pool.put_sync(hash, &data).expect("seed slow");
    let fast = pool
        .add_member(PoolMemberConfig::new(temp.path().join("fast"), 1024 * 1024))
        .expect("fast");
    pool.record_read(slow, Duration::from_millis(100), true);
    pool.record_read(fast, Duration::from_millis(5), true);
    pool.get_sync(&hash).expect("hot read");
    assert_eq!(
        pool.temperature.lock().expect("temperature").samples.len(),
        1
    );
    drop(setup);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // A drained sample plus the released cycle lock proves the worker finished.
        if let Ok(_cycle) = pool.temperature_cycle.try_lock() {
            if pool.temperature.lock().expect("temperature").samples.len() == 0 {
                assert_eq!(
                    pool.read_location(&hash).expect("location"),
                    Some(LocationRecord::Stored {
                        member: fast,
                        size: data.len() as u64,
                    }),
                    "completed background cycle did not promote the hot blob"
                );
                assert_eq!(pool.get_sync(&hash).expect("read"), Some(data));
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "background temperature cycle did not finish"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn foreground_member_load_throttles_temperature_moves() {
    let temp = TempDir::new().expect("temp dir");
    let mut config = PoolStoreConfig::default();
    config.temperature.read_sample_rate = 1;
    config.temperature.minimum_residence = Duration::ZERO;
    let pool = PoolStore::open(temp.path().join("catalog"), config).expect("pool");
    let mut slow_config = PoolMemberConfig::new(temp.path().join("slow"), 1024 * 1024);
    slow_config.max_read_concurrency = 1;
    let slow = pool.add_member(slow_config).expect("slow");
    let data = b"foreground throttled candidate".repeat(32);
    let hash = sha256(&data);
    pool.put_sync(hash, &data).expect("seed slow");
    let fast = pool
        .add_member(PoolMemberConfig::new(temp.path().join("fast"), 1024 * 1024))
        .expect("fast");
    pool.record_read(slow, Duration::from_millis(100), true);
    pool.record_read(fast, Duration::from_millis(5), true);
    pool.get_sync(&hash).expect("hot read");
    let gate = pool.member_gate(slow, false).expect("read gate");
    let _foreground = gate.acquire().expect("foreground permit");

    let report = pool.balance_temperature().expect("balance");
    assert!(report.throttled, "{report:?}");
    assert_eq!(report.moved, 0);
    assert_eq!(pool.blob_location(&hash).expect("location"), Some(slow));
}

#[test]
fn temperature_cycle_honors_byte_item_and_concurrency_budgets() {
    let temp = TempDir::new().expect("temp dir");
    let mut config = PoolStoreConfig::default();
    config.temperature.minimum_residence = Duration::ZERO;
    config.temperature.scan_items_per_cycle = 32;
    config.temperature.max_moves_per_cycle = 7;
    config.temperature.max_bytes_per_cycle = 250;
    config.temperature.max_concurrent_moves = 2;
    let pool = PoolStore::open(temp.path().join("catalog"), config).expect("pool");
    let blobs = (0..8u8)
        .map(|value| {
            let data = vec![value; 100];
            (sha256(&data), data)
        })
        .collect::<Vec<_>>();
    pool.add_member(
        PoolMemberConfig::new(temp.path().join("source"), 800).with_temperature_watermarks(20, 50),
    )
    .expect("source");
    pool.put_many_sync(&blobs).expect("seed source");
    pool.add_member(PoolMemberConfig::new(temp.path().join("target"), 8_000))
        .expect("target");

    let report = pool.balance_temperature().expect("balance");
    assert_eq!(report.attempted_moves, 2, "{report:?}");
    assert_eq!(report.moved, 2, "{report:?}");
    assert_eq!(report.bytes_moved, 200);
    assert_eq!(report.peak_concurrent_moves, 2);
}

#[test]
fn minimum_residence_blocks_immediate_cold_relocation() {
    let temp = TempDir::new().expect("temp dir");
    let mut config = PoolStoreConfig::default();
    config.temperature.minimum_residence = Duration::from_secs(60);
    config.temperature.scan_items_per_cycle = 8;
    let pool = PoolStore::open(temp.path().join("catalog"), config).expect("pool");
    let data = vec![0x7b; 1_000];
    let hash = sha256(&data);
    let source = pool
        .add_member(
            PoolMemberConfig::new(temp.path().join("source"), 1_000)
                .with_temperature_watermarks(25, 50),
        )
        .expect("source");
    pool.put_sync(hash, &data).expect("seed source");
    let target = pool
        .add_member(PoolMemberConfig::new(temp.path().join("target"), 8_000))
        .expect("target");
    let placed = pool
        .last_accessed
        .get(&pool.env.read_txn().expect("read txn"), &hash)
        .expect("access read")
        .and_then(super::temperature::AccessRecord::decode)
        .expect("access record")
        .placed_at;

    let early = pool
        .balance_temperature_at(placed.saturating_add(59))
        .expect("early balance");
    assert_eq!(early.moved, 0, "{early:?}");
    assert_eq!(pool.blob_location(&hash).expect("location"), Some(source));
    let mature = pool
        .balance_temperature_at(placed.saturating_add(60))
        .expect("mature balance");
    assert_eq!(mature.moved, 1, "{mature:?}");
    assert_eq!(pool.blob_location(&hash).expect("location"), Some(target));
}

#[test]
fn deleting_a_moving_blob_clears_its_resumption_record() {
    let temp = TempDir::new().expect("temp dir");
    let pool =
        PoolStore::open(temp.path().join("catalog"), PoolStoreConfig::default()).expect("pool");
    let source = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("source"),
            1024 * 1024,
        ))
        .expect("source");
    let data = b"delete an interrupted move";
    let hash = sha256(data);
    pool.put_sync(hash, data).expect("seed source");
    let target = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("target"),
            1024 * 1024,
        ))
        .expect("target");
    let stored = pool
        .read_location(&hash)
        .expect("location")
        .expect("stored");
    assert!(pool
        .begin_move_record(
            hash,
            stored,
            LocationRecord::Moving {
                source,
                target,
                size: data.len() as u64,
            },
        )
        .expect("begin move"));
    assert_eq!(pool.active_moves(10).expect("moves").len(), 1);
    assert!(pool.delete_sync(&hash).expect("delete"));
    assert!(pool.active_moves(10).expect("moves").is_empty());
}

#[test]
fn batch_delete_removes_member_blobs_and_catalog_locations() {
    let temp = TempDir::new().expect("temp dir");
    let pool =
        PoolStore::open(temp.path().join("catalog"), PoolStoreConfig::default()).expect("pool");
    let member = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("member"),
            1024 * 1024,
        ))
        .expect("member");
    let first = sha256(b"pool-batch-delete-first");
    let second = sha256(b"pool-batch-delete-second");
    let retained = sha256(b"pool-batch-delete-retained");
    pool.put_sync(first, b"pool-batch-delete-first")
        .expect("put first");
    pool.put_sync(second, b"pool-batch-delete-second")
        .expect("put second");
    pool.put_sync(retained, b"pool-batch-delete-retained")
        .expect("put retained");

    assert_eq!(
        pool.delete_many_sync(&[first, second, first])
            .expect("batch delete"),
        2
    );
    assert!(pool
        .read_location(&first)
        .expect("first location")
        .is_none());
    assert!(pool
        .read_location(&second)
        .expect("second location")
        .is_none());
    assert_eq!(
        pool.read_location(&retained).expect("retained location"),
        Some(LocationRecord::Stored {
            member,
            size: b"pool-batch-delete-retained".len() as u64,
        })
    );
    let member_store = pool.get_member(member).expect("member store");
    assert!(!member_store.exists(&first).expect("first member lookup"));
    assert!(!member_store.exists(&second).expect("second member lookup"));
    assert!(member_store
        .exists(&retained)
        .expect("retained member lookup"));
}

#[cfg(unix)]
#[test]
fn durable_delete_protection_blocks_deletes_across_pool_handles_but_not_writes() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let member = temp.path().join("member");
    let pool = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("open pool");
    pool.add_member(PoolMemberConfig::new(member, 16 * 1024 * 1024))
        .expect("add member");
    let protected_hash = sha256(b"delete-protected-existing-blob");
    pool.put_sync(protected_hash, b"delete-protected-existing-blob")
        .expect("put protected blob");

    let lease_id = sha256(b"legacy-retirement-delete-protection-lease");
    let acquired = pool
        .acquire_delete_protection(lease_id, "legacy-source-retirement")
        .expect("acquire durable delete protection");
    assert!(acquired.changed);
    assert_eq!(acquired.status.lease_id, lease_id);
    assert_eq!(acquired.status.reason, "legacy-source-retirement");
    assert_ne!(acquired.status.record_sha256, [0; 32]);

    let reopened = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("reopen pool");
    assert_eq!(
        reopened
            .delete_protection_status()
            .expect("read durable protection"),
        Some(acquired.status.clone())
    );
    let delete_error = reopened
        .delete_sync(&protected_hash)
        .expect_err("single delete must fail closed");
    assert!(delete_error.to_string().contains(POOL_DELETE_PROTECTED));
    let batch_error = reopened
        .delete_many_sync(&[protected_hash])
        .expect_err("batch delete must fail closed");
    assert!(batch_error.to_string().contains(POOL_DELETE_PROTECTED));
    assert_eq!(
        reopened
            .get_sync(&protected_hash)
            .expect("read protected blob"),
        Some(b"delete-protected-existing-blob".to_vec())
    );

    let new_hash = sha256(b"writes-remain-enabled-during-delete-protection");
    assert!(reopened
        .put_sync(new_hash, b"writes-remain-enabled-during-delete-protection")
        .expect("write while deletes protected"));
    assert_eq!(
        reopened.get_sync(&new_hash).expect("read new blob"),
        Some(b"writes-remain-enabled-during-delete-protection".to_vec())
    );
}

#[cfg(unix)]
#[test]
fn delete_protection_release_requires_exact_lease_and_record_identity() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let member = temp.path().join("member");
    let pool = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("open pool");
    pool.add_member(PoolMemberConfig::new(member, 16 * 1024 * 1024))
        .expect("add member");
    let hash = sha256(b"delete-after-exact-protection-release");
    pool.put_sync(hash, b"delete-after-exact-protection-release")
        .expect("put blob");

    let lease_id = sha256(b"exact-delete-protection-release-lease");
    let acquired = pool
        .acquire_delete_protection(lease_id, "legacy-source-retirement")
        .expect("acquire protection");
    let repeated = pool
        .acquire_delete_protection(lease_id, "legacy-source-retirement")
        .expect("idempotent acquire");
    assert!(!repeated.changed);
    assert_eq!(repeated.status, acquired.status);

    assert!(pool
        .release_delete_protection(
            sha256(b"wrong-delete-protection-lease"),
            acquired.status.record_sha256,
        )
        .expect_err("wrong lease must fail")
        .to_string()
        .contains("lease identity"));
    assert!(pool
        .release_delete_protection(lease_id, sha256(b"wrong-record-identity"))
        .expect_err("wrong record identity must fail")
        .to_string()
        .contains("record identity"));
    assert_eq!(
        pool.delete_protection_status().expect("status remains"),
        Some(acquired.status.clone())
    );

    let released = pool
        .release_delete_protection(lease_id, acquired.status.record_sha256)
        .expect("release exact protection");
    assert!(released.changed);
    assert_eq!(released.status, acquired.status);
    assert!(pool
        .delete_protection_status()
        .expect("protection removed")
        .is_none());
    assert!(pool.delete_sync(&hash).expect("delete after release"));
}

#[cfg(unix)]
#[test]
fn delete_protection_acquisition_waits_for_an_inflight_delete_epoch() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let member = temp.path().join("member");
    let pool = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("open pool");
    pool.add_member(PoolMemberConfig::new(member, 16 * 1024 * 1024))
        .expect("add member");
    let in_flight_delete = pool
        .acquire_delete_coordination_lock(false)
        .expect("begin simulated in-flight delete epoch");

    let acquiring_pool =
        PoolStore::open(&catalog, PoolStoreConfig::default()).expect("open acquiring handle");
    let lease_id = sha256(b"wait-for-inflight-delete-lease");
    let (completed_tx, completed_rx) = std::sync::mpsc::channel();
    let acquire_thread = thread::spawn(move || {
        let result = acquiring_pool
            .acquire_delete_protection(lease_id, "legacy-source-retirement")
            .expect("acquire after in-flight delete");
        completed_tx.send(result).expect("send acquisition result");
    });

    assert!(matches!(
        completed_rx.recv_timeout(std::time::Duration::from_millis(100)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    drop(in_flight_delete);
    let acquired = completed_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("acquisition finishes after delete epoch");
    assert!(acquired.changed);
    assert_eq!(acquired.status.lease_id, lease_id);
    acquire_thread.join().expect("join acquisition thread");
}

#[cfg(unix)]
#[test]
fn held_delete_protection_blocks_release_until_online_audit_finishes() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let member = temp.path().join("member");
    let pool = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("open pool");
    pool.add_member(PoolMemberConfig::new(member, 16 * 1024 * 1024))
        .expect("add member");

    let lease_id = sha256(b"held-online-retirement-delete-protection");
    let acquired = pool
        .acquire_delete_protection(lease_id, "legacy-source-retirement")
        .expect("acquire protection");
    let held = pool
        .hold_delete_protection(lease_id, acquired.status.record_sha256)
        .expect("hold exact protection");
    assert_eq!(held.status(), &acquired.status);

    let releasing_pool =
        PoolStore::open(&catalog, PoolStoreConfig::default()).expect("open releasing handle");
    let record_sha256 = acquired.status.record_sha256;
    let (completed_tx, completed_rx) = std::sync::mpsc::channel();
    let release_thread = thread::spawn(move || {
        let result = releasing_pool
            .release_delete_protection(lease_id, record_sha256)
            .expect("release after held audit");
        completed_tx.send(result).expect("send release result");
    });

    assert!(matches!(
        completed_rx.recv_timeout(std::time::Duration::from_millis(100)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    drop(held);
    let released = completed_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("release finishes after audit guard drops");
    assert!(released.changed);
    assert_eq!(released.status, acquired.status);
    release_thread.join().expect("join release thread");
}

#[cfg(unix)]
#[test]
fn read_only_pool_audit_can_hold_exact_delete_protection() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let member = temp.path().join("member");
    let pool = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("open pool");
    pool.add_member(PoolMemberConfig::new(member, 16 * 1024 * 1024))
        .expect("add member");
    let lease_id = sha256(b"read-only-online-retirement-delete-protection");
    let acquired = pool
        .acquire_delete_protection(lease_id, "legacy-source-retirement")
        .expect("acquire protection");
    drop(pool);

    let mut reader_config = PoolStoreConfig::default();
    reader_config.temperature.enabled = false;
    let reader = PoolStoreReader::open(&catalog, reader_config).expect("open read-only audit");
    assert_eq!(
        reader
            .delete_protection_status()
            .expect("read protection through audit"),
        Some(acquired.status.clone())
    );
    let held = reader
        .hold_delete_protection(lease_id, acquired.status.record_sha256)
        .expect("hold exact protection through read-only audit");
    assert_eq!(held.status(), &acquired.status);
    drop(held);
    drop(reader);

    let pool = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("reopen pool");
    pool.release_delete_protection(lease_id, acquired.status.record_sha256)
        .expect("release after read-only audit");
}

#[cfg(target_os = "linux")]
#[test]
fn exact_offline_stale_pending_cleanup_is_atomic_and_idempotent() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let member_path = temp.path().join("member");
    let mut ordinary_config = PoolStoreConfig::default();
    ordinary_config.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, ordinary_config.clone()).expect("open Pool");
    let member = pool
        .add_member(PoolMemberConfig::new(member_path.clone(), 16 * 1024 * 1024))
        .expect("add member");
    let missing_hash = sha256(b"crash-abandoned Pending without member bytes");
    let present_data = b"Pending whose member write actually committed";
    let present_hash = sha256(present_data);
    pool.get_member(member)
        .expect("member")
        .put_sync(present_hash, present_data)
        .expect("write physically present Pending");
    let mut wtxn = pool.env.write_txn().expect("catalog transaction");
    for (hash, size) in [
        (missing_hash, 91u64),
        (present_hash, present_data.len() as u64),
    ] {
        pool.set_location_txn(
            &mut wtxn,
            hash,
            Some(LocationRecord::Pending { member, size }),
        )
        .expect("write Pending record");
    }
    wtxn.commit().expect("commit Pending records");
    pool.force_sync().expect("sync generated crash state");
    drop(pool);

    let reader = PoolStoreReader::open(&catalog, ordinary_config).expect("manifest reader");
    let manifest_sha256 = reader.manifest_identity().sha256;
    drop(reader);
    let catalog_identity = test_lmdb_identity(&catalog);
    let member_identity = test_lmdb_identity(&member_path);
    let catalog_fd = File::open(&catalog).expect("pin catalog directory");
    let member_fd = File::open(&member_path).expect("pin member directory");
    let catalog_runtime = PathBuf::from(format!("/proc/self/fd/{}", catalog_fd.as_raw_fd()));
    let member_runtime = PathBuf::from(format!("/proc/self/fd/{}", member_fd.as_raw_fd()));
    let mut controlled_config = PoolStoreConfig::default();
    controlled_config.temperature.enabled = false;
    controlled_config.catalog_lmdb_identity = Some(catalog_identity);
    controlled_config.expected_manifest_sha256 = Some(manifest_sha256);
    controlled_config.member_runtime_paths = vec![PoolMemberRuntimePaths {
        id: member,
        configured_path: member_path,
        runtime_path: member_runtime,
        configured_external_path: None,
        runtime_external_path: None,
        lmdb_identity: member_identity,
    }];
    let controlled =
        PoolStore::open(&catalog_runtime, controlled_config).expect("controlled Pool open");
    let mut expected = vec![
        PoolStalePending {
            hash: missing_hash,
            member,
            size: 91,
        },
        PoolStalePending {
            hash: present_hash,
            member,
            size: present_data.len() as u64,
        },
    ];
    expected.sort_unstable_by_key(|item| item.hash);

    let present_error = controlled
        .cleanup_stale_pending_exact_offline_sync(&expected)
        .expect_err("physically present Pending must block the whole cleanup");
    assert!(present_error.to_string().contains("physically present"));
    assert!(controlled
        .read_location(&missing_hash)
        .expect("missing location")
        .is_some());

    controlled
        .get_member(member)
        .expect("controlled member")
        .delete_sync(&present_hash)
        .expect("remove generated member bytes");
    let report = controlled
        .cleanup_stale_pending_exact_offline_sync(&expected)
        .expect("exact offline cleanup");
    assert_eq!(report.requested, 2);
    assert_eq!(
        report.declared_bytes,
        91 + u64::try_from(present_data.len()).expect("size")
    );
    assert!(!report.already_cleaned);
    assert!(controlled
        .read_location(&missing_hash)
        .expect("cleaned missing location")
        .is_none());
    assert!(controlled
        .read_location(&present_hash)
        .expect("cleaned present location")
        .is_none());

    let replay = controlled
        .cleanup_stale_pending_exact_offline_sync(&expected)
        .expect("idempotent exact replay");
    assert!(replay.already_cleaned);
}

#[cfg(target_os = "linux")]
#[test]
fn controlled_writer_resumes_pending_before_and_after_member_write() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let member_path = temp.path().join("member");
    let mut ordinary_config = PoolStoreConfig::default();
    ordinary_config.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, ordinary_config.clone()).expect("open ordinary Pool");
    let member = pool
        .add_member(PoolMemberConfig::new(member_path.clone(), 16 * 1024 * 1024))
        .expect("add member");

    let absent_data = b"controlled Pending whose member write never started";
    let absent_hash = sha256(absent_data);
    let present_data = b"controlled Pending whose member write already committed";
    let present_hash = sha256(present_data);
    {
        let member_store = pool.get_member(member).expect("open ordinary member");
        assert_eq!(
            member_store
                .blob_size_sync(&absent_hash)
                .expect("absent member size"),
            None
        );
        member_store
            .put_sync(present_hash, present_data)
            .expect("write physically present Pending body");
    }
    let mut wtxn = pool.env.write_txn().expect("catalog write transaction");
    for (hash, size) in [
        (absent_hash, absent_data.len() as u64),
        (present_hash, present_data.len() as u64),
    ] {
        pool.set_location_txn(
            &mut wtxn,
            hash,
            Some(LocationRecord::Pending { member, size }),
        )
        .expect("inject Pending location");
    }
    wtxn.commit().expect("commit Pending locations");
    pool.force_sync().expect("sync generated crash states");
    drop(pool);

    let ordinary_reader =
        PoolStoreReader::open(&catalog, ordinary_config).expect("read exact manifest identity");
    let manifest_sha256 = ordinary_reader.manifest_identity().sha256;
    drop(ordinary_reader);
    let catalog_identity = test_lmdb_identity(&catalog);
    let member_identity = test_lmdb_identity(&member_path);
    let catalog_fd = File::open(&catalog).expect("pin catalog directory");
    let member_fd = File::open(&member_path).expect("pin member directory");
    let catalog_runtime = PathBuf::from(format!("/proc/self/fd/{}", catalog_fd.as_raw_fd()));
    let member_runtime = PathBuf::from(format!("/proc/self/fd/{}", member_fd.as_raw_fd()));
    let mut controlled_config = PoolStoreConfig::default();
    controlled_config.temperature.enabled = false;
    controlled_config.catalog_lmdb_identity = Some(catalog_identity);
    controlled_config.expected_manifest_sha256 = Some(manifest_sha256);
    controlled_config.member_runtime_paths = vec![PoolMemberRuntimePaths {
        id: member,
        configured_path: member_path,
        runtime_path: member_runtime,
        configured_external_path: None,
        runtime_external_path: None,
        lmdb_identity: member_identity,
    }];
    let audit_config = controlled_config.clone();
    let controlled =
        PoolStore::open(&catalog_runtime, controlled_config).expect("open exact controlled writer");

    assert_eq!(
        controlled
            .read_location(&absent_hash)
            .expect("absent-body Pending location"),
        Some(LocationRecord::Pending {
            member,
            size: absent_data.len() as u64,
        })
    );
    assert_eq!(
        controlled
            .read_location(&present_hash)
            .expect("present-body Pending location"),
        Some(LocationRecord::Pending {
            member,
            size: present_data.len() as u64,
        })
    );
    assert!(controlled
        .put_sync(absent_hash, absent_data)
        .expect("repair absent-body Pending"));
    assert!(!controlled
        .put_sync(present_hash, present_data)
        .expect("finalize present-body Pending"));
    controlled.force_sync().expect("sync repaired Pool");
    for (hash, size) in [
        (absent_hash, absent_data.len() as u64),
        (present_hash, present_data.len() as u64),
    ] {
        assert_eq!(
            controlled
                .read_location(&hash)
                .expect("read committed location"),
            Some(LocationRecord::Stored { member, size })
        );
    }
    drop(controlled);

    let reader = ReadOnlyPoolStore::open_controlled(&catalog_runtime, audit_config)
        .expect("open exact read-only verifier");
    let audit = reader
        .validate_committed_catalog()
        .expect("prove committed catalog");
    assert_eq!(audit.stored_locations, 2);
    assert_eq!(
        reader.get_sync(&absent_hash).expect("read repaired body"),
        Some(absent_data.to_vec())
    );
    assert_eq!(
        reader.get_sync(&present_hash).expect("read finalized body"),
        Some(present_data.to_vec())
    );
}

#[cfg(target_os = "linux")]
#[test]
fn controlled_authority_revalidation_rejects_a_manifest_change() {
    let temp = TempDir::new().expect("create controlled authority root");
    let catalog = temp.path().join("catalog");
    let member_path = temp.path().join("member");
    let mut ordinary_config = PoolStoreConfig::default();
    ordinary_config.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, ordinary_config).expect("open ordinary Pool");
    let member = pool
        .add_member(PoolMemberConfig::new(member_path.clone(), 16 * 1024 * 1024))
        .expect("add controlled member");
    pool.force_sync().expect("sync generated Pool");
    let (catalog_runtime, controlled_config, retained) =
        generated_controlled_config(&pool, &catalog, &[(member, member_path)]);
    drop(pool);

    let controlled =
        PoolStore::open(&catalog_runtime, controlled_config).expect("open controlled Pool");
    controlled
        .validate_controlled_authority()
        .expect("unchanged controlled authority is valid");

    let mut manifest = controlled
        .read_manifest()
        .expect("read controlled manifest");
    manifest.generation = manifest.generation.saturating_add(1);
    let encoded = encode_manifest(&manifest).expect("encode changed manifest");
    let mut wtxn = controlled
        .env
        .write_txn()
        .expect("open manifest mutation transaction");
    controlled
        .inner
        .manifest_db
        .put(&mut wtxn, MANIFEST_KEY, &encoded)
        .expect("write changed manifest");
    wtxn.commit().expect("commit changed manifest");

    let error = controlled
        .validate_controlled_authority()
        .expect_err("changed manifest must fail no-sync authority revalidation");
    assert!(
        error
            .to_string()
            .contains("manifest SHA-256 differs from controlled authority"),
        "unexpected controlled authority error: {error}"
    );
    drop(controlled);
    drop(retained);
}

#[cfg(target_os = "linux")]
#[test]
fn controlled_open_is_data_nonmutating_and_rejects_missing_or_stale_member_stats() {
    for state in ["valid", "missing", "stale"] {
        let temp = TempDir::new().expect("create generated controlled-open root");
        let catalog = temp.path().join("catalog");
        let member_path = temp.path().join("member");
        let mut ordinary_config = PoolStoreConfig::default();
        ordinary_config.temperature.enabled = false;
        let pool =
            PoolStore::open(&catalog, ordinary_config).expect("open generated ordinary Pool");
        let member = pool
            .add_member(PoolMemberConfig::new(member_path.clone(), 16 * 1024 * 1024))
            .expect("add generated member");
        let data = format!("generated controlled-open {state}").into_bytes();
        pool.put_sync(sha256(&data), &data)
            .expect("write generated controlled-open blob");

        if state != "valid" {
            let store = pool.get_member(member).expect("open generated member");
            let mut wtxn = store.env.write_txn().expect("open generated stats txn");
            match state {
                "missing" => {
                    store
                        .stats
                        .delete(&mut wtxn, STORE_TOTALS_KEY)
                        .expect("delete generated totals");
                }
                "stale" => {
                    LmdbBlobStore::write_store_totals(
                        store.stats,
                        &mut wtxn,
                        StoreTotals::default(),
                    )
                    .expect("write stale generated totals");
                }
                _ => unreachable!(),
            }
            wtxn.commit().expect("commit generated stats state");
            store.force_sync().expect("sync generated member stats");
        }
        pool.force_sync().expect("sync generated Pool");
        let (catalog_runtime, controlled_config, retained) =
            generated_controlled_config(&pool, &catalog, &[(member, member_path.clone())]);
        drop(pool);
        let catalog_before =
            fs::read(catalog.join("data.mdb")).expect("snapshot generated catalog data");
        let member_before =
            fs::read(member_path.join("data.mdb")).expect("snapshot generated member data");

        let opened = PoolStore::open(&catalog_runtime, controlled_config);
        match state {
            "valid" => {
                drop(opened.expect("open exact nonmutating controlled Pool"));
            }
            "missing" => {
                let error = opened
                    .err()
                    .expect("missing member totals must fail closed");
                assert!(
                    error
                        .to_string()
                        .contains("missing persisted aggregate totals"),
                    "unexpected missing-stat error: {error}"
                );
            }
            "stale" => {
                let error = opened.err().expect("stale member totals must fail closed");
                assert!(
                    error
                        .to_string()
                        .contains("secondary/stat counts are stale"),
                    "unexpected stale-stat error: {error}"
                );
            }
            _ => unreachable!(),
        }
        assert_eq!(
            fs::read(catalog.join("data.mdb")).expect("reinspect generated catalog data"),
            catalog_before,
            "controlled open changed catalog data for {state} member stats"
        );
        assert_eq!(
            fs::read(member_path.join("data.mdb")).expect("reinspect generated member data"),
            member_before,
            "controlled open changed member data for {state} member stats"
        );
        drop(retained);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn exact_controlled_and_terminal_audits_reject_byte_only_stale_member_totals() {
    let temp = TempDir::new().expect("create generated byte-total audit root");
    let catalog = temp.path().join("catalog");
    let member_path = temp.path().join("member");
    let mut ordinary_config = PoolStoreConfig::default();
    ordinary_config.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, ordinary_config).expect("open generated ordinary Pool");
    let member = pool
        .add_member(PoolMemberConfig::new(member_path.clone(), 16 * 1024 * 1024))
        .expect("add generated member");
    let data = b"generated byte-only stale aggregate";
    pool.put_sync(sha256(data), data)
        .expect("write generated controlled-open blob");

    let store = pool.get_member(member).expect("open generated member");
    let mut wtxn = store.env.write_txn().expect("open generated stats txn");
    LmdbBlobStore::write_store_totals(
        store.stats,
        &mut wtxn,
        StoreTotals {
            count: 1,
            total_bytes: 0,
            pinned_count: 0,
            pinned_bytes: 0,
        },
    )
    .expect("write byte-only stale generated totals");
    wtxn.commit().expect("commit generated stats state");
    store.force_sync().expect("sync generated member stats");
    drop(store);
    pool.force_sync().expect("sync generated Pool");
    let (catalog_runtime, controlled_config, retained) =
        generated_controlled_config(&pool, &catalog, &[(member, member_path.clone())]);
    drop(pool);
    let catalog_before =
        fs::read(catalog.join("data.mdb")).expect("snapshot generated catalog data");
    let member_before =
        fs::read(member_path.join("data.mdb")).expect("snapshot generated member data");

    let controlled = PoolStore::open(&catalog_runtime, controlled_config.clone())
        .expect("constant-time controlled open accepts matching counts");
    let error = controlled
        .validate_controlled_member_state_exact()
        .expect_err("exact pre-mutation audit must reject stale byte total");
    assert!(
        error
            .to_string()
            .contains("persisted aggregate totals are stale"),
        "unexpected exact aggregate error: {error}"
    );
    drop(controlled);

    let terminal = PoolStoreReader::open(&catalog_runtime, controlled_config)
        .expect("open exact read-only terminal reader");
    let error = terminal
        .validate_terminal_catalog_and_payloads()
        .expect_err("terminal audit must reject stale byte total");
    assert!(
        error
            .to_string()
            .contains("persisted aggregate totals are stale"),
        "unexpected terminal aggregate error: {error}"
    );
    drop(terminal);

    assert_eq!(
        fs::read(catalog.join("data.mdb")).expect("reinspect generated catalog data"),
        catalog_before,
        "exact aggregate validation changed catalog data"
    );
    assert_eq!(
        fs::read(member_path.join("data.mdb")).expect("reinspect generated member data"),
        member_before,
        "exact aggregate validation changed member data"
    );
    drop(retained);
}

#[cfg(target_os = "linux")]
#[test]
fn controlled_open_rejects_missing_cleanup_index_without_repairing_it() {
    let temp = TempDir::new().expect("create generated cleanup-index root");
    let catalog = temp.path().join("catalog");
    let source_path = temp.path().join("source");
    let target_path = temp.path().join("target");
    let mut ordinary_config = PoolStoreConfig::default();
    ordinary_config.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, ordinary_config).expect("open generated Pool");
    let source = pool
        .add_member(PoolMemberConfig::new(source_path.clone(), 16 * 1024 * 1024))
        .expect("add generated source member");
    let target = pool
        .add_member(PoolMemberConfig::new(target_path.clone(), 16 * 1024 * 1024))
        .expect("add generated target member");
    let hash = sha256(b"generated missing cleanup index");
    let moving = LocationRecord::Moving {
        source,
        target,
        size: 1,
    };
    let mut wtxn = pool.env.write_txn().expect("open generated catalog txn");
    pool.set_location_txn(&mut wtxn, hash, Some(moving))
        .expect("write generated moving record");
    wtxn.commit().expect("commit generated moving record");
    pool.finish_move_records(&[(hash, source, target, 1)])
        .expect("finish generated move");
    let mut wtxn = pool
        .env
        .write_txn()
        .expect("open generated stale-index txn");
    pool.by_member
        .delete(&mut wtxn, &member_hash_key(source, hash))
        .expect("remove generated cleanup index");
    wtxn.commit().expect("commit generated missing index");
    pool.force_sync().expect("sync generated missing index");
    let (catalog_runtime, controlled_config, retained) = generated_controlled_config(
        &pool,
        &catalog,
        &[(source, source_path), (target, target_path)],
    );
    drop(pool);
    let catalog_before =
        fs::read(catalog.join("data.mdb")).expect("snapshot missing-index catalog");

    let error = PoolStore::open(&catalog_runtime, controlled_config)
        .err()
        .expect("controlled open must not repair a missing cleanup index");
    assert!(
        error
            .to_string()
            .contains("missing move-cleanup member index"),
        "unexpected cleanup-index error: {error}"
    );
    assert_eq!(
        fs::read(catalog.join("data.mdb")).expect("reinspect missing-index catalog"),
        catalog_before,
        "controlled open repaired the missing cleanup index before authorization"
    );
    drop(retained);
}

#[cfg(target_os = "linux")]
#[test]
fn controlled_open_rejects_undersized_catalog_without_resizing_it() {
    let temp = TempDir::new().expect("create generated map-size root");
    let catalog = temp.path().join("catalog");
    let member_path = temp.path().join("member");
    let mut ordinary_config = PoolStoreConfig::default();
    ordinary_config.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, ordinary_config).expect("open generated Pool");
    let member = pool
        .add_member(PoolMemberConfig::new(member_path.clone(), 16 * 1024 * 1024))
        .expect("add generated member");
    pool.force_sync().expect("sync generated map-size Pool");
    let actual_map_size = u64::try_from(pool.env.info().map_size).expect("catalog map size");
    let (catalog_runtime, mut controlled_config, retained) =
        generated_controlled_config(&pool, &catalog, &[(member, member_path)]);
    controlled_config.catalog_map_size_bytes =
        actual_map_size.saturating_add(MIN_MEMBER_MAP_SIZE_BYTES);
    drop(pool);
    let catalog_before = fs::read(catalog.join("data.mdb")).expect("snapshot undersized catalog");

    let error = PoolStore::open(&catalog_runtime, controlled_config)
        .err()
        .expect("controlled open must not resize an undersized catalog");
    assert!(
        error
            .to_string()
            .contains("pre-size it before exact migration"),
        "unexpected map-size error: {error}"
    );
    assert_eq!(
        fs::read(catalog.join("data.mdb")).expect("reinspect undersized catalog"),
        catalog_before,
        "controlled open resized catalog data before authorization"
    );
    drop(retained);
}

#[test]
fn streamed_move_rejects_corrupt_source_before_target_commit() {
    let temp = TempDir::new().expect("temp dir");
    let mut config = PoolStoreConfig::default();
    config.temperature.copy_chunk_bytes = 7;
    let pool = PoolStore::open(temp.path().join("catalog"), config).expect("pool");
    let source = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("source"),
            1024 * 1024,
        ))
        .expect("source");
    let data = b"hash verified streaming move";
    let corrupt = b"same length corrupt payload!";
    assert_eq!(data.len(), corrupt.len());
    let hash = sha256(data);
    pool.put_sync(hash, data).expect("seed source");
    let target = pool
        .add_member(PoolMemberConfig::new(
            temp.path().join("target"),
            1024 * 1024,
        ))
        .expect("target");
    let source_store = pool.get_member(source).expect("source store");
    source_store
        .delete_sync(&hash)
        .expect("delete valid source");
    source_store
        .put_sync(hash, corrupt)
        .expect("install corrupt source");
    pool.begin_drain(source).expect("begin drain");

    let report = pool.maintain(1).expect("maintenance report");
    assert_eq!(report.moved, 0, "{report:?}");
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(matches!(
        pool.read_location(&hash).expect("location"),
        Some(LocationRecord::Moving {
            source: actual_source,
            target: actual_target,
            ..
        }) if actual_source == source && actual_target == target
    ));
    assert_eq!(
        pool.get_member(target)
            .expect("target store")
            .blob_size_sync(&hash)
            .expect("target size"),
        None
    );
}

#[test]
fn normal_writes_preserve_member_high_watermark_when_capacity_exists() {
    let temp = TempDir::new().expect("temp dir");
    let pool =
        PoolStore::open(temp.path().join("catalog"), PoolStoreConfig::default()).expect("pool");
    let fast = pool
        .add_member(
            PoolMemberConfig::new(temp.path().join("fast"), 1_000)
                .with_temperature_watermarks(25, 50),
        )
        .expect("fast");
    let fill = vec![0x81; 500];
    pool.put_sync(sha256(&fill), &fill).expect("fill fast");
    assert_eq!(
        pool.blob_location(&sha256(&fill)).expect("location"),
        Some(fast)
    );
    let capacity = pool
        .add_member(PoolMemberConfig::new(temp.path().join("capacity"), 10_000))
        .expect("capacity");
    pool.record_write(fast, Duration::from_millis(1), 500, true);
    pool.record_write(capacity, Duration::from_millis(100), 500, true);
    let next = vec![0x82; 100];
    let next_hash = sha256(&next);
    pool.put_sync(next_hash, &next)
        .expect("write with headroom");
    assert_eq!(
        pool.blob_location(&next_hash).expect("location"),
        Some(capacity)
    );
}

#[test]
fn pool_manifest_cache_reloads_cross_process_member_updates() {
    let temp = TempDir::new().expect("temp dir");
    let catalog = temp.path().join("catalog");
    let pool_a = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("pool a");
    let m1 = pool_a
        .add_member(PoolMemberConfig::new(temp.path().join("m1"), 1024 * 1024))
        .expect("m1");
    let first = b"first-member-blob";
    let first_hash = sha256(first);
    pool_a.put_sync(first_hash, first).expect("put first");

    let pool_b = PoolStore::open(&catalog, PoolStoreConfig::default()).expect("pool b");
    // Warm pool_b's cached manifest bytes with an initial read.
    assert_eq!(
        pool_b.get_sync(&first_hash).expect("get first"),
        Some(first.to_vec())
    );

    // Add a second member through pool_a, drain m1, and write a new blob to m2.
    let m2 = pool_a
        .add_member(PoolMemberConfig::new(temp.path().join("m2"), 1024 * 1024))
        .expect("m2");
    pool_a.begin_drain(m1).expect("drain m1");
    let second = b"second-member-blob";
    let second_hash = sha256(second);
    pool_a.put_sync(second_hash, second).expect("put second");
    assert_eq!(pool_a.blob_location(&second_hash).expect("loc"), Some(m2));

    // pool_b must observe the updated manifest bytes and read from m2.
    assert_eq!(
        pool_b.get_sync(&second_hash).expect("get second on pool_b"),
        Some(second.to_vec())
    );
}

#[test]
fn pool_stats_bounded_and_members_summary_match_exact_counts() {
    let temp = TempDir::new().expect("temp dir");
    let pool =
        PoolStore::open(temp.path().join("catalog"), PoolStoreConfig::default()).expect("pool");
    let m1 = pool
        .add_member(PoolMemberConfig::new(temp.path().join("m1"), 1024 * 1024))
        .expect("m1");

    let items = (0u8..24)
        .map(|i| {
            let data = vec![i; 64 + usize::from(i)];
            (sha256(&data), data)
        })
        .collect::<Vec<_>>();
    let report = pool.put_many_sync(&items).expect("put many");
    assert_eq!(report, items.len());

    let exact = pool.stats().expect("exact stats");
    let bounded_exact = pool.stats_bounded(1000).expect("bounded exact");
    let bounded_fast = pool.stats_bounded(1).expect("bounded fast");
    assert_eq!(bounded_exact.count, exact.count);
    assert_eq!(bounded_exact.bytes, exact.bytes);
    assert_eq!(bounded_fast.count, exact.count);
    assert_eq!(bounded_fast.bytes, exact.bytes);

    let single_members = pool.members().expect("single members");
    let single_summary = pool.members_summary().expect("single summary");
    assert_eq!(single_members.len(), 1);
    assert_eq!(single_members[0].id, m1);
    assert_eq!(single_members[0].located_blobs, items.len() as u64);
    assert_eq!(
        single_summary[0].located_blobs,
        single_members[0].located_blobs
    );
    assert_eq!(
        single_summary[0].logical_bytes,
        single_members[0].logical_bytes
    );

    let m2 = pool
        .add_member(PoolMemberConfig::new(temp.path().join("m2"), 1024 * 1024))
        .expect("m2");
    pool.begin_drain(m1).expect("drain m1");
    let extra = b"extra-on-m2";
    pool.put_sync(sha256(extra), extra).expect("put extra");

    let multi_members = pool.members().expect("multi members");
    let multi_summary = pool.members_summary().expect("multi summary");
    assert_eq!(multi_members.len(), 2);
    assert_eq!(multi_summary.len(), 2);
    for (exact_member, fast_member) in multi_members.iter().zip(&multi_summary) {
        assert_eq!(exact_member.id, fast_member.id);
        assert_eq!(exact_member.located_blobs, fast_member.located_blobs);
        assert_eq!(exact_member.logical_bytes, fast_member.logical_bytes);
    }
    assert!(multi_summary
        .iter()
        .any(|m| m.id == m2 && m.located_blobs == 1));
}

#[cfg(unix)]
fn spawn_pending_helper(mode: &str, catalog: &Path, ready: &Path, hash: Hash) -> Child {
    Command::new(std::env::current_exe().expect("test binary"))
        .arg("--ignored")
        .arg("--exact")
        .arg("pool::tests::pool_pending_helper")
        .env(HELPER_MODE, mode)
        .env(HELPER_CATALOG, catalog)
        .env(HELPER_READY, ready)
        .env(HELPER_HASH, hashtree_core::to_hex(&hash))
        .env("RUST_TEST_THREADS", "1")
        .spawn()
        .expect("spawn pending helper")
}

fn spawn_cleanup_helper(
    catalog: &Path,
    ready: &Path,
    hash: Hash,
    source: PoolMemberId,
    target: PoolMemberId,
) -> Child {
    Command::new(std::env::current_exe().expect("test binary"))
        .arg("--ignored")
        .arg("--exact")
        .arg("pool::tests::pool_pending_helper")
        .env(HELPER_MODE, "cleanup")
        .env(HELPER_CATALOG, catalog)
        .env(HELPER_READY, ready)
        .env(HELPER_HASH, hashtree_core::to_hex(&hash))
        .env(HELPER_SOURCE, source.to_string())
        .env(HELPER_TARGET, target.to_string())
        .env("RUST_TEST_THREADS", "1")
        .spawn()
        .expect("spawn cleanup helper")
}

#[cfg(unix)]
fn wait_for_file(path: &Path, child: &mut Child) {
    for _ in 0..200 {
        if path.exists() {
            return;
        }
        if let Some(status) = child.try_wait().expect("poll helper") {
            panic!("pool helper exited early: {status}");
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {}", path.display());
}

#[test]
fn put_many_optimistic_large_packed_batch_verifies_and_detects_pack_corruption() {
    let temp = TempDir::new().expect("tempdir");
    let catalog = temp.path().join("catalog");
    let member_dir = temp.path().join("member");
    let files_dir = temp.path().join("files");
    fs::create_dir_all(&catalog).unwrap();
    fs::create_dir_all(&member_dir).unwrap();
    fs::create_dir_all(&files_dir).unwrap();

    let mut cfg = PoolStoreConfig::default();
    cfg.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, cfg).expect("open pool");
    let member_cfg = PoolMemberConfig::new(member_dir, 64 * 1024 * 1024).with_external_blobs(
        files_dir.clone(),
        1,
        true,
        Some(64 * 1024),
    );
    let member_id = pool.add_member(member_cfg).expect("add packed member");

    // 320 blobs crosses the >= 128 parallel lookup/prewarm threshold and spans multiple packs.
    let items: Vec<(Hash, Vec<u8>)> = (0..320u32)
        .map(|i| {
            let mut data = vec![(i & 0xff) as u8; 1024];
            data[..4].copy_from_slice(&i.to_le_bytes());
            (sha256(&data), data)
        })
        .collect();
    let inserted = pool
        .put_many_optimistic_sync(&items)
        .expect("put_many_optimistic large packed batch");
    assert_eq!(inserted, 320);

    // Repeating the batch is a no-op and returns 0 newly inserted.
    assert_eq!(
        pool.put_many_optimistic_sync(&items)
            .expect("repeat optimistic batch"),
        0
    );

    // Every item is readable and matches its exact bytes, and stored in the catalog.
    let mut sorted_hashes: Vec<Hash> = items.iter().map(|(h, _)| *h).collect();
    sorted_hashes.sort_unstable();
    let member = pool.get_member(member_id).expect("member store");
    assert_eq!(
        member
            .existing_hashes_in_sorted_candidates(&sorted_hashes)
            .expect("parallel existing check"),
        vec![true; 320]
    );
    assert!(matches!(
        member
            .verify_many_committed_sync(&sorted_hashes)
            .expect("verify committed packed batch"),
        crate::VerifyBatchOutcome::Verified
    ));
    for (hash, expected) in &items {
        assert_eq!(
            pool.get_sync(hash).expect("get_sync").as_deref(),
            Some(expected.as_slice())
        );
    }

    // Corrupting a byte inside a pack file must be detected as Corrupt by verify_many_committed_sync.
    let mut pack_file = None;
    for entry in fs::read_dir(files_dir.join("packs")).unwrap() {
        let dir = entry.unwrap().path();
        if dir.is_dir() {
            for pack in fs::read_dir(&dir).unwrap() {
                let p = pack.unwrap().path();
                if p.extension().and_then(|e| e.to_str()) == Some("pack") {
                    pack_file = Some(p);
                    break;
                }
            }
        }
        if pack_file.is_some() {
            break;
        }
    }
    let pack_path = pack_file.expect("at least one pack file");
    let mut raw = fs::read(&pack_path).unwrap();
    raw[0] ^= 0xff;
    fs::write(&pack_path, raw).unwrap();
    assert!(matches!(
        member
            .verify_many_committed_sync(&sorted_hashes)
            .expect("verify corrupted pack"),
        crate::VerifyBatchOutcome::Corrupt
    ));
}

#[test]
fn verify_blobs_sync_covers_inline_packs_loose_and_pool_members() {
    let dir = TempDir::new().unwrap();
    let pool = PoolStore::open(dir.path().join("pool"), PoolStoreConfig::default()).unwrap();

    // Member 1: inline (< 64B) + small multi-pack external blobs (pack_target = 1024B).
    let files_packed = dir.path().join("files-packed");
    let packed_id = pool
        .add_member(
            PoolMemberConfig::new(dir.path().join("member-packed"), 64 * 1024).with_external_blobs(
                files_packed.clone(),
                64,
                false,
                Some(1024),
            ),
        )
        .unwrap();

    // Seed inline + multi-pack + loose blobs across both members deterministically
    // even when adaptive pool writes coalesce a single batch onto one member.
    let mut items = Vec::new();
    for idx in 0..40u32 {
        let len = if idx < 5 { 32 } else { 512 };
        let mut data = vec![0u8; len];
        for (offset, byte) in data.iter_mut().enumerate() {
            *byte = ((idx as usize).wrapping_mul(31) ^ offset) as u8;
        }
        items.push((sha256(&data), data));
    }
    pool.put_many_sync(&items[..20]).unwrap();

    // Member 2: loose external blobs (no pack target). With member 1 already in a
    // higher fill bucket, the second batch routes deterministically to member 2.
    let files_loose = dir.path().join("files-loose");
    let loose_id = pool
        .add_member(
            PoolMemberConfig::new(dir.path().join("member-loose"), 64 * 1024 * 1024)
                .with_external_blobs(files_loose.clone(), 64, false, None),
        )
        .unwrap();
    pool.put_many_sync(&items[20..]).unwrap();

    let missing_hash = sha256(b"definitely absent blob");
    let mut query: Vec<Hash> = items.iter().map(|(h, _)| *h).collect();
    query.push(missing_hash);

    let verified = pool.verify_blobs_sync(&query).expect("pool verify all");
    assert_eq!(verified.len(), query.len());
    for ((_, data), status) in items.iter().zip(&verified) {
        assert_eq!(*status, Some(data.len() as u64));
    }
    assert_eq!(*verified.last().unwrap(), None);

    // Also verify LmdbBlobStore directly on packed and loose members.
    let packed_member = pool.get_member(packed_id).unwrap();
    let loose_member = pool.get_member(loose_id).unwrap();
    let packed_statuses = packed_member
        .verify_blobs_sync(&query)
        .expect("packed member verify");
    let loose_statuses = loose_member
        .verify_blobs_sync(&query)
        .expect("loose member verify");
    for (idx, (_, data)) in items.iter().enumerate() {
        let count_verified =
            usize::from(packed_statuses[idx] == crate::VerifiedBlob::Verified(data.len() as u64))
                + usize::from(
                    loose_statuses[idx] == crate::VerifiedBlob::Verified(data.len() as u64),
                );
        assert_eq!(
            count_verified, 1,
            "item {idx} verified on exactly one member"
        );
    }
    assert_eq!(
        *packed_statuses.last().unwrap(),
        crate::VerifiedBlob::Missing
    );
    assert_eq!(
        *loose_statuses.last().unwrap(),
        crate::VerifiedBlob::Missing
    );

    // Delete one entry from its member while leaving the pool catalog row:
    // PoolStore::verify_blobs_sync must return Ok(None) (MissingDescendant).
    let orphan_hash = items[0].0;
    let deleted = packed_member.delete_sync(&orphan_hash).unwrap()
        || loose_member.delete_sync(&orphan_hash).unwrap();
    assert!(deleted);
    let after_orphan = pool
        .verify_blobs_sync(&[orphan_hash, items[1].0])
        .expect("missing member entry returns Ok(None)");
    assert_eq!(after_orphan, vec![None, Some(items[1].1.len() as u64)]);

    // Corrupt a pack file byte: member reports VerifiedBlob::Corrupt, pool returns Err.
    let mut pack_path = None;
    if let Ok(shards) = fs::read_dir(files_packed.join("packs")) {
        for shard in shards.flatten() {
            if shard.path().is_dir() {
                for entry in fs::read_dir(shard.path()).unwrap().flatten() {
                    if entry.path().extension().and_then(|e| e.to_str()) == Some("pack") {
                        pack_path = Some(entry.path());
                        break;
                    }
                }
            }
            if pack_path.is_some() {
                break;
            }
        }
    }
    let pack_path = pack_path.expect("expected pack file in packed member");
    let mut raw = fs::read(&pack_path).unwrap();
    raw[0] ^= 0xff;
    fs::write(&pack_path, raw).unwrap();

    let packed_after_corrupt = packed_member
        .verify_blobs_sync(&query)
        .expect("member verify returns Corrupt variant");
    assert!(
        packed_after_corrupt
            .iter()
            .any(|status| matches!(status, crate::VerifiedBlob::Corrupt)),
        "corrupted pack byte must yield VerifiedBlob::Corrupt"
    );
    let pool_err = pool
        .verify_blobs_sync(&query)
        .expect_err("pool verify must reject corrupted pack payload");
    assert!(
        pool_err.to_string().contains("corrupt"),
        "unexpected error: {pool_err}"
    );
}

#[test]
fn put_many_optimistic_chunks_large_batch_across_pool_commits() {
    let temp = TempDir::new().expect("tempdir");
    let catalog = temp.path().join("catalog");
    let member_dir = temp.path().join("member");
    fs::create_dir_all(&catalog).unwrap();
    fs::create_dir_all(&member_dir).unwrap();

    let mut cfg = PoolStoreConfig::default();
    cfg.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, cfg).expect("open pool");
    pool.add_member(PoolMemberConfig::new(member_dir, 64 * 1024 * 1024))
        .expect("add member");

    let items: Vec<(Hash, Vec<u8>)> = (0..4300u32)
        .map(|i| {
            let data = format!("pool-chunked-item-{i:04}").into_bytes();
            (sha256(&data), data)
        })
        .collect();
    let report = pool
        .put_many_report_sync_with_chunk_size(&items, false, 1024)
        .expect("chunked put_many_report_sync_with_chunk_size");
    assert_eq!(report.total, 4300);
    assert_eq!(report.inserted, 4300);
    assert_eq!(report.inserted_hashes.len(), 4300);
    assert_eq!(
        report.inserted_hashes[0], items[0].0,
        "report preserves caller order"
    );
    assert_eq!(
        report.inserted_hashes[4299], items[4299].0,
        "report preserves caller order at tail"
    );
    assert_eq!(
        pool.put_many_optimistic_sync(&items)
            .expect("repeat chunked batch"),
        0
    );
    assert_eq!(
        pool.get_sync(&items[4299].0).expect("get tail").as_deref(),
        Some(items[4299].1.as_slice())
    );
    // Parallel committed_hashes_sync (>= 128 hashes) reports Stored entries
    // in caller order without reading member payloads.
    let mut query_hashes: Vec<Hash> = items[..200].iter().map(|(h, _)| *h).collect();
    let missing = sha256(b"not-stored-in-pool");
    query_hashes.push(missing);
    let committed = pool
        .committed_hashes_sync(&query_hashes)
        .expect("parallel committed_hashes_sync");
    assert_eq!(committed.len(), 201);
    assert!(committed[..200].iter().all(|present| *present));
    assert!(!committed[200]);
}

#[test]
fn put_many_optimistic_member_first_repairs_corrupt_uncatalogued_orphan_and_catalogues_valid_orphan(
) {
    let temp = TempDir::new().expect("tempdir");
    let catalog = temp.path().join("catalog");
    let member_dir = temp.path().join("member");
    fs::create_dir_all(&catalog).unwrap();
    fs::create_dir_all(&member_dir).unwrap();

    let mut cfg = PoolStoreConfig::default();
    cfg.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, cfg).expect("open pool");
    let member_id = pool
        .add_member(PoolMemberConfig::new(member_dir, 64 * 1024 * 1024))
        .expect("add member");
    let member = pool.get_member(member_id).expect("member store");

    let valid_orphan = b"valid orphan from interrupted member-first write".to_vec();
    let valid_hash = sha256(&valid_orphan);
    let corrupt_target = b"expected bytes for corrupt orphan repair".to_vec();
    let corrupt_hash = sha256(&corrupt_target);
    let fresh_blob = b"fresh blob in same batch".to_vec();
    let fresh_hash = sha256(&fresh_blob);

    // Seed an uncatalogued valid orphan and an uncatalogued corrupt orphan directly on the member.
    member
        .put_sync(valid_hash, &valid_orphan)
        .expect("seed valid orphan");
    member
        .put_sync(corrupt_hash, b"corrupted member bytes")
        .expect("seed corrupt orphan");

    let batch = vec![
        (valid_hash, valid_orphan.clone()),
        (corrupt_hash, corrupt_target.clone()),
        (fresh_hash, fresh_blob.clone()),
    ];
    let report = pool
        .put_many_optimistic_report_sync(&batch)
        .expect("member-first batch repairs corrupt orphan and catalogues all");
    assert_eq!(report.inserted, 3);
    assert_eq!(
        pool.get_sync(&valid_hash).unwrap().as_deref(),
        Some(valid_orphan.as_slice())
    );
    assert_eq!(
        pool.get_sync(&corrupt_hash).unwrap().as_deref(),
        Some(corrupt_target.as_slice())
    );
    assert_eq!(
        pool.get_sync(&fresh_hash).unwrap().as_deref(),
        Some(fresh_blob.as_slice())
    );
    // All catalog entries are immediately terminal Stored (never Pending).
    let mut sorted = vec![valid_hash, corrupt_hash, fresh_hash];
    sorted.sort_unstable();
    let locs = pool
        .catalog_locations_in_sorted_candidates(&sorted)
        .expect("catalog locations");
    assert!(locs
        .iter()
        .all(|loc| matches!(loc, crate::PoolCatalogLocation::Stored { .. })));
}

#[test]
fn put_many_optimistic_skips_last_accessed_when_configured() {
    let temp = TempDir::new().expect("tempdir");
    let catalog = temp.path().join("catalog");
    let member_dir = temp.path().join("member");
    fs::create_dir_all(&catalog).unwrap();
    fs::create_dir_all(&member_dir).unwrap();

    let mut cfg = PoolStoreConfig::default();
    cfg.temperature.enabled = false;
    cfg.skip_last_accessed_on_optimistic_put = true;
    let pool = PoolStore::open(&catalog, cfg).expect("open pool");
    pool.add_member(PoolMemberConfig::new(member_dir, 64 * 1024 * 1024))
        .expect("add member");

    let items: Vec<(Hash, Vec<u8>)> = (0..200u32)
        .map(|i| {
            let data = format!("skip-last-accessed-item-{i:04}").into_bytes();
            (sha256(&data), data)
        })
        .collect();
    let report = pool
        .put_many_optimistic_report_sync(&items)
        .expect("optimistic put_many");
    assert_eq!(report.inserted, 200);

    // No last_accessed row should be written on optimistic ingest.
    for (hash, expected) in &items {
        assert_eq!(
            pool.last_accessed_at_sync(hash)
                .expect("last_accessed lookup"),
            None
        );
        assert_eq!(
            pool.get_sync(hash).expect("get blob").as_deref(),
            Some(expected.as_slice())
        );
    }

    // Drop the writer handle before opening read-only / reader handles in the same process.
    drop(pool);

    // Read-only pool snapshot and full terminal catalog+payload audit must succeed cleanly.
    let ro = ReadOnlyPoolStore::open(&catalog).expect("open read-only pool");
    let audit = ro
        .validate_committed_catalog()
        .expect("committed catalog audit");
    assert_eq!(audit.stored_locations, 200);
    drop(ro);

    let mut reader_cfg = PoolStoreConfig::default();
    reader_cfg.temperature.enabled = false;
    let reader = PoolStoreReader::open(&catalog, reader_cfg).expect("open pool reader");
    let terminal = reader
        .validate_terminal_catalog_and_payloads()
        .expect("pool terminal audit");
    assert_eq!(terminal.stored_locations, 200);
    drop(reader);

    // Deleting an item without a last_accessed row must succeed cleanly after reopen.
    let mut cfg = PoolStoreConfig::default();
    cfg.temperature.enabled = false;
    cfg.skip_last_accessed_on_optimistic_put = true;
    let pool = PoolStore::open(&catalog, cfg).expect("reopen pool");
    assert!(pool.delete_sync(&items[0].0).expect("delete item"));
    assert_eq!(pool.get_sync(&items[0].0).expect("deleted get"), None);
}

#[test]
#[ignore = "benchmark for PoolStore open contention, batch reads, and batch deletes"]
fn measure_pool_open_batch_reads_and_deletes() {
    use std::time::{Duration, Instant};

    const COUNT: usize = 4096;
    const BLOB_SIZE: usize = 16 * 1024;
    let dir = TempDir::new().expect("tempdir");
    let catalog = dir.path().join("catalog");
    let member_a = dir.path().join("member-a");
    let member_b = dir.path().join("member-b");
    fs::create_dir_all(&catalog).unwrap();
    fs::create_dir_all(&member_a).unwrap();
    fs::create_dir_all(&member_b).unwrap();

    let make_cfg = || {
        let mut cfg = PoolStoreConfig::default();
        cfg.temperature.enabled = false;
        cfg
    };

    let pool = PoolStore::open(&catalog, make_cfg()).expect("open pool");
    let mut cfg_a = PoolMemberConfig::new(member_a, 32 * 1024 * 1024);
    cfg_a.map_size_bytes = 128 * 1024 * 1024;
    pool.add_member(cfg_a).expect("add member_a");

    let mut items = Vec::with_capacity(COUNT);
    let mut hashes = Vec::with_capacity(COUNT);
    for i in 0..COUNT {
        let mut buf = vec![0u8; BLOB_SIZE];
        buf[..8].copy_from_slice(&(i as u64).to_le_bytes());
        buf[BLOB_SIZE - 8..].copy_from_slice(&(i as u64 ^ 0x5a5a_5a5a).to_le_bytes());
        let hash = sha256(&buf);
        hashes.push(hash);
        items.push((hash, buf));
    }
    assert_eq!(
        pool.put_many_sync(&items[..COUNT / 2]).expect("seed a"),
        COUNT / 2
    );
    let mut cfg_b = PoolMemberConfig::new(member_b, 128 * 1024 * 1024);
    cfg_b.map_size_bytes = 128 * 1024 * 1024;
    pool.add_member(cfg_b).expect("add member_b");
    assert_eq!(
        pool.put_many_sync(&items[COUNT / 2..]).expect("seed b"),
        COUNT / 2
    );
    drop(items);
    drop(pool);

    // 1. Measure repeated opens on existing PoolStore.
    let open_solo_start = Instant::now();
    for _ in 0..20 {
        let reopened = PoolStore::open(&catalog, make_cfg()).expect("reopen");
        assert_eq!(reopened.stats().expect("stats").count, COUNT as u64);
    }
    let open_solo_ms = open_solo_start.elapsed().as_secs_f64() * 1000.0;

    let pool = PoolStore::open(&catalog, make_cfg()).expect("reopen pool");

    // 2. Measure PoolStore::open while another thread holds a catalog write_txn for 150ms.
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let open_under_writer_ms = std::thread::scope(|scope| {
        let env = &pool.env;
        let holder = scope.spawn(move || {
            let _wtxn = env.write_txn().expect("hold catalog wtxn");
            locked_tx.send(()).expect("signal locked");
            std::thread::sleep(Duration::from_millis(150));
        });
        locked_rx.recv().expect("wait locked");
        let started = Instant::now();
        let reopened = PoolStore::open(&catalog, make_cfg()).expect("reopen while writer active");
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(reopened.stats().expect("stats").count, COUNT as u64);
        holder.join().expect("writer join");
        elapsed_ms
    });

    // 3. Measure sequential get_sync vs batched get_many_sync on 4096 x 16 KiB blobs (64 MiB).
    let seq_get_start = Instant::now();
    let mut total_bytes = 0usize;
    for hash in &hashes {
        total_bytes += pool.get_sync(hash).expect("get").expect("present").len();
    }
    let seq_get_ms = seq_get_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(total_bytes, COUNT * BLOB_SIZE);

    let batch_get_start = Instant::now();
    let batch_values = pool.get_many_sync(&hashes).expect("get_many");
    let batch_get_ms = batch_get_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        batch_values
            .iter()
            .map(|v| v.as_ref().expect("present").len())
            .sum::<usize>(),
        COUNT * BLOB_SIZE
    );

    // 4. Measure delete_many_sync of 2048 blobs spanning both members (interleaved indices).
    let to_delete: Vec<Hash> = hashes.iter().step_by(2).copied().collect();
    let del_start = Instant::now();
    let deleted = pool.delete_many_sync(&to_delete).expect("delete_many");
    let del_ms = del_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(deleted, to_delete.len());

    println!(
        "POOL_BENCH open_20x_ms={open_solo_ms:.2} open_under_writer_ms={open_under_writer_ms:.2} seq_get_4096_ms={seq_get_ms:.2} batch_get_4096_ms={batch_get_ms:.2} delete_many_2048_ms={del_ms:.2}"
    );
}

#[test]
fn open_existing_pool_does_not_block_on_active_catalog_writer() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let dir = TempDir::new().expect("tempdir");
    let catalog = dir.path().join("catalog");
    let member = dir.path().join("member");
    fs::create_dir_all(&catalog).unwrap();
    fs::create_dir_all(&member).unwrap();

    let make_cfg = || {
        let mut cfg = PoolStoreConfig::default();
        cfg.temperature.enabled = false;
        cfg
    };

    let pool = PoolStore::open(&catalog, make_cfg()).expect("open pool");
    pool.add_member(PoolMemberConfig::new(member, 16 * 1024 * 1024))
        .expect("add member");
    let payload = b"lock-free pool reopen payload".to_vec();
    let hash = sha256(&payload);
    assert!(pool.put_sync(hash, &payload).expect("seed blob"));

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let timed_out = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let env = &pool.env;
        let timed_out_ref = &timed_out;
        let holder = scope.spawn(move || {
            let _wtxn = env.write_txn().expect("hold catalog wtxn");
            locked_tx.send(()).expect("signal locked");
            if release_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                timed_out_ref.store(true, Ordering::Release);
            }
        });
        locked_rx.recv().expect("wait locked");
        let reopened = PoolStore::open(&catalog, make_cfg()).expect("reopen while writer active");
        let reopened_while_locked = !timed_out.load(Ordering::Acquire);
        let _ = release_tx.send(());
        holder.join().expect("writer join");
        assert!(
            reopened_while_locked,
            "PoolStore::open blocked until writer timed out"
        );
        assert_eq!(reopened.get_sync(&hash).expect("get"), Some(payload));
    });
}

#[test]
fn get_many_sync_preserves_order_duplicates_moving_fallback_pending_and_corruption() {
    let dir = TempDir::new().expect("tempdir");
    let catalog = dir.path().join("catalog");
    let member_a = dir.path().join("member-a");
    let member_b = dir.path().join("member-b");
    fs::create_dir_all(&catalog).unwrap();
    fs::create_dir_all(&member_a).unwrap();
    fs::create_dir_all(&member_b).unwrap();

    let mut cfg = PoolStoreConfig::default();
    cfg.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, cfg).expect("open pool");
    let mut cfg_a = PoolMemberConfig::new(member_a.clone(), 4 * 1024 * 1024);
    cfg_a.map_size_bytes = 32 * 1024 * 1024;
    let id_a = pool.add_member(cfg_a).expect("add member a");

    let mut items_a = Vec::new();
    for i in 0..80u32 {
        let data = format!("member-a-blob-{i:04}").into_bytes();
        items_a.push((sha256(&data), data));
    }
    assert_eq!(pool.put_many_sync(&items_a).expect("put a"), 80);

    let mut cfg_b = PoolMemberConfig::new(member_b.clone(), 32 * 1024 * 1024);
    cfg_b.map_size_bytes = 32 * 1024 * 1024;
    let id_b = pool.add_member(cfg_b).expect("add member b");
    // Put remaining items directly onto member_b via drain on a, then reactivate a.
    pool.begin_drain(id_a).expect("drain a");
    let mut items_b = Vec::new();
    for i in 0..80u32 {
        let data = format!("member-b-blob-{i:04}").into_bytes();
        items_b.push((sha256(&data), data));
    }
    assert_eq!(pool.put_many_sync(&items_b).expect("put b"), 80);

    // Mark items_a[0] as Moving(source=a, target=b) without copying to b -> pass-1 fallback must read from a.
    let moving_hash = items_a[0].0;
    let moving_size = items_a[0].1.len() as u64;
    // Mark items_b[0] as Pending on b -> get_many_sync must read and finalize to Stored.
    let pending_hash = items_b[0].0;
    let pending_size = items_b[0].1.len() as u64;
    {
        let mut wtxn = pool.env.write_txn().expect("catalog wtxn");
        pool.set_location_txn(
            &mut wtxn,
            moving_hash,
            Some(LocationRecord::Moving {
                source: id_a,
                target: id_b,
                size: moving_size,
            }),
        )
        .expect("set moving");
        pool.set_location_txn(
            &mut wtxn,
            pending_hash,
            Some(LocationRecord::Pending {
                member: id_b,
                size: pending_size,
            }),
        )
        .expect("set pending");
        wtxn.commit().expect("commit catalog");
    }

    let missing = sha256(b"not-in-pool");
    let mut query = Vec::new();
    let mut expected = Vec::new();
    for i in 0..80usize {
        query.push(items_a[i].0);
        expected.push(Some(items_a[i].1.clone()));
        query.push(items_b[i].0);
        expected.push(Some(items_b[i].1.clone()));
        if i == 10 || i == 50 {
            query.push(missing);
            expected.push(None);
            query.push(items_a[0].0); // duplicate moving hash
            expected.push(Some(items_a[0].1.clone()));
        }
    }

    let got = pool.get_many_sync(&query).expect("get_many");
    assert_eq!(got, expected);

    // Pending entry must have been finalized to Stored.
    assert!(matches!(
        pool.read_location(&pending_hash).expect("read loc"),
        Some(LocationRecord::Stored { member, .. }) if member == id_b
    ));

    // Corrupt a single-copy blob on member_b and verify get_many_sync rejects it.
    let corrupt_hash = items_b[1].0;
    {
        let store_b = pool.get_member(id_b).expect("member b");
        let mut wtxn = store_b.env.write_txn().expect("member wtxn");
        store_b
            .blobs
            .put(&mut wtxn, &corrupt_hash, b"corrupted bytes")
            .expect("corrupt bytes");
        wtxn.commit().expect("commit corrupt");
    }
    let err = pool
        .get_many_sync(&[items_a[1].0, corrupt_hash])
        .expect_err("corrupt blob must fail get_many_sync");
    assert!(
        err.to_string().contains("corrupt"),
        "unexpected error: {err}"
    );
}

#[test]
fn delete_many_sync_multi_member_handles_duplicates_pins_and_missing() {
    let dir = TempDir::new().expect("tempdir");
    let catalog = dir.path().join("catalog");
    let member_a = dir.path().join("member-a");
    let member_b = dir.path().join("member-b");
    fs::create_dir_all(&catalog).unwrap();
    fs::create_dir_all(&member_a).unwrap();
    fs::create_dir_all(&member_b).unwrap();

    let mut cfg = PoolStoreConfig::default();
    cfg.temperature.enabled = false;
    let pool = PoolStore::open(&catalog, cfg).expect("open pool");
    let mut cfg_a = PoolMemberConfig::new(member_a, 16 * 1024 * 1024);
    cfg_a.map_size_bytes = 32 * 1024 * 1024;
    let id_a = pool.add_member(cfg_a).expect("add a");

    let items_a: Vec<(Hash, Vec<u8>)> = (0..100u32)
        .map(|i| {
            let data = format!("del-a-{i:04}").into_bytes();
            (sha256(&data), data)
        })
        .collect();
    assert_eq!(pool.put_many_sync(&items_a).expect("put a"), 100);

    let mut cfg_b = PoolMemberConfig::new(member_b, 16 * 1024 * 1024);
    cfg_b.map_size_bytes = 32 * 1024 * 1024;
    pool.add_member(cfg_b).expect("add b");
    pool.begin_drain(id_a).expect("drain a");

    let items_b: Vec<(Hash, Vec<u8>)> = (0..100u32)
        .map(|i| {
            let data = format!("del-b-{i:04}").into_bytes();
            (sha256(&data), data)
        })
        .collect();
    assert_eq!(pool.put_many_sync(&items_b).expect("put b"), 100);

    // Pin two items that will be deleted and one that will survive.
    pool.pin_sync(&items_a[0].0).expect("pin a0");
    pool.pin_sync(&items_b[0].0).expect("pin b0");
    pool.pin_sync(&items_a[99].0).expect("pin a99");

    // Delete 75 from a + 75 from b = 150 unique (> 128 prewarm threshold), with duplicates & misses.
    let mut to_delete = Vec::new();
    for i in (0..75).rev() {
        to_delete.push(items_a[i].0);
        to_delete.push(items_b[i].0);
    }
    to_delete.push(items_a[0].0); // duplicate
    to_delete.push(sha256(b"never-stored"));

    let deleted = pool.delete_many_sync(&to_delete).expect("delete_many");
    assert_eq!(deleted, 150);
    assert_eq!(pool.stats().expect("stats").count, 50);
    assert_eq!(pool.pin_count_sync(&items_a[0].0).expect("pin a0"), 0);
    assert_eq!(pool.pin_count_sync(&items_b[0].0).expect("pin b0"), 0);
    assert_eq!(pool.pin_count_sync(&items_a[99].0).expect("pin a99"), 1);

    // Remaining 25 from a and 25 from b must still read back cleanly.
    let remaining: Vec<Hash> = items_a[75..]
        .iter()
        .chain(items_b[75..].iter())
        .map(|(h, _)| *h)
        .collect();
    let got = pool.get_many_sync(&remaining).expect("get remaining");
    assert!(got.iter().all(Option::is_some));

    // Deleted hashes must be gone from both catalog and members.
    let gone = pool
        .get_many_sync(&[items_a[0].0, items_b[0].0, items_a[74].0, items_b[74].0])
        .expect("get deleted");
    assert!(gone.iter().all(Option::is_none));
}
