use super::delete_protection::{self, DELETE_PROTECTION_KEY};
use super::member::{open_member_store, read_member_marker, verify_member_path};
use super::move_catalog::rebuild_move_cleanup_member_index_txn;
use super::{
    align_catalog_map_size_bytes, decode_manifest, decode_pin_count, encode_manifest, map_heed,
    member_hash_key, unix_timestamp_now, LocationRecord, PoolMemberId, PoolMemberState,
    ReadOnlyPoolStore, CATALOG_DATABASES, CATALOG_MAX_READERS, EXTERNAL_MARKER_NAME, MANIFEST_KEY,
    MEMBER_MARKER_NAME, MIN_MEMBER_MAP_SIZE_BYTES,
};
use crate::external_file;
use crate::managed_env::ManagedEnv;
use crate::pack_footer::read_pack_footer;
use crate::{
    read_exact_at_offset, BlobMeta, LmdbBlobStore, StoreTotals, DATABASE_COUNT,
    DEFAULT_MAX_READERS, NEXT_ORDER_KEY, STORE_TOTALS_KEY,
};
use hashtree_core::store::StoreError;
use hashtree_core::{from_hex, sha256, to_hex, types::Hash};
use heed::types::{Bytes, Unit};
use heed::{Database, EnvFlags, EnvOpenOptions, PutFlags, RoTxn};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SNAPSHOT_SCHEMA: &str = "hashtree/pool-mirror-recovery@1";
const SNAPSHOT_MANIFEST_FILENAME: &str = "recovery-snapshot-v1.json";
const RAW_MANIFEST_FILENAME: &str = "manifest.msgpack";
const DELETE_PROTECTION_FILENAME: &str = "delete-protection.bin";
const CATALOG_PINS_FILENAME: &str = "catalog-pins.bin";

const LOCATOR_MAGIC: &[u8; 8] = b"HTLOCS01";
const LOCATOR_VERSION: u32 = 1;
const CATALOG_PINS_MAGIC: &[u8; 8] = b"HTCPIN01";
const CATALOG_KEYS_MAGIC: &[u8; 8] = b"HTCKYS01";
const CATALOG_KEYS_END_MAGIC: &[u8; 8] = b"HTCKEND1";
const CATALOG_KEYS_VERSION: u32 = 1;
const KNOWN_PACKS_MAGIC: &[u8; 8] = b"HTKPK001";
const LOOSE_DIR_MTIME_SAFETY_SECS: u64 = 300;

const TAG_PACK_DEF: u8 = 0;
const TAG_EXTERNAL_PACK: u8 = 1;
const TAG_LOOSE_EXTERNAL: u8 = 2;
const TAG_INLINE_BLOB: u8 = 3;
const TAG_PINS_SECTION: u8 = 0xFE;
const TAG_END_OF_STREAM: u8 = 0xFF;

const STREAM_BUF_BYTES: usize = 1024 * 1024;
const MEMBER_REBUILD_TXN_ITEMS: usize = 200_000;
const CATALOG_REBUILD_TXN_ITEMS: usize = 250_000;
const BY_MEMBER_SPILL_TXN_ITEMS: usize = 500_000;
const MAX_INLINE_SNAPSHOT_BLOB_BYTES: u64 = 128 * 1024 * 1024;

const PARALLEL_SCAN_BITS: u16 = 12;
const PARALLEL_SCAN_RANGES: u16 = 1 << PARALLEL_SCAN_BITS;
const PARALLEL_SCAN_WORKERS: usize = 16;
const PARALLEL_SCAN_WINDOW: usize = 32;
const SNAPSHOT_OPEN_ATTEMPTS: usize = 64;

mod member_id_serde {
    use super::*;

    pub fn serialize<S>(id: &PoolMemberId, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&id.to_string())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<PoolMemberId, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Default)]
pub struct PoolMirrorRecoveryExportOptions {
    /// Specific member IDs whose locator tables should be exported to the mirror.
    /// When empty, every member configured with `external_blob_dir` is exported.
    pub snapshot_members: Vec<PoolMemberId>,
    /// Optional runtime path overrides for reading member LMDBs during export
    /// (for example, reading a sequential NVMe staging copy while preserving the exact
    /// original manifest bytes and configured paths).
    pub member_path_overrides: HashMap<PoolMemberId, PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolMirrorMemberExportSummary {
    #[serde(with = "member_id_serde")]
    pub id: PoolMemberId,
    pub state: PoolMemberState,
    pub path: PathBuf,
    pub map_size_bytes: u64,
    pub external_blob_dir: Option<PathBuf>,
    pub external_blob_min_bytes: Option<u64>,
    pub locator_file: Option<String>,
    pub locator_sha256: Option<String>,
    pub locator_file_bytes: u64,
    #[serde(default)]
    pub known_packs_file: Option<String>,
    #[serde(default)]
    pub known_packs_sha256: Option<String>,
    #[serde(default)]
    pub catalog_keys_file: Option<String>,
    #[serde(default)]
    pub catalog_keys_sha256: Option<String>,
    #[serde(default)]
    pub catalog_keys_file_bytes: u64,
    #[serde(default)]
    pub catalog_keys_last_txn_id: Option<u64>,
    #[serde(default)]
    pub catalog_keys_last_page_number: Option<u64>,
    #[serde(default)]
    pub catalog_keys_member_metadata_count: Option<u64>,
    pub blob_count: u64,
    pub total_bytes: u64,
    pub packed_blob_count: u64,
    pub loose_blob_count: u64,
    pub inline_blob_count: u64,
    pub pack_count: u32,
    pub pin_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolMirrorRecoveryExportReport {
    pub schema: String,
    pub recovery_dir: PathBuf,
    pub created_at_unix_secs: u64,
    pub catalog_map_size_bytes: u64,
    pub manifest_sha256: String,
    pub manifest_generation: u64,
    pub delete_protection_sha256: Option<String>,
    pub catalog_pin_count: u64,
    pub members: Vec<PoolMirrorMemberExportSummary>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub struct PoolMirrorRebuildOptions {
    /// Override target catalog map size; defaults to the snapshot's `catalog_map_size_bytes`.
    pub catalog_map_size_bytes: Option<u64>,
    /// Optional member LMDB path overrides (for isolated drills or alternate mount paths).
    pub member_path_overrides: HashMap<PoolMemberId, PathBuf>,
    /// Optional member external blob directory overrides.
    pub member_external_dir_overrides: HashMap<PoolMemberId, PathBuf>,
    /// When true and path overrides are provided, re-encode the manifest with the overridden paths.
    /// When false, preserve exact `manifest.msgpack` bytes so manifest SHA-256 stays identical.
    pub update_manifest_paths: bool,
    /// When true, read and SHA-256 verify every post-snapshot external blob discovered on disk.
    pub verify_new_payloads: bool,
    /// When true, validate the rebuilt catalog and every rebuilt member after sync.
    pub validate_after_rebuild: bool,
}

impl Default for PoolMirrorRebuildOptions {
    fn default() -> Self {
        Self {
            catalog_map_size_bytes: None,
            member_path_overrides: HashMap::new(),
            member_external_dir_overrides: HashMap::new(),
            update_manifest_paths: false,
            verify_new_payloads: false,
            validate_after_rebuild: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolMirrorMemberRebuildSummary {
    #[serde(with = "member_id_serde")]
    pub id: PoolMemberId,
    pub path: PathBuf,
    pub rebuilt: bool,
    #[serde(default)]
    pub used_catalog_keys_fast_path: bool,
    pub blob_count: u64,
    pub total_bytes: u64,
    pub legacy_blobs_restored: u64,
    pub footer_pack_blobs_recovered: u64,
    pub loose_blobs_recovered: u64,
    pub footer_packs_scanned: u64,
    pub legacy_raw_packs_seen: u64,
    pub duplicate_entries_skipped: u64,
    pub pins_restored: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolMirrorRebuildReport {
    pub recovery_dir: PathBuf,
    pub catalog_path: PathBuf,
    pub manifest_sha256: String,
    pub delete_protection_restored: bool,
    pub catalog_pins_restored: u64,
    pub catalog_stored_locations: u64,
    pub cross_member_duplicates_resolved: u64,
    pub members: Vec<PoolMirrorMemberRebuildSummary>,
    pub member_rebuild_ms: u64,
    pub catalog_rebuild_ms: u64,
    pub validation_ms: u64,
    pub total_elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecoverySnapshotManifest {
    schema: String,
    #[serde(default)]
    started_at_unix_secs: Option<u64>,
    created_at_unix_secs: u64,
    catalog_map_size_bytes: u64,
    manifest_file: String,
    manifest_sha256: String,
    manifest_generation: u64,
    delete_protection_file: Option<String>,
    delete_protection_sha256: Option<String>,
    catalog_pins_file: Option<String>,
    catalog_pins_sha256: Option<String>,
    catalog_pin_count: u64,
    members: Vec<PoolMirrorMemberExportSummary>,
}

struct HashingFileWriter {
    writer: Option<BufWriter<File>>,
    hasher: Sha256,
    bytes_written: u64,
    temp_path: PathBuf,
    final_path: PathBuf,
}

impl HashingFileWriter {
    fn create(dir: &Path, filename: &str) -> Result<Self, StoreError> {
        let final_path = dir.join(filename);
        let temp_path = dir.join(format!(".{filename}.tmp.{}", std::process::id()));
        let file = File::create(&temp_path).map_err(StoreError::Io)?;
        Ok(Self {
            writer: Some(BufWriter::with_capacity(STREAM_BUF_BYTES, file)),
            hasher: Sha256::new(),
            bytes_written: 0,
            temp_path,
            final_path,
        })
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
        self.writer
            .as_mut()
            .expect("hashing writer open")
            .write_all(bytes)
            .map_err(StoreError::Io)?;
        self.hasher.update(bytes);
        self.bytes_written = self
            .bytes_written
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| StoreError::Other("recovery file size overflow".into()))?;
        Ok(())
    }

    fn finish_with_trailing_digest(mut self) -> Result<(String, u64), StoreError> {
        let content_digest: [u8; 32] = self.hasher.clone().finalize().into();
        self.write_all(&content_digest)?;
        self.finish_raw()
    }

    fn finish_raw(mut self) -> Result<(String, u64), StoreError> {
        let mut writer = self.writer.take().expect("hashing writer open");
        writer.flush().map_err(StoreError::Io)?;
        let file = writer
            .into_inner()
            .map_err(|error| StoreError::Io(error.into_error()))?;
        file.sync_all().map_err(StoreError::Io)?;
        drop(file);
        external_file::publish(&self.temp_path, &self.final_path, true).map_err(StoreError::Io)?;
        let full_digest: [u8; 32] = self.hasher.clone().finalize().into();
        Ok((to_hex(&full_digest), self.bytes_written))
    }
}

impl Drop for HashingFileWriter {
    fn drop(&mut self) {
        self.writer = None;
        if self.temp_path.exists() {
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

fn write_atomic_bytes(dir: &Path, filename: &str, bytes: &[u8]) -> Result<String, StoreError> {
    let mut writer = HashingFileWriter::create(dir, filename)?;
    writer.write_all(bytes)?;
    let (digest, _) = writer.finish_raw()?;
    Ok(digest)
}

fn sync_dir(path: &Path) -> Result<(), StoreError> {
    #[cfg(not(windows))]
    {
        File::open(path)
            .map_err(StoreError::Io)?
            .sync_all()
            .map_err(StoreError::Io)?;
    }
    #[cfg(windows)]
    {
        let _ = path;
    }
    Ok(())
}

fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), StoreError> {
    let mut file = File::open(path).map_err(|error| {
        StoreError::Other(format!(
            "open mirror recovery file {}: {error}",
            path.display()
        ))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    loop {
        let read = file.read(&mut buf).map_err(StoreError::Io)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let actual_digest: [u8; 32] = hasher.finalize().into();
    let actual_hex = to_hex(&actual_digest);
    if actual_hex != expected_hex {
        return Err(StoreError::Other(format!(
            "mirror recovery file {} SHA-256 mismatch: expected {expected_hex}, found {actual_hex}",
            path.display()
        )));
    }
    Ok(())
}

fn open_coherent_ro_txns(
    env: &ManagedEnv,
    concurrency: usize,
) -> Result<Vec<RoTxn<'static>>, StoreError> {
    let raw_env = heed::Env::clone(env);
    for _ in 0..SNAPSHOT_OPEN_ATTEMPTS {
        let txns = hashtree_core::lmdb_runtime::with_lmdb_lock_acquisition(|| {
            (0..concurrency)
                .map(|_| raw_env.clone().static_read_txn())
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(map_heed)?;
        let snapshot_id = txns[0].id();
        if txns.iter().all(|txn| txn.id() == snapshot_id) {
            return Ok(txns);
        }
        drop(txns);
        thread::yield_now();
    }
    Err(StoreError::Other(format!(
        "could not open {concurrency} coherent read-only LMDB transactions on one snapshot"
    )))
}

fn hash_prefix_range_bounds(range: u16) -> (Hash, Option<Hash>) {
    let mut start = [0u8; 32];
    start[0] = (range >> 4) as u8;
    start[1] = ((range & 0x0F) << 4) as u8;
    let next = range + 1;
    if next >= PARALLEL_SCAN_RANGES {
        (start, None)
    } else {
        let mut end = [0u8; 32];
        end[0] = (next >> 4) as u8;
        end[1] = ((next & 0x0F) << 4) as u8;
        (start, Some(end))
    }
}

fn scan_concurrency() -> usize {
    thread::available_parallelism()
        .map(|n| n.get().clamp(2, PARALLEL_SCAN_WORKERS))
        .unwrap_or(8)
}

/// Export a strictly read-only, SHA-256 verified mirror recovery snapshot for a `PoolStore`.
///
/// The snapshot captures exact catalog manifest bytes, optional delete-protection record,
/// optional catalog pins, parallel prefix-sharded locator snapshots for selected external-backed
/// members, and LMDB-transaction-stamped catalog-key snapshots for non-snapshotted intact members
/// so empty-SSD rebuilds stream sequentially instead of chasing random HDD B-tree pointers.
pub fn export_pool_mirror_recovery<P: AsRef<Path>, Q: AsRef<Path>>(
    catalog_path: P,
    recovery_dir: Q,
    options: PoolMirrorRecoveryExportOptions,
) -> Result<PoolMirrorRecoveryExportReport, StoreError> {
    let started = Instant::now();
    let started_at_unix_secs = unix_timestamp_now();
    let catalog_path = catalog_path.as_ref();
    let recovery_dir = recovery_dir.as_ref();

    if !catalog_path.join("data.mdb").is_file() {
        return Err(StoreError::Other(format!(
            "pool catalog is missing at {}",
            catalog_path.display()
        )));
    }
    if recovery_dir.join(SNAPSHOT_MANIFEST_FILENAME).exists() {
        return Err(StoreError::Other(format!(
            "refusing to overwrite existing recovery snapshot at {}; export to a fresh directory",
            recovery_dir.display()
        )));
    }
    fs::create_dir_all(recovery_dir).map_err(StoreError::Io)?;

    let mut env_options = ManagedEnv::read_only_options(catalog_path).map_err(map_heed)?;
    env_options
        .max_dbs(CATALOG_DATABASES)
        .max_readers(CATALOG_MAX_READERS);
    unsafe {
        env_options.flags(EnvFlags::NO_READ_AHEAD);
    }
    let catalog_env = unsafe { ManagedEnv::open(&env_options, catalog_path) }.map_err(|error| {
        StoreError::Other(format!(
            "open read-only pool catalog {}: {error}",
            catalog_path.display()
        ))
    })?;
    let catalog_map_size_bytes = catalog_env.info().map_size as u64;

    let (manifest_bytes, manifest, delete_protection_bytes, catalog_pins, locations_db) = {
        let rtxn = catalog_env.read_txn().map_err(map_heed)?;
        let manifest_db: Database<Bytes, Bytes> = catalog_env
            .open_database(&rtxn, Some("manifest"))
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other("pool manifest database is missing".into()))?;
        let locations_db: Database<Bytes, Bytes> = catalog_env
            .open_database(&rtxn, Some("locations"))
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other("pool locations database is missing".into()))?;
        let pins_db: Option<Database<Bytes, Bytes>> = catalog_env
            .open_database(&rtxn, Some("pins"))
            .map_err(map_heed)?;

        let manifest_bytes = manifest_db
            .get(&rtxn, MANIFEST_KEY)
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other("pool manifest is missing".into()))?
            .to_vec();
        let manifest = decode_manifest(&manifest_bytes)?;

        let delete_protection_bytes = match manifest_db
            .get(&rtxn, DELETE_PROTECTION_KEY)
            .map_err(map_heed)?
        {
            Some(bytes) => {
                delete_protection::decode_status(bytes)?;
                Some(bytes.to_vec())
            }
            None => None,
        };

        let mut catalog_pins = Vec::new();
        if let Some(pins_db) = pins_db {
            for item in pins_db.iter(&rtxn).map_err(map_heed)? {
                let (key, value) = item.map_err(map_heed)?;
                let hash: Hash = key
                    .try_into()
                    .map_err(|_| StoreError::Other("invalid catalog pin hash key".into()))?;
                let count = decode_pin_count(value)?;
                if count > 0 {
                    catalog_pins.push((hash, count));
                }
            }
        }
        rtxn.commit().map_err(map_heed)?;
        (
            manifest_bytes,
            manifest,
            delete_protection_bytes,
            catalog_pins,
            locations_db,
        )
    };

    let mut selected_members = HashSet::new();
    if options.snapshot_members.is_empty() {
        for member in &manifest.members {
            if member.config.external_blob_dir.is_some() {
                selected_members.insert(member.id);
            }
        }
    } else {
        let manifest_ids: HashSet<PoolMemberId> =
            manifest.members.iter().map(|member| member.id).collect();
        for id in &options.snapshot_members {
            if !manifest_ids.contains(id) {
                return Err(StoreError::Other(format!(
                    "requested snapshot member {id} is not present in pool manifest"
                )));
            }
            if !selected_members.insert(*id) {
                return Err(StoreError::Other(format!(
                    "duplicate requested snapshot member {id}"
                )));
            }
        }
    }

    let manifest_sha256 = write_atomic_bytes(recovery_dir, RAW_MANIFEST_FILENAME, &manifest_bytes)?;
    let (delete_protection_file, delete_protection_sha256) = match delete_protection_bytes {
        Some(bytes) => {
            let digest = write_atomic_bytes(recovery_dir, DELETE_PROTECTION_FILENAME, &bytes)?;
            (Some(DELETE_PROTECTION_FILENAME.to_string()), Some(digest))
        }
        None => (None, None),
    };

    let (catalog_pins_file, catalog_pins_sha256) = if catalog_pins.is_empty() {
        (None, None)
    } else {
        let mut writer = HashingFileWriter::create(recovery_dir, CATALOG_PINS_FILENAME)?;
        writer.write_all(CATALOG_PINS_MAGIC)?;
        writer.write_all(&(catalog_pins.len() as u64).to_le_bytes())?;
        for (hash, count) in &catalog_pins {
            writer.write_all(hash)?;
            writer.write_all(&count.to_le_bytes())?;
        }
        let (digest, _) = writer.finish_with_trailing_digest()?;
        (Some(CATALOG_PINS_FILENAME.to_string()), Some(digest))
    };

    // Export txn-stamped sequential catalog-keys snapshots for intact (non-selected) members
    // directly from the catalog's `locations` B-tree in parallel so empty-SSD rebuilds avoid
    // random HDD B-tree seeks on frozen/static HDD members.
    let intact_members: Vec<&super::MemberRecord> = manifest
        .members
        .iter()
        .filter(|m| !selected_members.contains(&m.id))
        .collect();
    let intact_catalog_keys = if intact_members.is_empty() {
        HashMap::new()
    } else {
        export_intact_members_catalog_keys(
            &catalog_env,
            locations_db,
            &intact_members,
            &options.member_path_overrides,
            recovery_dir,
        )?
    };
    drop(catalog_env);

    let mut member_summaries = Vec::with_capacity(manifest.members.len());
    for member in &manifest.members {
        if selected_members.contains(&member.id) {
            let member_read_path = options
                .member_path_overrides
                .get(&member.id)
                .map(PathBuf::as_path)
                .unwrap_or(member.config.path.as_path());
            let summary = export_member_locators_parallel(member, member_read_path, recovery_dir)?;
            member_summaries.push(summary);
        } else if let Some(ck) = intact_catalog_keys.get(&member.id) {
            member_summaries.push(PoolMirrorMemberExportSummary {
                id: member.id,
                state: member.state,
                path: member.config.path.clone(),
                map_size_bytes: member.config.map_size_bytes,
                external_blob_dir: member.config.external_blob_dir.clone(),
                external_blob_min_bytes: member.config.external_blob_min_bytes,
                locator_file: None,
                locator_sha256: None,
                locator_file_bytes: 0,
                known_packs_file: None,
                known_packs_sha256: None,
                catalog_keys_file: Some(ck.filename.clone()),
                catalog_keys_sha256: Some(ck.sha256.clone()),
                catalog_keys_file_bytes: ck.file_bytes,
                catalog_keys_last_txn_id: Some(ck.last_txn_id),
                catalog_keys_last_page_number: Some(ck.last_page_number),
                catalog_keys_member_metadata_count: Some(ck.member_metadata_count),
                blob_count: ck.blob_count,
                total_bytes: ck.total_bytes,
                packed_blob_count: 0,
                loose_blob_count: 0,
                inline_blob_count: 0,
                pack_count: 0,
                pin_count: 0,
            });
        } else {
            member_summaries.push(PoolMirrorMemberExportSummary {
                id: member.id,
                state: member.state,
                path: member.config.path.clone(),
                map_size_bytes: member.config.map_size_bytes,
                external_blob_dir: member.config.external_blob_dir.clone(),
                external_blob_min_bytes: member.config.external_blob_min_bytes,
                locator_file: None,
                locator_sha256: None,
                locator_file_bytes: 0,
                known_packs_file: None,
                known_packs_sha256: None,
                catalog_keys_file: None,
                catalog_keys_sha256: None,
                catalog_keys_file_bytes: 0,
                catalog_keys_last_txn_id: None,
                catalog_keys_last_page_number: None,
                catalog_keys_member_metadata_count: None,
                blob_count: 0,
                total_bytes: 0,
                packed_blob_count: 0,
                loose_blob_count: 0,
                inline_blob_count: 0,
                pack_count: 0,
                pin_count: 0,
            });
        }
    }

    let created_at_unix_secs = unix_timestamp_now();
    let snapshot_manifest = RecoverySnapshotManifest {
        schema: SNAPSHOT_SCHEMA.to_string(),
        started_at_unix_secs: Some(started_at_unix_secs),
        created_at_unix_secs,
        catalog_map_size_bytes,
        manifest_file: RAW_MANIFEST_FILENAME.to_string(),
        manifest_sha256: manifest_sha256.clone(),
        manifest_generation: manifest.generation,
        delete_protection_file,
        delete_protection_sha256: delete_protection_sha256.clone(),
        catalog_pins_file,
        catalog_pins_sha256,
        catalog_pin_count: catalog_pins.len() as u64,
        members: member_summaries.clone(),
    };
    let snapshot_json = serde_json::to_vec_pretty(&snapshot_manifest).map_err(|error| {
        StoreError::Other(format!("encode mirror recovery snapshot json: {error}"))
    })?;
    write_atomic_bytes(recovery_dir, SNAPSHOT_MANIFEST_FILENAME, &snapshot_json)?;
    sync_dir(recovery_dir)?;

    Ok(PoolMirrorRecoveryExportReport {
        schema: SNAPSHOT_SCHEMA.to_string(),
        recovery_dir: recovery_dir.to_path_buf(),
        created_at_unix_secs,
        catalog_map_size_bytes,
        manifest_sha256,
        manifest_generation: manifest.generation,
        delete_protection_sha256,
        catalog_pin_count: catalog_pins.len() as u64,
        members: member_summaries,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

struct IntactCatalogKeysExport {
    filename: String,
    sha256: String,
    file_bytes: u64,
    last_txn_id: u64,
    last_page_number: u64,
    member_metadata_count: u64,
    blob_count: u64,
    total_bytes: u64,
}

fn read_member_lmdb_stamp(path: &Path, id: PoolMemberId) -> Result<(u64, u64, u64), StoreError> {
    verify_member_path(path, MEMBER_MARKER_NAME, id)?;
    let mut opts = ManagedEnv::read_only_options(path).map_err(map_heed)?;
    opts.max_dbs(DATABASE_COUNT)
        .max_readers(DEFAULT_MAX_READERS);
    unsafe {
        opts.flags(EnvFlags::NO_READ_AHEAD);
    }
    let env = unsafe { ManagedEnv::open(&opts, path) }.map_err(map_heed)?;
    let info = env.info();
    let rtxn = env.read_txn().map_err(map_heed)?;
    let metadata: Database<Bytes, Bytes> = env
        .open_database(&rtxn, Some("metadata"))
        .map_err(map_heed)?
        .ok_or_else(|| StoreError::Other(format!("member {id} missing metadata DB")))?;
    let count = metadata.len(&rtxn).map_err(map_heed)?;
    rtxn.commit().map_err(map_heed)?;
    drop(env);
    Ok((info.last_txn_id as u64, info.last_page_number as u64, count))
}

fn export_intact_members_catalog_keys(
    catalog_env: &ManagedEnv,
    locations_db: Database<Bytes, Bytes>,
    intact_members: &[&super::MemberRecord],
    member_path_overrides: &HashMap<PoolMemberId, PathBuf>,
    recovery_dir: &Path,
) -> Result<HashMap<PoolMemberId, IntactCatalogKeysExport>, StoreError> {
    struct TargetState {
        filename: String,
        writer: Option<HashingFileWriter>,
        last_txn_id: u64,
        last_page_number: u64,
        expected_count: u64,
        written_count: u64,
        total_bytes: u64,
        eligible: bool,
    }

    let mut targets = HashMap::<PoolMemberId, TargetState>::new();
    for member in intact_members {
        let read_path = member_path_overrides
            .get(&member.id)
            .map(PathBuf::as_path)
            .unwrap_or(member.config.path.as_path());
        if !read_path.join("data.mdb").is_file() {
            continue;
        }
        let (last_txn_id, last_page_number, expected_count) =
            read_member_lmdb_stamp(read_path, member.id)?;
        let filename = format!("member-{}-catalog-keys-v1.bin", member.id);
        let mut writer = HashingFileWriter::create(recovery_dir, &filename)?;
        writer.write_all(CATALOG_KEYS_MAGIC)?;
        writer.write_all(&CATALOG_KEYS_VERSION.to_le_bytes())?;
        writer.write_all(member.id.as_bytes())?;
        writer.write_all(&last_txn_id.to_le_bytes())?;
        writer.write_all(&last_page_number.to_le_bytes())?;
        targets.insert(
            member.id,
            TargetState {
                filename,
                writer: Some(writer),
                last_txn_id,
                last_page_number,
                expected_count,
                written_count: 0,
                total_bytes: 0,
                eligible: true,
            },
        );
    }
    if targets.is_empty() {
        return Ok(HashMap::new());
    }

    let target_ids: Arc<HashSet<PoolMemberId>> = Arc::new(targets.keys().copied().collect());
    let concurrency = scan_concurrency();
    let txns = open_coherent_ro_txns(catalog_env, concurrency)?;
    let (task_tx, task_rx) = mpsc::sync_channel::<u16>(PARALLEL_SCAN_WINDOW);
    let task_rx = Arc::new(Mutex::new(task_rx));
    let (result_tx, result_rx) = mpsc::channel::<(
        u16,
        Result<(Vec<(PoolMemberId, Hash, u64)>, HashSet<PoolMemberId>), StoreError>,
    )>();
    let cancelled = Arc::new(AtomicBool::new(false));

    let mut workers = Vec::with_capacity(concurrency);
    for (idx, txn) in txns.into_iter().enumerate() {
        let task_rx = Arc::clone(&task_rx);
        let result_tx = result_tx.clone();
        let target_ids = Arc::clone(&target_ids);
        let cancelled = Arc::clone(&cancelled);
        let worker = thread::Builder::new()
            .name(format!("pool-ckeys-export-{idx}"))
            .spawn(move || {
                loop {
                    if cancelled.load(AtomicOrdering::Acquire) {
                        break;
                    }
                    let range = {
                        let rx = task_rx.lock().unwrap_or_else(|e| e.into_inner());
                        match rx.recv() {
                            Ok(r) => r,
                            Err(_) => break,
                        }
                    };
                    let res = (|| -> Result<(Vec<(PoolMemberId, Hash, u64)>, HashSet<PoolMemberId>), StoreError> {
                        let (start, end) = hash_prefix_range_bounds(range);
                        let iter = match end {
                            Some(end_hash) => locations_db
                                .range(&txn, &(Bound::Included(start.as_slice()), Bound::Excluded(end_hash.as_slice())))
                                .map_err(map_heed)?,
                            None => locations_db
                                .range(&txn, &(Bound::Included(start.as_slice()), Bound::Unbounded))
                                .map_err(map_heed)?,
                        };
                        let mut rows = Vec::new();
                        let mut ineligible = HashSet::new();
                        for item in iter {
                            let (k, v) = item.map_err(map_heed)?;
                            let hash: Hash = k.try_into().map_err(|_| {
                                StoreError::Other("invalid catalog location hash key".into())
                            })?;
                            match LocationRecord::decode(v)? {
                                LocationRecord::Stored { member, size } => {
                                    if target_ids.contains(&member) {
                                        rows.push((member, hash, size));
                                    }
                                }
                                LocationRecord::Pending { .. } => {
                                    // Uncommitted Pending records are not part of committed Stored
                                    // locations and are ignored by ReadOnlyPoolStore audits.
                                }
                                LocationRecord::Moving { source, target, .. } => {
                                    if target_ids.contains(&source) {
                                        ineligible.insert(source);
                                    }
                                    if target_ids.contains(&target) {
                                        ineligible.insert(target);
                                    }
                                }
                            }
                        }
                        Ok((rows, ineligible))
                    })();
                    let is_err = res.is_err();
                    let _ = result_tx.send((range, res));
                    if is_err {
                        break;
                    }
                }
            })
            .map_err(StoreError::Io)?;
        workers.push(worker);
    }
    drop(result_tx);

    let mut next_schedule = 0u16;
    let mut next_emit = 0u16;
    let mut in_flight = 0usize;
    let mut pending =
        BTreeMap::<u16, (Vec<(PoolMemberId, Hash, u64)>, HashSet<PoolMemberId>)>::new();
    let started = Instant::now();
    let mut last_progress = Instant::now();
    let mut total_emitted = 0u64;

    let mut run_result: Result<(), StoreError> = Ok(());
    'outer: while next_emit < PARALLEL_SCAN_RANGES {
        while in_flight + pending.len() < PARALLEL_SCAN_WINDOW
            && next_schedule < PARALLEL_SCAN_RANGES
        {
            if task_tx.send(next_schedule).is_err() {
                run_result = Err(StoreError::Other(
                    "catalog-keys export worker stopped early".into(),
                ));
                break 'outer;
            }
            next_schedule += 1;
            in_flight += 1;
        }
        let (range, res) = match result_rx.recv() {
            Ok(v) => v,
            Err(_) => {
                run_result = Err(StoreError::Other(
                    "catalog-keys export worker channel closed unexpectedly".into(),
                ));
                break 'outer;
            }
        };
        in_flight -= 1;
        match res {
            Ok(data) => {
                pending.insert(range, data);
            }
            Err(err) => {
                run_result = Err(err);
                break 'outer;
            }
        }
        while let Some((rows, ineligible)) = pending.remove(&next_emit) {
            for id in ineligible {
                if let Some(t) = targets.get_mut(&id) {
                    t.eligible = false;
                    t.writer = None;
                }
            }
            for (member_id, hash, size) in rows {
                if let Some(t) = targets.get_mut(&member_id) {
                    if let Some(writer) = t.writer.as_mut() {
                        if let Err(err) = writer
                            .write_all(&hash)
                            .and_then(|_| writer.write_all(&size.to_le_bytes()))
                        {
                            run_result = Err(err);
                            break 'outer;
                        }
                        t.written_count += 1;
                        t.total_bytes = t.total_bytes.saturating_add(size);
                        total_emitted += 1;
                    }
                }
            }
            next_emit += 1;
            if last_progress.elapsed() >= Duration::from_secs(10) {
                eprintln!(
                    "Pool mirror catalog-keys export: range {next_emit}/{PARALLEL_SCAN_RANGES}, {total_emitted} intact keys in {} s",
                    started.elapsed().as_secs()
                );
                last_progress = Instant::now();
            }
        }
    }

    cancelled.store(true, AtomicOrdering::Release);
    drop(task_tx);
    for w in workers {
        let _ = w.join();
    }
    run_result?;

    let mut exported = HashMap::new();
    for (id, mut state) in targets {
        if !state.eligible {
            eprintln!(
                "Pool mirror catalog-keys export ({id}): skipped because active Moving records referenced this member"
            );
            state.writer = None;
            continue;
        }
        // Re-verify member stamp didn't change during catalog scan!
        let member_path = member_path_overrides
            .get(&id)
            .map(PathBuf::as_path)
            .unwrap_or_else(|| {
                intact_members
                    .iter()
                    .find(|m| m.id == id)
                    .unwrap()
                    .config
                    .path
                    .as_path()
            });
        let (post_txn, post_page, post_count) = read_member_lmdb_stamp(member_path, id)?;
        if post_txn != state.last_txn_id
            || post_page != state.last_page_number
            || post_count != state.expected_count
        {
            eprintln!(
                "Pool mirror catalog-keys export ({id}): skipped because intact member mutated during export"
            );
            state.writer = None;
            continue;
        }
        if state.written_count != state.expected_count {
            eprintln!(
                "Pool mirror catalog-keys export ({id}): exported {} committed catalog locations (member metadata has {} rows; member LMDB stamp unchanged at txn {})",
                state.written_count, state.expected_count, state.last_txn_id
            );
        }
        if let Some(mut writer) = state.writer.take() {
            writer.write_all(CATALOG_KEYS_END_MAGIC)?;
            writer.write_all(&state.written_count.to_le_bytes())?;
            writer.write_all(&state.total_bytes.to_le_bytes())?;
            let (sha256, file_bytes) = writer.finish_with_trailing_digest()?;
            exported.insert(
                id,
                IntactCatalogKeysExport {
                    filename: state.filename,
                    sha256,
                    file_bytes,
                    last_txn_id: state.last_txn_id,
                    last_page_number: state.last_page_number,
                    member_metadata_count: state.expected_count,
                    blob_count: state.written_count,
                    total_bytes: state.total_bytes,
                },
            );
        }
    }

    Ok(exported)
}

enum ExportedBlobRow {
    ExternalPack {
        hash: Hash,
        pack_name: String,
        offset: u64,
        len: u64,
    },
    LooseExternal {
        hash: Hash,
        len: u64,
    },
    Inline {
        hash: Hash,
        bytes: Vec<u8>,
    },
}

fn export_member_locators_parallel(
    member: &super::MemberRecord,
    member_read_path: &Path,
    recovery_dir: &Path,
) -> Result<PoolMirrorMemberExportSummary, StoreError> {
    verify_member_path(member_read_path, MEMBER_MARKER_NAME, member.id)?;
    if !member_read_path.join("data.mdb").is_file() {
        return Err(StoreError::Other(format!(
            "pool member {} LMDB is missing at {}",
            member.id,
            member_read_path.display()
        )));
    }

    let mut env_options = ManagedEnv::read_only_options(member_read_path).map_err(map_heed)?;
    env_options
        .max_dbs(DATABASE_COUNT)
        .max_readers(DEFAULT_MAX_READERS);
    unsafe {
        // B-tree leaf pages in hash-ordered LMDBs are physically scattered; NO_READ_AHEAD avoids
        // 32x read amplification while parallel prefix workers saturate NVMe/RAID1 IOPS.
        env_options.flags(EnvFlags::NO_READ_AHEAD);
    }
    let env = unsafe { ManagedEnv::open(&env_options, member_read_path) }.map_err(|error| {
        StoreError::Other(format!(
            "open read-only pool member {} at {}: {error}",
            member.id,
            member_read_path.display()
        ))
    })?;

    let (blobs_db, metadata_db, pins_db) = {
        let rtxn = env.read_txn().map_err(map_heed)?;
        let blobs: Database<Bytes, Bytes> = env
            .open_database(&rtxn, Some("blobs"))
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other(format!("member {} missing blobs DB", member.id)))?;
        let metadata: Database<Bytes, Bytes> = env
            .open_database(&rtxn, Some("metadata"))
            .map_err(map_heed)?
            .ok_or_else(|| {
                StoreError::Other(format!("member {} missing metadata DB", member.id))
            })?;
        let pins: Database<Bytes, Bytes> = env
            .open_database(&rtxn, Some("pins"))
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other(format!("member {} missing pins DB", member.id)))?;
        rtxn.commit().map_err(map_heed)?;
        (blobs, metadata, pins)
    };

    let concurrency = scan_concurrency();
    // Open concurrency + 1 coherent read transactions so we also read `pins` from the exact
    // same MVCC snapshot as `blobs`.
    let mut txns = open_coherent_ro_txns(&env, concurrency + 1)?;
    let pins_txn = txns.pop().unwrap();

    let mut member_pins = Vec::new();
    for item in pins_db.iter(&pins_txn).map_err(map_heed)? {
        let (key, value) = item.map_err(map_heed)?;
        let hash: Hash = key
            .try_into()
            .map_err(|_| StoreError::Other("invalid member pin hash key".into()))?;
        let count = LmdbBlobStore::decode_pin_count(value)?;
        if count > 0 {
            member_pins.push((hash, count));
        }
    }
    drop(pins_txn);

    let (task_tx, task_rx) = mpsc::sync_channel::<u16>(PARALLEL_SCAN_WINDOW);
    let task_rx = Arc::new(Mutex::new(task_rx));
    let (result_tx, result_rx) = mpsc::channel::<(u16, Result<Vec<ExportedBlobRow>, StoreError>)>();
    let cancelled = Arc::new(AtomicBool::new(false));

    let mut workers = Vec::with_capacity(concurrency);
    for (idx, txn) in txns.into_iter().enumerate() {
        let task_rx = Arc::clone(&task_rx);
        let result_tx = result_tx.clone();
        let cancelled = Arc::clone(&cancelled);
        let worker = thread::Builder::new()
            .name(format!("pool-loc-export-{idx}"))
            .spawn(move || loop {
                if cancelled.load(AtomicOrdering::Acquire) {
                    break;
                }
                let range = {
                    let rx = task_rx.lock().unwrap_or_else(|e| e.into_inner());
                    match rx.recv() {
                        Ok(r) => r,
                        Err(_) => break,
                    }
                };
                let res = (|| -> Result<Vec<ExportedBlobRow>, StoreError> {
                    let (start, end) = hash_prefix_range_bounds(range);
                    let iter = match end {
                        Some(end_hash) => blobs_db
                            .range(
                                &txn,
                                &(
                                    Bound::Included(start.as_slice()),
                                    Bound::Excluded(end_hash.as_slice()),
                                ),
                            )
                            .map_err(map_heed)?,
                        None => blobs_db
                            .range(&txn, &(Bound::Included(start.as_slice()), Bound::Unbounded))
                            .map_err(map_heed)?,
                    };
                    let mut rows = Vec::new();
                    for item in iter {
                        let (blob_key, blob_val) = item.map_err(map_heed)?;
                        let hash: Hash = blob_key.try_into().map_err(|_| {
                            StoreError::Other("pool member contains invalid hash key length".into())
                        })?;
                        if LmdbBlobStore::is_external_blob_ref_value(&hash, blob_val) {
                            let meta_val = metadata_db
                                .get(&txn, &hash)
                                .map_err(map_heed)?
                                .ok_or_else(|| {
                                    StoreError::Other(format!(
                                        "loose external blob {} is missing metadata row",
                                        to_hex(&hash)
                                    ))
                                })?;
                            let meta = LmdbBlobStore::decode_blob_meta(meta_val)?;
                            rows.push(ExportedBlobRow::LooseExternal {
                                hash,
                                len: meta.size,
                            });
                        } else if let Some(pack_ref) =
                            LmdbBlobStore::decode_external_pack_ref(blob_val)?
                        {
                            rows.push(ExportedBlobRow::ExternalPack {
                                hash,
                                pack_name: pack_ref.name,
                                offset: pack_ref.offset,
                                len: pack_ref.len,
                            });
                        } else {
                            rows.push(ExportedBlobRow::Inline {
                                hash,
                                bytes: blob_val.to_vec(),
                            });
                        }
                    }
                    Ok(rows)
                })();
                let is_err = res.is_err();
                let _ = result_tx.send((range, res));
                if is_err {
                    break;
                }
            })
            .map_err(StoreError::Io)?;
        workers.push(worker);
    }
    drop(result_tx);

    let filename = format!("member-{}-legacy-locators-v1.bin", member.id);
    let mut writer = HashingFileWriter::create(recovery_dir, &filename)?;
    writer.write_all(LOCATOR_MAGIC)?;
    writer.write_all(&LOCATOR_VERSION.to_le_bytes())?;
    writer.write_all(member.id.as_bytes())?;

    let mut pack_ids = HashMap::<String, u32>::new();
    let mut blob_count = 0u64;
    let mut total_bytes = 0u64;
    let mut packed_blob_count = 0u64;
    let mut loose_blob_count = 0u64;
    let mut inline_blob_count = 0u64;

    let mut next_schedule = 0u16;
    let mut next_emit = 0u16;
    let mut in_flight = 0usize;
    let mut pending = BTreeMap::<u16, Vec<ExportedBlobRow>>::new();
    let started = Instant::now();
    let mut last_progress = Instant::now();

    let mut run_result: Result<(), StoreError> = Ok(());
    'outer: while next_emit < PARALLEL_SCAN_RANGES {
        while in_flight + pending.len() < PARALLEL_SCAN_WINDOW
            && next_schedule < PARALLEL_SCAN_RANGES
        {
            if task_tx.send(next_schedule).is_err() {
                run_result = Err(StoreError::Other(
                    "locator export worker stopped early".into(),
                ));
                break 'outer;
            }
            next_schedule += 1;
            in_flight += 1;
        }
        let (range, res) = match result_rx.recv() {
            Ok(v) => v,
            Err(_) => {
                run_result = Err(StoreError::Other(
                    "locator export worker channel closed unexpectedly".into(),
                ));
                break 'outer;
            }
        };
        in_flight -= 1;
        match res {
            Ok(rows) => {
                pending.insert(range, rows);
            }
            Err(err) => {
                run_result = Err(err);
                break 'outer;
            }
        }
        while let Some(rows) = pending.remove(&next_emit) {
            for row in rows {
                let write_res: Result<(), StoreError> = (|| {
                    match row {
                        ExportedBlobRow::ExternalPack {
                            hash,
                            pack_name,
                            offset,
                            len,
                        } => {
                            let pack_id = match pack_ids.get(&pack_name) {
                                Some(&id) => id,
                                None => {
                                    let id = u32::try_from(pack_ids.len()).map_err(|_| {
                                        StoreError::Other("pack table exceeds u32 capacity".into())
                                    })?;
                                    let name_bytes = pack_name.as_bytes();
                                    let name_len =
                                        u16::try_from(name_bytes.len()).map_err(|_| {
                                            StoreError::Other("pack name exceeds u16 length".into())
                                        })?;
                                    writer.write_all(&[TAG_PACK_DEF])?;
                                    writer.write_all(&id.to_le_bytes())?;
                                    writer.write_all(&name_len.to_le_bytes())?;
                                    writer.write_all(name_bytes)?;
                                    pack_ids.insert(pack_name, id);
                                    id
                                }
                            };
                            writer.write_all(&[TAG_EXTERNAL_PACK])?;
                            writer.write_all(&hash)?;
                            writer.write_all(&pack_id.to_le_bytes())?;
                            writer.write_all(&offset.to_le_bytes())?;
                            writer.write_all(&len.to_le_bytes())?;
                            packed_blob_count += 1;
                            total_bytes = total_bytes.checked_add(len).ok_or_else(|| {
                                StoreError::Other("member total byte count overflow".into())
                            })?;
                        }
                        ExportedBlobRow::LooseExternal { hash, len } => {
                            writer.write_all(&[TAG_LOOSE_EXTERNAL])?;
                            writer.write_all(&hash)?;
                            writer.write_all(&len.to_le_bytes())?;
                            loose_blob_count += 1;
                            total_bytes = total_bytes.checked_add(len).ok_or_else(|| {
                                StoreError::Other("member total byte count overflow".into())
                            })?;
                        }
                        ExportedBlobRow::Inline { hash, bytes } => {
                            let len = bytes.len() as u64;
                            writer.write_all(&[TAG_INLINE_BLOB])?;
                            writer.write_all(&hash)?;
                            writer.write_all(&len.to_le_bytes())?;
                            writer.write_all(&bytes)?;
                            inline_blob_count += 1;
                            total_bytes = total_bytes.checked_add(len).ok_or_else(|| {
                                StoreError::Other("member total byte count overflow".into())
                            })?;
                        }
                    }
                    blob_count += 1;
                    Ok(())
                })();
                if let Err(err) = write_res {
                    run_result = Err(err);
                    break 'outer;
                }
            }
            next_emit += 1;
            if last_progress.elapsed() >= Duration::from_secs(10) {
                eprintln!(
                    "Pool mirror export ({}): range {next_emit}/{PARALLEL_SCAN_RANGES}, {blob_count} blobs ({} packs) in {} s",
                    member.id,
                    pack_ids.len(),
                    started.elapsed().as_secs()
                );
                last_progress = Instant::now();
            }
        }
    }

    cancelled.store(true, AtomicOrdering::Release);
    drop(task_tx);
    for w in workers {
        let _ = w.join();
    }
    drop(env);
    run_result?;

    let pin_count = member_pins.len() as u64;
    writer.write_all(&[TAG_PINS_SECTION])?;
    writer.write_all(&pin_count.to_le_bytes())?;
    for (hash, count) in &member_pins {
        writer.write_all(hash)?;
        writer.write_all(&count.to_le_bytes())?;
    }

    let pack_count = u32::try_from(pack_ids.len())
        .map_err(|_| StoreError::Other("pack count exceeds u32".into()))?;
    writer.write_all(&[TAG_END_OF_STREAM])?;
    writer.write_all(&blob_count.to_le_bytes())?;
    writer.write_all(&total_bytes.to_le_bytes())?;
    writer.write_all(&pack_count.to_le_bytes())?;

    let (locator_sha256, locator_file_bytes) = writer.finish_with_trailing_digest()?;

    let (known_packs_file, known_packs_sha256) = if pack_ids.is_empty() {
        (None, None)
    } else {
        let kp_filename = format!("member-{}-known-packs-v1.bin", member.id);
        let mut kp_writer = HashingFileWriter::create(recovery_dir, &kp_filename)?;
        kp_writer.write_all(KNOWN_PACKS_MAGIC)?;
        kp_writer.write_all(&pack_count.to_le_bytes())?;
        let mut sorted_names: Vec<&str> = pack_ids.keys().map(String::as_str).collect();
        sorted_names.sort_unstable();
        for name in sorted_names {
            let bytes = name.as_bytes();
            let name_len = u16::try_from(bytes.len())
                .map_err(|_| StoreError::Other("pack name exceeds u16".into()))?;
            kp_writer.write_all(&name_len.to_le_bytes())?;
            kp_writer.write_all(bytes)?;
        }
        let (kp_sha, _) = kp_writer.finish_with_trailing_digest()?;
        (Some(kp_filename), Some(kp_sha))
    };

    Ok(PoolMirrorMemberExportSummary {
        id: member.id,
        state: member.state,
        path: member.config.path.clone(),
        map_size_bytes: member.config.map_size_bytes,
        external_blob_dir: member.config.external_blob_dir.clone(),
        external_blob_min_bytes: member.config.external_blob_min_bytes,
        locator_file: Some(filename),
        locator_sha256: Some(locator_sha256),
        locator_file_bytes,
        known_packs_file,
        known_packs_sha256,
        catalog_keys_file: None,
        catalog_keys_sha256: None,
        catalog_keys_file_bytes: 0,
        catalog_keys_last_txn_id: None,
        catalog_keys_last_page_number: None,
        catalog_keys_member_metadata_count: None,
        blob_count,
        total_bytes,
        packed_blob_count,
        loose_blob_count,
        inline_blob_count,
        pack_count,
        pin_count,
    })
}

enum LegacyBlobLocator {
    ExternalPack { pack_id: u32, offset: u64, len: u64 },
    LooseExternal { len: u64 },
    Inline { bytes: Vec<u8> },
}

struct LegacyLocatorReader {
    reader: BufReader<File>,
    hasher: Sha256,
    pack_names: Vec<String>,
    last_hash: Option<Hash>,
    finished_blobs: bool,
    pins: Vec<(Hash, u32)>,
    verified_trailer: bool,
    expected_blob_count: u64,
    expected_total_bytes: u64,
}

impl LegacyLocatorReader {
    fn open(path: &Path, expected_member_id: PoolMemberId) -> Result<Self, StoreError> {
        let file = File::open(path).map_err(|error| {
            StoreError::Other(format!(
                "open legacy locator file {}: {error}",
                path.display()
            ))
        })?;
        let mut reader = Self {
            reader: BufReader::with_capacity(STREAM_BUF_BYTES, file),
            hasher: Sha256::new(),
            pack_names: Vec::new(),
            last_hash: None,
            finished_blobs: false,
            pins: Vec::new(),
            verified_trailer: false,
            expected_blob_count: 0,
            expected_total_bytes: 0,
        };
        let mut header = [0u8; 28];
        reader.read_hashed(&mut header)?;
        if &header[0..8] != LOCATOR_MAGIC {
            return Err(StoreError::Other(format!(
                "invalid legacy locator magic in {}",
                path.display()
            )));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
        if version != LOCATOR_VERSION {
            return Err(StoreError::Other(format!(
                "unsupported legacy locator version {version} in {}",
                path.display()
            )));
        }
        let member_bytes: [u8; 16] = header[12..28].try_into().unwrap();
        if member_bytes != *expected_member_id.as_bytes() {
            return Err(StoreError::Other(format!(
                "legacy locator member id mismatch in {}",
                path.display()
            )));
        }
        Ok(reader)
    }

    fn read_hashed(&mut self, buf: &mut [u8]) -> Result<(), StoreError> {
        self.reader.read_exact(buf).map_err(StoreError::Io)?;
        self.hasher.update(buf);
        Ok(())
    }

    fn read_u8(&mut self) -> Result<u8, StoreError> {
        let mut b = [0u8; 1];
        self.read_hashed(&mut b)?;
        Ok(b[0])
    }

    fn read_u16(&mut self) -> Result<u16, StoreError> {
        let mut b = [0u8; 2];
        self.read_hashed(&mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    fn read_u32(&mut self) -> Result<u32, StoreError> {
        let mut b = [0u8; 4];
        self.read_hashed(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64, StoreError> {
        let mut b = [0u8; 8];
        self.read_hashed(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn read_hash(&mut self) -> Result<Hash, StoreError> {
        let mut h = [0u8; 32];
        self.read_hashed(&mut h)?;
        Ok(h)
    }

    fn pack_name(&self, pack_id: u32) -> Result<&str, StoreError> {
        self.pack_names
            .get(pack_id as usize)
            .map(String::as_str)
            .ok_or_else(|| {
                StoreError::Other(format!(
                    "legacy locator references undefined pack id {pack_id}"
                ))
            })
    }

    fn next_blob(&mut self) -> Result<Option<(Hash, LegacyBlobLocator)>, StoreError> {
        if self.finished_blobs {
            return Ok(None);
        }
        loop {
            let tag = self.read_u8()?;
            match tag {
                TAG_PACK_DEF => {
                    let pack_id = self.read_u32()?;
                    if pack_id as usize != self.pack_names.len() {
                        return Err(StoreError::Other(format!(
                            "out-of-order legacy locator pack definition {pack_id}"
                        )));
                    }
                    let name_len = self.read_u16()? as usize;
                    let mut name_buf = vec![0u8; name_len];
                    self.read_hashed(&mut name_buf)?;
                    let name = String::from_utf8(name_buf).map_err(|_| {
                        StoreError::Other("legacy locator pack name is not UTF-8".into())
                    })?;
                    validate_safe_pack_name(&name)?;
                    self.pack_names.push(name);
                }
                TAG_EXTERNAL_PACK => {
                    let hash = self.read_hash()?;
                    self.check_sorted_hash(hash)?;
                    let pack_id = self.read_u32()?;
                    if (pack_id as usize) >= self.pack_names.len() {
                        return Err(StoreError::Other(format!(
                            "legacy locator references unknown pack id {pack_id}"
                        )));
                    }
                    let offset = self.read_u64()?;
                    let len = self.read_u64()?;
                    return Ok(Some((
                        hash,
                        LegacyBlobLocator::ExternalPack {
                            pack_id,
                            offset,
                            len,
                        },
                    )));
                }
                TAG_LOOSE_EXTERNAL => {
                    let hash = self.read_hash()?;
                    self.check_sorted_hash(hash)?;
                    let len = self.read_u64()?;
                    return Ok(Some((hash, LegacyBlobLocator::LooseExternal { len })));
                }
                TAG_INLINE_BLOB => {
                    let hash = self.read_hash()?;
                    self.check_sorted_hash(hash)?;
                    let len = self.read_u64()?;
                    if len > MAX_INLINE_SNAPSHOT_BLOB_BYTES {
                        return Err(StoreError::Other(format!(
                            "legacy locator inline blob length {len} exceeds safety limit"
                        )));
                    }
                    let mut bytes = vec![0u8; len as usize];
                    self.read_hashed(&mut bytes)?;
                    return Ok(Some((hash, LegacyBlobLocator::Inline { bytes })));
                }
                TAG_PINS_SECTION => {
                    let pin_count = self.read_u64()?;
                    let mut pins = Vec::with_capacity(pin_count.min(1_048_576) as usize);
                    for _ in 0..pin_count {
                        let hash = self.read_hash()?;
                        let count = self.read_u32()?;
                        pins.push((hash, count));
                    }
                    let eos_tag = self.read_u8()?;
                    if eos_tag != TAG_END_OF_STREAM {
                        return Err(StoreError::Other(format!(
                            "expected legacy locator end-of-stream marker, got {eos_tag}"
                        )));
                    }
                    self.expected_blob_count = self.read_u64()?;
                    self.expected_total_bytes = self.read_u64()?;
                    let expected_pack_count = self.read_u32()?;
                    if expected_pack_count as usize != self.pack_names.len() {
                        return Err(StoreError::Other(format!(
                            "legacy locator pack count mismatch: header had {}, trailer claims {expected_pack_count}",
                            self.pack_names.len()
                        )));
                    }
                    let expected_digest: [u8; 32] = self.hasher.clone().finalize().into();
                    let mut trailing_digest = [0u8; 32];
                    self.reader
                        .read_exact(&mut trailing_digest)
                        .map_err(StoreError::Io)?;
                    if trailing_digest != expected_digest {
                        return Err(StoreError::Other(
                            "legacy locator trailing SHA-256 verification failed".into(),
                        ));
                    }
                    let mut extra = [0u8; 1];
                    if self.reader.read(&mut extra).map_err(StoreError::Io)? != 0 {
                        return Err(StoreError::Other(
                            "legacy locator file contains trailing garbage bytes".into(),
                        ));
                    }
                    self.pins = pins;
                    self.finished_blobs = true;
                    self.verified_trailer = true;
                    return Ok(None);
                }
                other => {
                    return Err(StoreError::Other(format!(
                        "unknown legacy locator record tag {other}"
                    )));
                }
            }
        }
    }

    fn check_sorted_hash(&mut self, hash: Hash) -> Result<(), StoreError> {
        if let Some(prev) = self.last_hash {
            if hash <= prev {
                return Err(StoreError::Other(
                    "legacy locator stream hashes are not strictly ascending".into(),
                ));
            }
        }
        self.last_hash = Some(hash);
        Ok(())
    }
}

struct CatalogKeysReader {
    reader: BufReader<File>,
    hasher: Sha256,
    remaining: u64,
    expected_count: u64,
    last_hash: Option<Hash>,
    finished: bool,
}

impl CatalogKeysReader {
    fn open(
        path: &Path,
        expected_member_id: PoolMemberId,
        expected_last_txn_id: u64,
        expected_last_page_number: u64,
        expected_count: u64,
    ) -> Result<Self, StoreError> {
        let file = File::open(path).map_err(|error| {
            StoreError::Other(format!(
                "open catalog-keys file {}: {error}",
                path.display()
            ))
        })?;
        let mut reader = Self {
            reader: BufReader::with_capacity(STREAM_BUF_BYTES, file),
            hasher: Sha256::new(),
            remaining: expected_count,
            expected_count,
            last_hash: None,
            finished: false,
        };
        let mut header = [0u8; 44];
        reader
            .reader
            .read_exact(&mut header)
            .map_err(StoreError::Io)?;
        reader.hasher.update(header);
        if &header[0..8] != CATALOG_KEYS_MAGIC {
            return Err(StoreError::Other(format!(
                "invalid catalog-keys magic in {}",
                path.display()
            )));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
        if version != CATALOG_KEYS_VERSION {
            return Err(StoreError::Other(format!(
                "unsupported catalog-keys version {version} in {}",
                path.display()
            )));
        }
        if &header[12..28] != expected_member_id.as_bytes() {
            return Err(StoreError::Other(format!(
                "catalog-keys member id mismatch in {}",
                path.display()
            )));
        }
        let file_txn = u64::from_le_bytes(header[28..36].try_into().unwrap());
        let file_page = u64::from_le_bytes(header[36..44].try_into().unwrap());
        if file_txn != expected_last_txn_id || file_page != expected_last_page_number {
            return Err(StoreError::Other(format!(
                "catalog-keys LMDB stamp mismatch in {}",
                path.display()
            )));
        }
        Ok(reader)
    }

    fn next_entry(&mut self) -> Result<Option<(Hash, u64)>, StoreError> {
        if self.finished {
            return Ok(None);
        }
        if self.remaining == 0 {
            let mut trailer = [0u8; 24];
            self.reader
                .read_exact(&mut trailer)
                .map_err(StoreError::Io)?;
            self.hasher.update(trailer);
            if &trailer[0..8] != CATALOG_KEYS_END_MAGIC {
                return Err(StoreError::Other(
                    "invalid catalog-keys end-of-stream magic".into(),
                ));
            }
            let count = u64::from_le_bytes(trailer[8..16].try_into().unwrap());
            if count != self.expected_count {
                return Err(StoreError::Other(format!(
                    "catalog-keys count mismatch: expected {}, trailer had {count}",
                    self.expected_count
                )));
            }
            let expected_digest: [u8; 32] = self.hasher.clone().finalize().into();
            let mut actual_digest = [0u8; 32];
            self.reader
                .read_exact(&mut actual_digest)
                .map_err(StoreError::Io)?;
            if actual_digest != expected_digest {
                return Err(StoreError::Other(
                    "catalog-keys trailing SHA-256 verification failed".into(),
                ));
            }
            self.finished = true;
            return Ok(None);
        }
        let mut row = [0u8; 40];
        self.reader.read_exact(&mut row).map_err(StoreError::Io)?;
        self.hasher.update(row);
        let hash: Hash = row[0..32].try_into().unwrap();
        let size = u64::from_le_bytes(row[32..40].try_into().unwrap());
        if let Some(prev) = self.last_hash {
            if hash <= prev {
                return Err(StoreError::Other(
                    "catalog-keys stream hashes are not strictly ascending".into(),
                ));
            }
        }
        self.last_hash = Some(hash);
        self.remaining -= 1;
        Ok(Some((hash, size)))
    }
}

fn validate_safe_pack_name(name: &str) -> Result<(), StoreError> {
    if name.len() < 2
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        || name.starts_with('.')
        || name.contains("..")
    {
        return Err(StoreError::Other(format!(
            "unsafe external pack name: {name:?}"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScannedLocator {
    Pack {
        pack_name_idx: u32,
        offset: u64,
        len: u64,
    },
    Loose {
        len: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScannedBlobEntry {
    hash: Hash,
    locator: ScannedLocator,
}

struct ScannedExternalDir {
    pack_names: Vec<String>,
    pack_lengths: HashMap<String, u64>,
    entries: Vec<ScannedBlobEntry>,
    footer_packs_scanned: u64,
    legacy_raw_packs_seen: u64,
    duplicate_entries_skipped: u64,
}

fn is_two_lower_hex(name: &str) -> bool {
    name.len() == 2
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_sixty_lower_hex(name: &str) -> bool {
    name.len() == 60
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn read_known_packs_file(path: &Path) -> Result<HashSet<String>, StoreError> {
    let mut file =
        BufReader::with_capacity(STREAM_BUF_BYTES, File::open(path).map_err(StoreError::Io)?);
    let mut hasher = Sha256::new();
    let mut header = [0u8; 12];
    file.read_exact(&mut header).map_err(StoreError::Io)?;
    hasher.update(header);
    if &header[0..8] != KNOWN_PACKS_MAGIC {
        return Err(StoreError::Other(format!(
            "invalid known-packs magic in {}",
            path.display()
        )));
    }
    let count = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    let mut packs = HashSet::with_capacity(count);
    for _ in 0..count {
        let mut len_buf = [0u8; 2];
        file.read_exact(&mut len_buf).map_err(StoreError::Io)?;
        hasher.update(len_buf);
        let name_len = u16::from_le_bytes(len_buf) as usize;
        let mut name_buf = vec![0u8; name_len];
        file.read_exact(&mut name_buf).map_err(StoreError::Io)?;
        hasher.update(&name_buf);
        let name = String::from_utf8(name_buf).map_err(|_| {
            StoreError::Other(format!(
                "known-packs file {} contains non-UTF-8 pack name",
                path.display()
            ))
        })?;
        validate_safe_pack_name(&name)?;
        packs.insert(name);
    }
    let expected: [u8; 32] = hasher.finalize().into();
    let mut trailing = [0u8; 32];
    file.read_exact(&mut trailing).map_err(StoreError::Io)?;
    if trailing != expected {
        return Err(StoreError::Other(format!(
            "known-packs trailing SHA-256 mismatch in {}",
            path.display()
        )));
    }
    Ok(packs)
}

fn dir_modified_unix_secs(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|ts| ts.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
}

fn scan_external_blob_dir(
    external_dir: &Path,
    known_legacy_packs: &HashSet<String>,
    loose_mtime_cutoff_unix_secs: Option<u64>,
    verify_payloads: bool,
) -> Result<ScannedExternalDir, StoreError> {
    let scan_started = Instant::now();
    let mut pack_names = Vec::new();
    let mut pack_lengths = HashMap::new();
    let mut entries = Vec::new();
    let mut footer_packs_scanned = 0u64;
    let mut legacy_raw_packs_seen = 0u64;

    let workers = scan_concurrency();

    // 1. Parallel scan of external_dir/packs/<prefix>/<pack_name>.
    // Packs already covered by the verified legacy locator snapshot only need `stat()` (no open/pread).
    let packs_root = external_dir.join("packs");
    if packs_root.is_dir() {
        let mut prefix_dirs: Vec<(String, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&packs_root).map_err(StoreError::Io)? {
            let entry = entry.map_err(StoreError::Io)?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with('.') {
                continue;
            }
            if entry.file_type().map_err(StoreError::Io)?.is_dir() {
                prefix_dirs.push((name_str.to_string(), entry.path()));
            }
        }
        prefix_dirs.sort_by(|a, b| a.0.cmp(&b.0));

        struct PrefixPackScan {
            pack_lengths: Vec<(String, u64)>,
            footer_packs: Vec<(String, Vec<crate::PackFooterEntry>)>,
            legacy_raw_packs_seen: u64,
        }

        let work_queue = Mutex::new(prefix_dirs.into_iter());
        let results = Mutex::new(Vec::<(usize, PrefixPackScan)>::new());
        let first_err = Mutex::new(None::<StoreError>);
        let next_idx = std::sync::atomic::AtomicUsize::new(0);

        thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    let mut verify_buf = Vec::new();
                    loop {
                        if first_err.lock().unwrap().is_some() {
                            break;
                        }
                        let next_item = {
                            let mut q = work_queue.lock().unwrap();
                            q.next()
                        };
                        let Some((_prefix, prefix_path)) = next_item else {
                            break;
                        };
                        let order_idx = next_idx.fetch_add(1, AtomicOrdering::Relaxed);
                        let res = (|| -> Result<PrefixPackScan, StoreError> {
                            let mut pack_files: Vec<(String, PathBuf)> = Vec::new();
                            for entry in fs::read_dir(&prefix_path).map_err(StoreError::Io)? {
                                let entry = entry.map_err(StoreError::Io)?;
                                let name = entry.file_name();
                                let Some(name_str) = name.to_str() else {
                                    continue;
                                };
                                if name_str.starts_with('.') || name_str.contains(".tmp") {
                                    continue;
                                }
                                if entry.file_type().map_err(StoreError::Io)?.is_file() {
                                    pack_files.push((name_str.to_string(), entry.path()));
                                }
                            }
                            pack_files.sort_by(|a, b| a.0.cmp(&b.0));

                            let mut local_lengths = Vec::with_capacity(pack_files.len());
                            let mut local_footers = Vec::new();
                            let mut local_legacy = 0u64;

                            for (pack_name, pack_path) in pack_files {
                                validate_safe_pack_name(&pack_name)?;
                                if known_legacy_packs.contains(&pack_name) {
                                    let file_len = fs::metadata(&pack_path)
                                        .map_err(|error| {
                                            StoreError::Other(format!(
                                                "stat external pack {}: {error}",
                                                pack_path.display()
                                            ))
                                        })?
                                        .len();
                                    local_lengths.push((pack_name, file_len));
                                    local_legacy += 1;
                                    continue;
                                }

                                let file = File::open(&pack_path).map_err(|error| {
                                    StoreError::Other(format!(
                                        "open external pack {}: {error}",
                                        pack_path.display()
                                    ))
                                })?;
                                let file_len = file.metadata().map_err(StoreError::Io)?.len();
                                local_lengths.push((pack_name.clone(), file_len));

                                match read_pack_footer(&file)? {
                                    Some(footer_entries) => {
                                        if verify_payloads {
                                            for fe in &footer_entries {
                                                let len_usize =
                                                    usize::try_from(fe.len).map_err(|_| {
                                                        StoreError::Other(
                                                            "pack blob len exceeds usize".into(),
                                                        )
                                                    })?;
                                                verify_buf.resize(len_usize, 0);
                                                read_exact_at_offset(
                                                    &file,
                                                    &mut verify_buf,
                                                    fe.offset,
                                                )?;
                                                if sha256(&verify_buf) != fe.hash {
                                                    return Err(StoreError::Other(format!(
                                                        "corrupt external pack blob {} in {}",
                                                        to_hex(&fe.hash),
                                                        pack_path.display()
                                                    )));
                                                }
                                            }
                                        }
                                        local_footers.push((pack_name, footer_entries));
                                    }
                                    None => {
                                        local_legacy += 1;
                                    }
                                }
                            }
                            Ok(PrefixPackScan {
                                pack_lengths: local_lengths,
                                footer_packs: local_footers,
                                legacy_raw_packs_seen: local_legacy,
                            })
                        })();
                        match res {
                            Ok(scan) => results.lock().unwrap().push((order_idx, scan)),
                            Err(err) => {
                                let mut guard = first_err.lock().unwrap();
                                if guard.is_none() {
                                    *guard = Some(err);
                                }
                                break;
                            }
                        }
                    }
                });
            }
        });

        if let Some(err) = first_err.into_inner().unwrap() {
            return Err(err);
        }
        let mut all_scans = results.into_inner().unwrap();
        all_scans.sort_by_key(|(idx, _)| *idx);
        for (_, scan) in all_scans {
            legacy_raw_packs_seen += scan.legacy_raw_packs_seen;
            for (name, len) in scan.pack_lengths {
                pack_lengths.insert(name, len);
            }
            for (pack_name, footer_entries) in scan.footer_packs {
                let pack_name_idx = u32::try_from(pack_names.len())
                    .map_err(|_| StoreError::Other("scanned pack count exceeds u32".into()))?;
                pack_names.push(pack_name);
                footer_packs_scanned += 1;
                for fe in footer_entries {
                    entries.push(ScannedBlobEntry {
                        hash: fe.hash,
                        locator: ScannedLocator::Pack {
                            pack_name_idx,
                            offset: fe.offset,
                            len: fe.len,
                        },
                    });
                }
            }
        }
    }

    // 2. Parallel scan of loose external blobs <external_dir>/<aa>/<bb>/<60-hex>.
    // When a legacy snapshot is active, skip inner `read_dir` for `<aa>/<bb>` subdirs whose
    // mtime predates the snapshot cutoff (5-minute safety margin).
    let mut level1_dirs: Vec<(String, PathBuf)> = Vec::new();
    for level1 in fs::read_dir(external_dir).map_err(StoreError::Io)? {
        let level1 = level1.map_err(StoreError::Io)?;
        let l1_name = level1.file_name();
        let Some(l1_str) = l1_name.to_str() else {
            continue;
        };
        if !is_two_lower_hex(l1_str) || !level1.file_type().map_err(StoreError::Io)?.is_dir() {
            continue;
        }
        level1_dirs.push((l1_str.to_string(), level1.path()));
    }
    level1_dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let loose_queue = Mutex::new(level1_dirs.into_iter());
    let loose_results = Mutex::new(Vec::<ScannedBlobEntry>::new());
    let loose_err = Mutex::new(None::<StoreError>);

    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if loose_err.lock().unwrap().is_some() {
                    break;
                }
                let next_dir = {
                    let mut q = loose_queue.lock().unwrap();
                    q.next()
                };
                let Some((l1_str, l1_path)) = next_dir else {
                    break;
                };
                let res = (|| -> Result<Vec<ScannedBlobEntry>, StoreError> {
                    let mut local = Vec::new();
                    for level2 in fs::read_dir(&l1_path).map_err(StoreError::Io)? {
                        let level2 = level2.map_err(StoreError::Io)?;
                        let l2_name = level2.file_name();
                        let Some(l2_str) = l2_name.to_str() else {
                            continue;
                        };
                        if !is_two_lower_hex(l2_str)
                            || !level2.file_type().map_err(StoreError::Io)?.is_dir()
                        {
                            continue;
                        }
                        if let Some(cutoff) = loose_mtime_cutoff_unix_secs {
                            let meta = level2.metadata().map_err(StoreError::Io)?;
                            if let Some(mtime) = dir_modified_unix_secs(&meta) {
                                if mtime < cutoff {
                                    continue;
                                }
                            }
                        }
                        for leaf in fs::read_dir(level2.path()).map_err(StoreError::Io)? {
                            let leaf = leaf.map_err(StoreError::Io)?;
                            let leaf_name = leaf.file_name();
                            let Some(leaf_str) = leaf_name.to_str() else {
                                continue;
                            };
                            if leaf_str.starts_with('.')
                                || leaf_str.contains(".tmp")
                                || !is_sixty_lower_hex(leaf_str)
                            {
                                continue;
                            }
                            if !leaf.file_type().map_err(StoreError::Io)?.is_file() {
                                continue;
                            }
                            let mut full_hex = String::with_capacity(64);
                            full_hex.push_str(&l1_str);
                            full_hex.push_str(l2_str);
                            full_hex.push_str(leaf_str);
                            let hash = from_hex(&full_hex).map_err(|error| {
                                StoreError::Other(format!(
                                    "decode loose external hash {full_hex}: {error}"
                                ))
                            })?;
                            let meta = leaf.metadata().map_err(StoreError::Io)?;
                            let len = meta.len();
                            if verify_payloads {
                                let bytes = fs::read(leaf.path()).map_err(StoreError::Io)?;
                                if sha256(&bytes) != hash {
                                    return Err(StoreError::Other(format!(
                                        "corrupt loose external blob {} at {}",
                                        full_hex,
                                        leaf.path().display()
                                    )));
                                }
                            }
                            local.push(ScannedBlobEntry {
                                hash,
                                locator: ScannedLocator::Loose { len },
                            });
                        }
                    }
                    Ok(local)
                })();
                match res {
                    Ok(mut items) => {
                        if !items.is_empty() {
                            loose_results.lock().unwrap().append(&mut items);
                        }
                    }
                    Err(err) => {
                        let mut guard = loose_err.lock().unwrap();
                        if guard.is_none() {
                            *guard = Some(err);
                        }
                        break;
                    }
                }
            });
        }
    });

    if let Some(err) = loose_err.into_inner().unwrap() {
        return Err(err);
    }
    entries.append(&mut loose_results.into_inner().unwrap());

    entries.sort_unstable_by(|a, b| {
        a.hash
            .cmp(&b.hash)
            .then_with(|| match (a.locator, b.locator) {
                (
                    ScannedLocator::Pack {
                        pack_name_idx: pa,
                        offset: oa,
                        ..
                    },
                    ScannedLocator::Pack {
                        pack_name_idx: pb,
                        offset: ob,
                        ..
                    },
                ) => pa.cmp(&pb).then_with(|| oa.cmp(&ob)),
                (ScannedLocator::Pack { .. }, ScannedLocator::Loose { .. }) => Ordering::Less,
                (ScannedLocator::Loose { .. }, ScannedLocator::Pack { .. }) => Ordering::Greater,
                (ScannedLocator::Loose { len: la }, ScannedLocator::Loose { len: lb }) => {
                    la.cmp(&lb)
                }
            })
    });

    let before_dedup = entries.len();
    entries.dedup_by(|a, b| a.hash == b.hash);
    let duplicate_entries_skipped = (before_dedup - entries.len()) as u64;

    if scan_started.elapsed() >= Duration::from_secs(2) {
        eprintln!(
            "Pool mirror external scan ({}): {} packs ({} footer, {} legacy), {} new entries in {} s",
            external_dir.display(),
            pack_lengths.len(),
            footer_packs_scanned,
            legacy_raw_packs_seen,
            entries.len(),
            scan_started.elapsed().as_secs()
        );
    }

    Ok(ScannedExternalDir {
        pack_names,
        pack_lengths,
        entries,
        footer_packs_scanned,
        legacy_raw_packs_seen,
        duplicate_entries_skipped,
    })
}

fn read_catalog_pins_file(path: &Path) -> Result<Vec<(Hash, u32)>, StoreError> {
    let mut file =
        BufReader::with_capacity(STREAM_BUF_BYTES, File::open(path).map_err(StoreError::Io)?);
    let mut hasher = Sha256::new();
    let mut header = [0u8; 16];
    file.read_exact(&mut header).map_err(StoreError::Io)?;
    hasher.update(header);
    if &header[0..8] != CATALOG_PINS_MAGIC {
        return Err(StoreError::Other(format!(
            "invalid catalog pins magic in {}",
            path.display()
        )));
    }
    let count = u64::from_le_bytes(header[8..16].try_into().unwrap());
    let mut pins = Vec::with_capacity(count.min(1_048_576) as usize);
    let mut row = [0u8; 36];
    for _ in 0..count {
        file.read_exact(&mut row).map_err(StoreError::Io)?;
        hasher.update(row);
        let hash: Hash = row[0..32].try_into().unwrap();
        let pin_count = u32::from_le_bytes(row[32..36].try_into().unwrap());
        pins.push((hash, pin_count));
    }
    let expected: [u8; 32] = hasher.finalize().into();
    let mut trailing = [0u8; 32];
    file.read_exact(&mut trailing).map_err(StoreError::Io)?;
    if trailing != expected {
        return Err(StoreError::Other(format!(
            "catalog pins trailing SHA-256 mismatch in {}",
            path.display()
        )));
    }
    Ok(pins)
}

#[derive(Clone)]
struct VerifiedCatalogKeysFastPath {
    path: PathBuf,
    last_txn_id: u64,
    last_page_number: u64,
    expected_count: u64,
}

/// Rebuild missing member LMDB(s) and the global catalog LMDB from a mirrored recovery
/// snapshot plus mirrored external pack/loose blob files.
///
/// Intact members (whose `data.mdb` already exists, e.g., on mirrored HDD) are opened strictly
/// read-only and never mutated; when their LMDB transaction ID, page count, and metadata entry
/// count match a verified `catalog-keys` snapshot, the catalog rebuild streams that sequential
/// file instead of seeking randomly across the intact HDD B-tree.
pub fn rebuild_pool_from_mirror_recovery<P: AsRef<Path>, Q: AsRef<Path>>(
    recovery_dir: P,
    target_catalog_path: Q,
    options: PoolMirrorRebuildOptions,
) -> Result<PoolMirrorRebuildReport, StoreError> {
    let total_started = Instant::now();
    let recovery_dir = recovery_dir.as_ref();
    let target_catalog_path = target_catalog_path.as_ref();

    if target_catalog_path.join("data.mdb").exists() {
        return Err(StoreError::Other(format!(
            "refusing to overwrite existing pool catalog at {}",
            target_catalog_path.display()
        )));
    }

    let snapshot_bytes =
        fs::read(recovery_dir.join(SNAPSHOT_MANIFEST_FILENAME)).map_err(|error| {
            StoreError::Other(format!(
                "read mirror recovery snapshot manifest {}: {error}",
                recovery_dir.join(SNAPSHOT_MANIFEST_FILENAME).display()
            ))
        })?;
    let snapshot: RecoverySnapshotManifest =
        serde_json::from_slice(&snapshot_bytes).map_err(|error| {
            StoreError::Other(format!("decode mirror recovery snapshot json: {error}"))
        })?;
    if snapshot.schema != SNAPSHOT_SCHEMA {
        return Err(StoreError::Other(format!(
            "unsupported mirror recovery snapshot schema {:?}",
            snapshot.schema
        )));
    }

    let raw_manifest_path = recovery_dir.join(&snapshot.manifest_file);
    verify_file_sha256(&raw_manifest_path, &snapshot.manifest_sha256)?;
    let original_manifest_bytes = fs::read(&raw_manifest_path).map_err(StoreError::Io)?;
    let mut manifest = decode_manifest(&original_manifest_bytes)?;

    let delete_protection_bytes = match (
        &snapshot.delete_protection_file,
        &snapshot.delete_protection_sha256,
    ) {
        (Some(file), Some(expected_sha)) => {
            let path = recovery_dir.join(file);
            verify_file_sha256(&path, expected_sha)?;
            let bytes = fs::read(&path).map_err(StoreError::Io)?;
            delete_protection::decode_status(&bytes)?;
            Some(bytes)
        }
        (None, None) => None,
        _ => {
            return Err(StoreError::Other(
                "incomplete delete protection metadata in recovery snapshot".into(),
            ));
        }
    };

    let catalog_pins = match (&snapshot.catalog_pins_file, &snapshot.catalog_pins_sha256) {
        (Some(file), Some(expected_sha)) => {
            let path = recovery_dir.join(file);
            verify_file_sha256(&path, expected_sha)?;
            read_catalog_pins_file(&path)?
        }
        (None, None) => Vec::new(),
        _ => {
            return Err(StoreError::Other(
                "incomplete catalog pins metadata in recovery snapshot".into(),
            ));
        }
    };

    let snapshot_members_by_id: HashMap<PoolMemberId, &PoolMirrorMemberExportSummary> =
        snapshot.members.iter().map(|m| (m.id, m)).collect();

    struct MemberPlan {
        id: PoolMemberId,
        runtime_path: PathBuf,
        runtime_external_dir: Option<PathBuf>,
        map_size_bytes: u64,
        intact: bool,
        locator_path: Option<PathBuf>,
        known_packs_path: Option<PathBuf>,
        catalog_keys_fast_path: Option<VerifiedCatalogKeysFastPath>,
    }

    let loose_mtime_cutoff_unix_secs = snapshot
        .started_at_unix_secs
        .map(|started| started.saturating_sub(LOOSE_DIR_MTIME_SAFETY_SECS));

    let mut plans = Vec::with_capacity(manifest.members.len());
    let mut manifest_paths_modified = false;
    for member in &mut manifest.members {
        let runtime_path = options
            .member_path_overrides
            .get(&member.id)
            .cloned()
            .unwrap_or_else(|| member.config.path.clone());
        let runtime_external_dir = options
            .member_external_dir_overrides
            .get(&member.id)
            .cloned()
            .or_else(|| member.config.external_blob_dir.clone());
        if options.update_manifest_paths {
            if member.config.path != runtime_path {
                member.config.path = runtime_path.clone();
                manifest_paths_modified = true;
            }
            if member.config.external_blob_dir != runtime_external_dir {
                member.config.external_blob_dir = runtime_external_dir.clone();
                manifest_paths_modified = true;
            }
        }

        let intact = runtime_path.join("data.mdb").is_file();
        let snap_member = snapshot_members_by_id.get(&member.id).copied();
        let mut catalog_keys_fast_path = None;
        let mut known_packs_path = None;
        let locator_path = if intact {
            verify_member_path(&runtime_path, MEMBER_MARKER_NAME, member.id)?;
            if let Some(ext) = runtime_external_dir.as_deref() {
                verify_member_path(ext, EXTERNAL_MARKER_NAME, member.id)?;
            }
            if let Some(sm) = snap_member {
                if let (Some(file), Some(expected_sha), Some(expected_txn), Some(expected_page)) = (
                    sm.catalog_keys_file.as_deref(),
                    sm.catalog_keys_sha256.as_deref(),
                    sm.catalog_keys_last_txn_id,
                    sm.catalog_keys_last_page_number,
                ) {
                    let expected_meta_count = sm
                        .catalog_keys_member_metadata_count
                        .unwrap_or(sm.blob_count);
                    let (live_txn, live_page, live_count) =
                        read_member_lmdb_stamp(&runtime_path, member.id)?;
                    if live_txn == expected_txn
                        && live_page == expected_page
                        && live_count == expected_meta_count
                    {
                        let ck_path = recovery_dir.join(file);
                        verify_file_sha256(&ck_path, expected_sha)?;
                        catalog_keys_fast_path = Some(VerifiedCatalogKeysFastPath {
                            path: ck_path,
                            last_txn_id: expected_txn,
                            last_page_number: expected_page,
                            expected_count: sm.blob_count,
                        });
                    }
                }
            }
            None
        } else {
            if let Some(ext) = runtime_external_dir.as_deref() {
                verify_member_path(ext, EXTERNAL_MARKER_NAME, member.id)?;
            }
            let locator_path = match snap_member
                .and_then(|m| m.locator_file.as_ref().zip(m.locator_sha256.as_ref()))
            {
                Some((file, expected_sha)) => {
                    let path = recovery_dir.join(file);
                    verify_file_sha256(&path, expected_sha)?;
                    Some(path)
                }
                None => None,
            };
            if let Some((kp_file, kp_sha)) = snap_member.and_then(|m| {
                m.known_packs_file
                    .as_ref()
                    .zip(m.known_packs_sha256.as_ref())
            }) {
                let path = recovery_dir.join(kp_file);
                verify_file_sha256(&path, kp_sha)?;
                known_packs_path = Some(path);
            }
            if locator_path.is_none() && runtime_external_dir.is_none() {
                return Err(StoreError::Other(format!(
                    "missing pool member {} at {} has neither an external blob directory nor a mirror locator snapshot",
                    member.id,
                    runtime_path.display()
                )));
            }
            locator_path
        };

        plans.push(MemberPlan {
            id: member.id,
            runtime_path,
            runtime_external_dir,
            map_size_bytes: member.config.map_size_bytes,
            intact,
            locator_path,
            known_packs_path,
            catalog_keys_fast_path,
        });
    }

    // Open intact member metadata DBs read-only so any post-snapshot blobs discovered on disk
    // that already belong to an intact member are not duplicated into a rebuilt member.
    let mut intact_envs = Vec::new();
    for plan in plans.iter().filter(|p| p.intact) {
        let mut opts = ManagedEnv::read_only_options(&plan.runtime_path).map_err(map_heed)?;
        opts.max_dbs(DATABASE_COUNT)
            .max_readers(DEFAULT_MAX_READERS);
        unsafe {
            opts.flags(EnvFlags::NO_READ_AHEAD);
        }
        let env = unsafe { ManagedEnv::open(&opts, &plan.runtime_path) }.map_err(map_heed)?;
        let rtxn = env.read_txn().map_err(map_heed)?;
        let metadata: Database<Bytes, Bytes> = env
            .open_database(&rtxn, Some("metadata"))
            .map_err(map_heed)?
            .ok_or_else(|| {
                StoreError::Other(format!("intact member {} missing metadata DB", plan.id))
            })?;
        rtxn.commit().map_err(map_heed)?;
        intact_envs.push((plan.id, env, metadata));
    }

    // Step 1: Rebuild missing member LMDBs.
    let member_rebuild_started = Instant::now();
    let mut member_summaries = Vec::with_capacity(plans.len());
    for plan in &plans {
        if plan.intact {
            let env = &intact_envs
                .iter()
                .find(|(id, _, _)| *id == plan.id)
                .unwrap()
                .1;
            let rtxn = env.read_txn().map_err(map_heed)?;
            let stats: Database<Bytes, Bytes> = env
                .open_database(&rtxn, Some("stats"))
                .map_err(map_heed)?
                .ok_or_else(|| {
                    StoreError::Other(format!("intact member {} missing stats DB", plan.id))
                })?;
            let (blob_count, total_bytes) =
                match stats.get(&rtxn, STORE_TOTALS_KEY).map_err(map_heed)? {
                    Some(bytes) if bytes.len() == 32 => (
                        u64::from_be_bytes(bytes[0..8].try_into().unwrap()),
                        u64::from_be_bytes(bytes[8..16].try_into().unwrap()),
                    ),
                    _ => {
                        let metadata: Database<Bytes, Bytes> = env
                            .open_database(&rtxn, Some("metadata"))
                            .map_err(map_heed)?
                            .ok_or_else(|| {
                                StoreError::Other(format!(
                                    "intact member {} missing metadata DB",
                                    plan.id
                                ))
                            })?;
                        (metadata.len(&rtxn).map_err(map_heed)?, 0)
                    }
                };
            rtxn.commit().map_err(map_heed)?;
            member_summaries.push(PoolMirrorMemberRebuildSummary {
                id: plan.id,
                path: plan.runtime_path.clone(),
                rebuilt: false,
                used_catalog_keys_fast_path: plan.catalog_keys_fast_path.is_some(),
                blob_count,
                total_bytes,
                legacy_blobs_restored: 0,
                footer_pack_blobs_recovered: 0,
                loose_blobs_recovered: 0,
                footer_packs_scanned: 0,
                legacy_raw_packs_seen: 0,
                duplicate_entries_skipped: 0,
                pins_restored: 0,
                elapsed_ms: 0,
            });
            continue;
        }

        let summary = rebuild_missing_member(
            plan.id,
            &plan.runtime_path,
            plan.runtime_external_dir.as_deref(),
            plan.map_size_bytes,
            plan.locator_path.as_deref(),
            plan.known_packs_path.as_deref(),
            if plan.locator_path.is_some() {
                loose_mtime_cutoff_unix_secs
            } else {
                None
            },
            &intact_envs,
            options.verify_new_payloads,
        )?;
        member_summaries.push(summary);
    }
    drop(intact_envs);
    let member_rebuild_ms = member_rebuild_started.elapsed().as_millis() as u64;

    // Step 2: Rebuild global catalog LMDB by k-way merging all members.
    let catalog_rebuild_started = Instant::now();
    let manifest_bytes_to_write = if manifest_paths_modified {
        encode_manifest(&manifest)?
    } else {
        original_manifest_bytes
    };
    let manifest_sha256 = to_hex(&sha256(&manifest_bytes_to_write));
    let catalog_map_size_bytes = options
        .catalog_map_size_bytes
        .unwrap_or(snapshot.catalog_map_size_bytes)
        .max(MIN_MEMBER_MAP_SIZE_BYTES);
    let member_catalog_inputs: Vec<CatalogMemberInput> = plans
        .iter()
        .map(|p| CatalogMemberInput {
            id: p.id,
            path: p.runtime_path.clone(),
            intact: p.intact,
            fast_path: p.catalog_keys_fast_path.clone(),
        })
        .collect();
    let (catalog_stored_locations, cross_member_duplicates_resolved) = rebuild_catalog_lmdb(
        target_catalog_path,
        catalog_map_size_bytes,
        &manifest_bytes_to_write,
        delete_protection_bytes.as_deref(),
        &catalog_pins,
        &member_catalog_inputs,
    )?;
    let catalog_rebuild_ms = catalog_rebuild_started.elapsed().as_millis() as u64;

    // Step 3: Validate rebuilt catalog and rebuilt members.
    let validation_started = Instant::now();
    if options.validate_after_rebuild {
        let manifest_matches_runtime = manifest_paths_modified
            || (options.member_path_overrides.is_empty()
                && options.member_external_dir_overrides.is_empty());
        if manifest_matches_runtime {
            let ro = ReadOnlyPoolStore::open(target_catalog_path)?;
            let audit = ro.validate_committed_catalog()?;
            if audit.stored_locations != catalog_stored_locations {
                return Err(StoreError::Other(format!(
                    "rebuilt catalog validation count mismatch: expected {catalog_stored_locations}, found {}",
                    audit.stored_locations
                )));
            }
            drop(ro);
        }
        for (member, plan) in manifest.members.iter().zip(plans.iter()) {
            if !plan.intact {
                let mut config = member.config.clone();
                config.path = plan.runtime_path.clone();
                config.external_blob_dir = plan.runtime_external_dir.clone();
                let store = open_member_store(plan.id, &config, None, None)?;
                store.validate_exact_member_state()?;
                drop(store);
            }
        }
    }
    let validation_ms = validation_started.elapsed().as_millis() as u64;

    Ok(PoolMirrorRebuildReport {
        recovery_dir: recovery_dir.to_path_buf(),
        catalog_path: target_catalog_path.to_path_buf(),
        manifest_sha256,
        delete_protection_restored: delete_protection_bytes.is_some(),
        catalog_pins_restored: catalog_pins.len() as u64,
        catalog_stored_locations,
        cross_member_duplicates_resolved,
        members: member_summaries,
        member_rebuild_ms,
        catalog_rebuild_ms,
        validation_ms,
        total_elapsed_ms: total_started.elapsed().as_millis() as u64,
    })
}

fn intact_members_contain(
    intact_envs: &[(PoolMemberId, ManagedEnv, Database<Bytes, Bytes>)],
    hash: &Hash,
) -> Result<bool, StoreError> {
    for (_, env, metadata) in intact_envs {
        let rtxn = env.read_txn().map_err(map_heed)?;
        if metadata.get(&rtxn, hash).map_err(map_heed)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn rebuild_missing_member(
    member_id: PoolMemberId,
    member_path: &Path,
    external_dir: Option<&Path>,
    map_size_bytes: u64,
    locator_path: Option<&Path>,
    known_packs_path: Option<&Path>,
    loose_mtime_cutoff_unix_secs: Option<u64>,
    intact_envs: &[(PoolMemberId, ManagedEnv, Database<Bytes, Bytes>)],
    verify_new_payloads: bool,
) -> Result<PoolMirrorMemberRebuildSummary, StoreError> {
    let started = Instant::now();
    if member_path.join("data.mdb").exists() {
        return Err(StoreError::Other(format!(
            "refusing to overwrite existing member LMDB at {}",
            member_path.display()
        )));
    }
    let marker_path = member_path.join(MEMBER_MARKER_NAME);
    if marker_path.exists() {
        let existing_id = read_member_marker(&marker_path)?;
        if existing_id != member_id {
            return Err(StoreError::Other(format!(
                "member marker at {} belongs to {existing_id}, expected {member_id}",
                member_path.display()
            )));
        }
    }
    fs::create_dir_all(member_path).map_err(StoreError::Io)?;

    let known_legacy_packs = match known_packs_path {
        Some(path) => read_known_packs_file(path)?,
        None => HashSet::new(),
    };

    let mut scanned = match external_dir {
        Some(dir) => scan_external_blob_dir(
            dir,
            &known_legacy_packs,
            loose_mtime_cutoff_unix_secs,
            verify_new_payloads,
        )?,
        None => ScannedExternalDir {
            pack_names: Vec::new(),
            pack_lengths: HashMap::new(),
            entries: Vec::new(),
            footer_packs_scanned: 0,
            legacy_raw_packs_seen: 0,
            duplicate_entries_skipped: 0,
        },
    };

    let mut legacy_reader = match locator_path {
        Some(path) => Some(LegacyLocatorReader::open(path, member_id)?),
        None => None,
    };

    let map_size = align_catalog_map_size_bytes(map_size_bytes.max(MIN_MEMBER_MAP_SIZE_BYTES))?;
    let map_size_usize = usize::try_from(map_size)
        .map_err(|_| StoreError::Other("member map size exceeds usize".into()))?;
    let mut env_options = EnvOpenOptions::new();
    env_options
        .map_size(map_size_usize)
        .max_dbs(DATABASE_COUNT)
        .max_readers(DEFAULT_MAX_READERS);
    unsafe {
        env_options.flags(EnvFlags::NO_SYNC | EnvFlags::NO_META_SYNC);
    }
    let env = unsafe { ManagedEnv::open(&env_options, member_path) }.map_err(|error| {
        StoreError::Other(format!(
            "create rebuilt member LMDB {}: {error}",
            member_path.display()
        ))
    })?;

    let (blobs_db, metadata_db, eviction_db, pins_db, stats_db) = {
        let mut wtxn = env.write_txn().map_err(map_heed)?;
        let blobs = env
            .create_database::<Bytes, Bytes>(&mut wtxn, Some("blobs"))
            .map_err(map_heed)?;
        let metadata = env
            .create_database::<Bytes, Bytes>(&mut wtxn, Some("metadata"))
            .map_err(map_heed)?;
        let eviction = env
            .create_database::<Bytes, Unit>(&mut wtxn, Some("eviction_order"))
            .map_err(map_heed)?;
        let pins = env
            .create_database::<Bytes, Bytes>(&mut wtxn, Some("pins"))
            .map_err(map_heed)?;
        let stats = env
            .create_database::<Bytes, Bytes>(&mut wtxn, Some("stats"))
            .map_err(map_heed)?;
        wtxn.commit().map_err(map_heed)?;
        (blobs, metadata, eviction, pins, stats)
    };

    let now = unix_timestamp_now();
    let mut totals = StoreTotals::default();
    let mut next_order = 1u64;
    let mut legacy_blobs_restored = 0u64;
    let mut footer_pack_blobs_recovered = 0u64;
    let mut loose_blobs_recovered = 0u64;
    let mut duplicate_entries_skipped = scanned.duplicate_entries_skipped;

    let mut next_legacy = match legacy_reader.as_mut() {
        Some(reader) => reader.next_blob()?,
        None => None,
    };
    let mut scan_idx = 0usize;

    let mut wtxn = env.write_txn().map_err(map_heed)?;
    let mut txn_items = 0usize;
    let mut last_progress = Instant::now();

    loop {
        let legacy_hash = next_legacy.as_ref().map(|(h, _)| *h);
        let scan_hash = scanned.entries.get(scan_idx).map(|e| e.hash);

        enum Choice {
            Legacy,
            Scanned,
            Both,
            Done,
        }
        let choice = match (legacy_hash, scan_hash) {
            (Some(lh), Some(sh)) => match lh.cmp(&sh) {
                Ordering::Less => Choice::Legacy,
                Ordering::Greater => Choice::Scanned,
                Ordering::Equal => Choice::Both,
            },
            (Some(_), None) => Choice::Legacy,
            (None, Some(_)) => Choice::Scanned,
            (None, None) => Choice::Done,
        };

        let (hash, blob_val, size) = match choice {
            Choice::Done => break,
            Choice::Legacy | Choice::Both => {
                if matches!(choice, Choice::Both) {
                    scan_idx += 1;
                    duplicate_entries_skipped += 1;
                }
                let (hash, locator) = next_legacy.take().unwrap();
                let (blob_val, size) = match locator {
                    LegacyBlobLocator::ExternalPack {
                        pack_id,
                        offset,
                        len,
                    } => {
                        let pack_name = legacy_reader.as_ref().unwrap().pack_name(pack_id)?;
                        let ext_dir = external_dir.ok_or_else(|| {
                            StoreError::Other(format!(
                                "member {member_id} legacy snapshot references pack {pack_name} without external_blob_dir"
                            ))
                        })?;
                        let pack_len = match scanned.pack_lengths.get(pack_name) {
                            Some(&len) => len,
                            None => {
                                let pack_path =
                                    ext_dir.join("packs").join(&pack_name[..2]).join(pack_name);
                                let actual_len = fs::metadata(&pack_path)
                                    .map_err(|error| {
                                        StoreError::Other(format!(
                                            "missing mirrored external pack {}: {error}",
                                            pack_path.display()
                                        ))
                                    })?
                                    .len();
                                scanned
                                    .pack_lengths
                                    .insert(pack_name.to_string(), actual_len);
                                actual_len
                            }
                        };
                        let end = offset.checked_add(len).ok_or_else(|| {
                            StoreError::Other("legacy pack blob range overflow".into())
                        })?;
                        if end > pack_len {
                            return Err(StoreError::Other(format!(
                                "legacy pack blob {} range {offset}..{end} exceeds physical pack {pack_name} length {pack_len}",
                                to_hex(&hash)
                            )));
                        }
                        let encoded =
                            LmdbBlobStore::external_pack_blob_ref(pack_name, offset, len)?;
                        (encoded, len)
                    }
                    LegacyBlobLocator::LooseExternal { len } => {
                        let ext_dir = external_dir.ok_or_else(|| {
                            StoreError::Other(format!(
                                "member {member_id} legacy snapshot references loose blob {} without external_blob_dir",
                                to_hex(&hash)
                            ))
                        })?;
                        let hex = to_hex(&hash);
                        let blob_path = ext_dir.join(&hex[..2]).join(&hex[2..4]).join(&hex[4..]);
                        let actual_len = fs::metadata(&blob_path)
                            .map_err(|error| {
                                StoreError::Other(format!(
                                    "missing mirrored loose external blob {}: {error}",
                                    blob_path.display()
                                ))
                            })?
                            .len();
                        if actual_len != len {
                            return Err(StoreError::Other(format!(
                                "mirrored loose external blob {} length mismatch: expected {len}, found {actual_len}",
                                blob_path.display()
                            )));
                        }
                        (LmdbBlobStore::external_blob_ref(&hash), len)
                    }
                    LegacyBlobLocator::Inline { bytes } => {
                        if sha256(&bytes) != hash {
                            return Err(StoreError::Other(format!(
                                "corrupt inline blob {} in legacy snapshot",
                                to_hex(&hash)
                            )));
                        }
                        let len = bytes.len() as u64;
                        (bytes, len)
                    }
                };
                next_legacy = legacy_reader.as_mut().unwrap().next_blob()?;
                legacy_blobs_restored += 1;
                (hash, blob_val, size)
            }
            Choice::Scanned => {
                let entry = scanned.entries[scan_idx];
                scan_idx += 1;
                if !intact_envs.is_empty() && intact_members_contain(intact_envs, &entry.hash)? {
                    duplicate_entries_skipped += 1;
                    continue;
                }
                let (blob_val, size) = match entry.locator {
                    ScannedLocator::Pack {
                        pack_name_idx,
                        offset,
                        len,
                    } => {
                        let pack_name = &scanned.pack_names[pack_name_idx as usize];
                        footer_pack_blobs_recovered += 1;
                        (
                            LmdbBlobStore::external_pack_blob_ref(pack_name, offset, len)?,
                            len,
                        )
                    }
                    ScannedLocator::Loose { len } => {
                        loose_blobs_recovered += 1;
                        (LmdbBlobStore::external_blob_ref(&entry.hash), len)
                    }
                };
                (entry.hash, blob_val, size)
            }
        };

        let order = next_order;
        next_order = next_order
            .checked_add(1)
            .ok_or_else(|| StoreError::Other("member order counter overflow".into()))?;
        let meta = BlobMeta {
            order,
            size,
            last_accessed_at: now,
        };
        let meta_bytes = LmdbBlobStore::encode_blob_meta(meta);
        let order_key = LmdbBlobStore::encode_order_key(order, &hash);

        blobs_db
            .put_with_flags(&mut wtxn, PutFlags::APPEND, &hash, &blob_val)
            .map_err(map_heed)?;
        metadata_db
            .put_with_flags(&mut wtxn, PutFlags::APPEND, &hash, &meta_bytes)
            .map_err(map_heed)?;
        eviction_db
            .put_with_flags(&mut wtxn, PutFlags::APPEND, &order_key, &())
            .map_err(map_heed)?;

        totals.count += 1;
        totals.total_bytes = totals
            .total_bytes
            .checked_add(size)
            .ok_or_else(|| StoreError::Other("rebuilt member total bytes overflow".into()))?;
        txn_items += 1;

        if txn_items >= MEMBER_REBUILD_TXN_ITEMS {
            wtxn.commit().map_err(map_heed)?;
            wtxn = env.write_txn().map_err(map_heed)?;
            txn_items = 0;
        }
        if last_progress.elapsed() >= Duration::from_secs(10) {
            eprintln!(
                "Pool mirror member rebuild ({member_id}): {} blobs ({} legacy, {} footer-pack, {} loose) in {} s",
                totals.count,
                legacy_blobs_restored,
                footer_pack_blobs_recovered,
                loose_blobs_recovered,
                started.elapsed().as_secs()
            );
            last_progress = Instant::now();
        }
    }

    let mut pins_restored = 0u64;
    if let Some(reader) = legacy_reader.as_ref() {
        if !reader.verified_trailer {
            return Err(StoreError::Other(format!(
                "legacy locator stream for member {member_id} did not reach verified end-of-stream"
            )));
        }
        if legacy_blobs_restored != reader.expected_blob_count {
            return Err(StoreError::Other(format!(
                "legacy locator blob count mismatch for member {member_id}: restored {legacy_blobs_restored}, trailer expected {}",
                reader.expected_blob_count
            )));
        }
        for &(hash, pin_count) in &reader.pins {
            if pin_count == 0 {
                continue;
            }
            if let Some(meta_bytes) = metadata_db.get(&wtxn, &hash).map_err(map_heed)? {
                let meta = LmdbBlobStore::decode_blob_meta(meta_bytes)?;
                pins_db
                    .put_with_flags(&mut wtxn, PutFlags::APPEND, &hash, &pin_count.to_be_bytes())
                    .map_err(map_heed)?;
                totals.pinned_count += 1;
                totals.pinned_bytes = totals
                    .pinned_bytes
                    .checked_add(meta.size)
                    .ok_or_else(|| StoreError::Other("pinned bytes overflow".into()))?;
                pins_restored += 1;
            }
        }
    }

    let totals_bytes = LmdbBlobStore::encode_store_totals(totals);
    let next_order_bytes = LmdbBlobStore::encode_next_order(next_order);
    stats_db
        .put(&mut wtxn, STORE_TOTALS_KEY, &totals_bytes)
        .map_err(map_heed)?;
    stats_db
        .put(&mut wtxn, NEXT_ORDER_KEY, &next_order_bytes)
        .map_err(map_heed)?;
    wtxn.commit().map_err(map_heed)?;

    env.force_sync().map_err(map_heed)?;
    drop(env);

    write_atomic_bytes(
        member_path,
        MEMBER_MARKER_NAME,
        format!("{member_id}\n").as_bytes(),
    )?;
    sync_dir(member_path)?;

    Ok(PoolMirrorMemberRebuildSummary {
        id: member_id,
        path: member_path.to_path_buf(),
        rebuilt: true,
        used_catalog_keys_fast_path: false,
        blob_count: totals.count,
        total_bytes: totals.total_bytes,
        legacy_blobs_restored,
        footer_pack_blobs_recovered,
        loose_blobs_recovered,
        footer_packs_scanned: scanned.footer_packs_scanned,
        legacy_raw_packs_seen: scanned.legacy_raw_packs_seen,
        duplicate_entries_skipped,
        pins_restored,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

struct TempSpillFile {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
}

impl TempSpillFile {
    fn create(dir: &Path, member_id: PoolMemberId) -> Result<Self, StoreError> {
        let path = dir.join(format!(
            ".rebuild-by-member-{member_id}.{}.tmp",
            std::process::id()
        ));
        let file = File::create(&path).map_err(StoreError::Io)?;
        Ok(Self {
            path,
            writer: Some(BufWriter::with_capacity(STREAM_BUF_BYTES, file)),
        })
    }

    fn write_hash(&mut self, hash: &Hash) -> Result<(), StoreError> {
        self.writer
            .as_mut()
            .expect("spill writer open")
            .write_all(hash)
            .map_err(StoreError::Io)
    }

    fn into_reader(&mut self) -> Result<BufReader<File>, StoreError> {
        if let Some(mut writer) = self.writer.take() {
            writer.flush().map_err(StoreError::Io)?;
            drop(writer);
        }
        let mut file = File::open(&self.path).map_err(StoreError::Io)?;
        file.seek(SeekFrom::Start(0)).map_err(StoreError::Io)?;
        Ok(BufReader::with_capacity(STREAM_BUF_BYTES, file))
    }
}

impl Drop for TempSpillFile {
    fn drop(&mut self) {
        self.writer = None;
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Eq, PartialEq)]
struct MergeHeapEntry {
    hash: Hash,
    member_idx: usize,
    size: u64,
}

impl Ord for MergeHeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .hash
            .cmp(&self.hash)
            .then_with(|| other.member_idx.cmp(&self.member_idx))
    }
}

impl PartialOrd for MergeHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone)]
struct CatalogMemberInput {
    id: PoolMemberId,
    path: PathBuf,
    intact: bool,
    fast_path: Option<VerifiedCatalogKeysFastPath>,
}

enum MemberKeyStream<'a> {
    CatalogKeys(CatalogKeysReader),
    LmdbMetadata(heed::RoIter<'a, Bytes, Bytes>),
}

impl<'a> MemberKeyStream<'a> {
    fn next_entry(&mut self) -> Result<Option<(Hash, u64)>, StoreError> {
        match self {
            Self::CatalogKeys(reader) => reader.next_entry(),
            Self::LmdbMetadata(iter) => match iter.next() {
                Some(item) => {
                    let (key, value) = item.map_err(map_heed)?;
                    let hash: Hash = key.try_into().map_err(|_| {
                        StoreError::Other("invalid member metadata hash key".into())
                    })?;
                    let meta = LmdbBlobStore::decode_blob_meta(value)?;
                    Ok(Some((hash, meta.size)))
                }
                None => Ok(None),
            },
        }
    }
}

fn rebuild_catalog_lmdb(
    target_catalog_path: &Path,
    catalog_map_size_bytes: u64,
    manifest_bytes: &[u8],
    delete_protection_bytes: Option<&[u8]>,
    catalog_pins: &[(Hash, u32)],
    members: &[CatalogMemberInput],
) -> Result<(u64, u64), StoreError> {
    fs::create_dir_all(target_catalog_path).map_err(StoreError::Io)?;
    let map_size = align_catalog_map_size_bytes(catalog_map_size_bytes)?;
    let map_size_usize = usize::try_from(map_size)
        .map_err(|_| StoreError::Other("catalog map size exceeds usize".into()))?;

    let mut env_options = EnvOpenOptions::new();
    env_options
        .map_size(map_size_usize)
        .max_dbs(CATALOG_DATABASES)
        .max_readers(CATALOG_MAX_READERS);
    unsafe {
        env_options.flags(EnvFlags::NO_SYNC | EnvFlags::NO_META_SYNC);
    }
    let catalog_env =
        unsafe { ManagedEnv::open(&env_options, target_catalog_path) }.map_err(|error| {
            StoreError::Other(format!(
                "create rebuilt pool catalog {}: {error}",
                target_catalog_path.display()
            ))
        })?;

    let (manifest_db, locations_db, by_member_db, pins_db, _last_accessed_db, temperature_state_db) = {
        let mut wtxn = catalog_env.write_txn().map_err(map_heed)?;
        let manifest_db = catalog_env
            .create_database::<Bytes, Bytes>(&mut wtxn, Some("manifest"))
            .map_err(map_heed)?;
        let locations_db = catalog_env
            .create_database::<Bytes, Bytes>(&mut wtxn, Some("locations"))
            .map_err(map_heed)?;
        let by_member_db = catalog_env
            .create_database::<Bytes, Unit>(&mut wtxn, Some("by_member"))
            .map_err(map_heed)?;
        let pins_db = catalog_env
            .create_database::<Bytes, Bytes>(&mut wtxn, Some("pins"))
            .map_err(map_heed)?;
        let last_accessed_db = catalog_env
            .create_database::<Bytes, Bytes>(&mut wtxn, Some("last_accessed"))
            .map_err(map_heed)?;
        let temperature_state_db = catalog_env
            .create_database::<Bytes, Bytes>(&mut wtxn, Some("temperature_state"))
            .map_err(map_heed)?;
        wtxn.commit().map_err(map_heed)?;
        (
            manifest_db,
            locations_db,
            by_member_db,
            pins_db,
            last_accessed_db,
            temperature_state_db,
        )
    };

    let mut ordered_members: Vec<CatalogMemberInput> = members.to_vec();
    ordered_members.sort_by_key(|m| !m.intact);

    let mut sorted_member_ids: Vec<PoolMemberId> = ordered_members.iter().map(|m| m.id).collect();
    sorted_member_ids.sort();
    let first_member_id = sorted_member_ids.first().copied();

    let mut spill_files: HashMap<PoolMemberId, TempSpillFile> = HashMap::new();
    for &id in sorted_member_ids.iter().skip(1) {
        spill_files.insert(id, TempSpillFile::create(target_catalog_path, id)?);
    }

    // Open LMDB envs ONLY for members not using the verified sequential catalog-keys fast path.
    let mut member_envs: Vec<Option<(ManagedEnv, Database<Bytes, Bytes>)>> =
        Vec::with_capacity(ordered_members.len());
    for m in &ordered_members {
        if m.fast_path.is_some() {
            member_envs.push(None);
        } else {
            let mut opts = ManagedEnv::read_only_options(&m.path).map_err(map_heed)?;
            opts.max_dbs(DATABASE_COUNT)
                .max_readers(DEFAULT_MAX_READERS);
            if m.intact {
                // Intact LMDBs grown by random inserts benefit from NO_READ_AHEAD.
                unsafe {
                    opts.flags(EnvFlags::NO_READ_AHEAD);
                }
            }
            let env = unsafe { ManagedEnv::open(&opts, &m.path) }.map_err(|error| {
                StoreError::Other(format!(
                    "open member {} at {} for catalog rebuild: {error}",
                    m.id,
                    m.path.display()
                ))
            })?;
            let rtxn = env.read_txn().map_err(map_heed)?;
            let metadata: Database<Bytes, Bytes> = env
                .open_database(&rtxn, Some("metadata"))
                .map_err(map_heed)?
                .ok_or_else(|| StoreError::Other(format!("member {} missing metadata DB", m.id)))?;
            rtxn.commit().map_err(map_heed)?;
            member_envs.push(Some((env, metadata)));
        }
    }

    let mut stored_locations = 0u64;
    let mut cross_member_duplicates_resolved = 0u64;
    let started = Instant::now();

    {
        let rtxns: Vec<Option<heed::RoTxn<'_>>> = member_envs
            .iter()
            .map(|entry| {
                entry
                    .as_ref()
                    .map(|(env, _)| env.read_txn().map_err(map_heed))
                    .transpose()
            })
            .collect::<Result<_, _>>()?;

        let mut streams: Vec<MemberKeyStream<'_>> = Vec::with_capacity(ordered_members.len());
        for (idx, m) in ordered_members.iter().enumerate() {
            if let Some(fp) = &m.fast_path {
                streams.push(MemberKeyStream::CatalogKeys(CatalogKeysReader::open(
                    &fp.path,
                    m.id,
                    fp.last_txn_id,
                    fp.last_page_number,
                    fp.expected_count,
                )?));
            } else {
                let db = member_envs[idx].as_ref().unwrap().1;
                let rtxn = rtxns[idx].as_ref().unwrap();
                streams.push(MemberKeyStream::LmdbMetadata(
                    db.iter(rtxn).map_err(map_heed)?,
                ));
            }
        }

        let mut heap = BinaryHeap::new();
        for (idx, stream) in streams.iter_mut().enumerate() {
            if let Some((hash, size)) = stream.next_entry()? {
                heap.push(MergeHeapEntry {
                    hash,
                    member_idx: idx,
                    size,
                });
            }
        }

        let mut wtxn = catalog_env.write_txn().map_err(map_heed)?;
        let mut txn_items = 0usize;
        let mut last_progress = Instant::now();

        while let Some(top) = heap.pop() {
            let winner_id = ordered_members[top.member_idx].id;
            let winner_size = top.size;

            if let Some((hash, size)) = streams[top.member_idx].next_entry()? {
                heap.push(MergeHeapEntry {
                    hash,
                    member_idx: top.member_idx,
                    size,
                });
            }

            while heap.peek().is_some_and(|next| next.hash == top.hash) {
                let dup = heap.pop().unwrap();
                if dup.size != winner_size {
                    return Err(StoreError::Other(format!(
                        "cross-member size mismatch for {}: {} vs {}",
                        to_hex(&top.hash),
                        winner_size,
                        dup.size
                    )));
                }
                cross_member_duplicates_resolved += 1;
                if let Some((hash, size)) = streams[dup.member_idx].next_entry()? {
                    heap.push(MergeHeapEntry {
                        hash,
                        member_idx: dup.member_idx,
                        size,
                    });
                }
            }

            let encoded = LocationRecord::Stored {
                member: winner_id,
                size: winner_size,
            }
            .encode();
            locations_db
                .put_with_flags(&mut wtxn, PutFlags::APPEND, &top.hash, &encoded)
                .map_err(map_heed)?;

            if Some(winner_id) == first_member_id {
                by_member_db
                    .put_with_flags(
                        &mut wtxn,
                        PutFlags::APPEND,
                        &member_hash_key(winner_id, top.hash),
                        &(),
                    )
                    .map_err(map_heed)?;
            } else if let Some(spill) = spill_files.get_mut(&winner_id) {
                spill.write_hash(&top.hash)?;
            }

            stored_locations += 1;
            txn_items += 1;
            if txn_items >= CATALOG_REBUILD_TXN_ITEMS {
                wtxn.commit().map_err(map_heed)?;
                wtxn = catalog_env.write_txn().map_err(map_heed)?;
                txn_items = 0;
            }
            if last_progress.elapsed() >= Duration::from_secs(10) {
                eprintln!(
                    "Pool mirror catalog rebuild (pass 1 locations): {} locations in {} s",
                    stored_locations,
                    started.elapsed().as_secs()
                );
                last_progress = Instant::now();
            }
        }
        wtxn.commit().map_err(map_heed)?;
    }
    drop(member_envs);

    // Pass 2: Append remaining members' by_member rows in strictly ascending member_id order.
    let mut wtxn = catalog_env.write_txn().map_err(map_heed)?;
    let mut txn_items = 0usize;
    let mut pass2_emitted = 0u64;
    let mut last_progress = Instant::now();
    for &member_id in sorted_member_ids.iter().skip(1) {
        if let Some(mut spill) = spill_files.remove(&member_id) {
            let mut reader = spill.into_reader()?;
            let mut hash = [0u8; 32];
            loop {
                match reader.read_exact(&mut hash) {
                    Ok(()) => {
                        by_member_db
                            .put_with_flags(
                                &mut wtxn,
                                PutFlags::APPEND,
                                &member_hash_key(member_id, hash),
                                &(),
                            )
                            .map_err(map_heed)?;
                        txn_items += 1;
                        pass2_emitted += 1;
                        if txn_items >= BY_MEMBER_SPILL_TXN_ITEMS {
                            wtxn.commit().map_err(map_heed)?;
                            wtxn = catalog_env.write_txn().map_err(map_heed)?;
                            txn_items = 0;
                        }
                        if last_progress.elapsed() >= Duration::from_secs(10) {
                            eprintln!(
                                "Pool mirror catalog rebuild (pass 2 by_member): {} rows in {} s",
                                pass2_emitted,
                                started.elapsed().as_secs()
                            );
                            last_progress = Instant::now();
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                    Err(error) => return Err(StoreError::Io(error)),
                }
            }
            drop(reader);
            drop(spill);
        }
    }

    // Pass 3: Commit manifest, optional delete protection, catalog pins, and move-cleanup index.
    manifest_db
        .put(&mut wtxn, MANIFEST_KEY, manifest_bytes)
        .map_err(map_heed)?;
    if let Some(dp_bytes) = delete_protection_bytes {
        manifest_db
            .put(&mut wtxn, DELETE_PROTECTION_KEY, dp_bytes)
            .map_err(map_heed)?;
    }
    for &(hash, count) in catalog_pins {
        if count > 0 {
            pins_db
                .put_with_flags(&mut wtxn, PutFlags::APPEND, &hash, &count.to_be_bytes())
                .map_err(map_heed)?;
        }
    }
    rebuild_move_cleanup_member_index_txn(&temperature_state_db, &by_member_db, &mut wtxn)?;
    wtxn.commit().map_err(map_heed)?;

    catalog_env.force_sync().map_err(map_heed)?;
    drop(catalog_env);
    sync_dir(target_catalog_path)?;

    Ok((stored_locations, cross_member_duplicates_resolved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PoolMemberConfig, PoolStore, PoolStoreConfig, PoolTemperatureConfig};
    use hashtree_core::Store;
    use tempfile::TempDir;

    fn test_pool_config() -> PoolStoreConfig {
        PoolStoreConfig {
            catalog_map_size_bytes: 32 * 1024 * 1024,
            temperature: PoolTemperatureConfig {
                enabled: false,
                ..PoolTemperatureConfig::default()
            },
            ..PoolStoreConfig::default()
        }
    }

    #[test]
    fn empty_ssd_recovery_restores_legacy_raw_packs_new_footer_packs_loose_inline_and_delete_protection(
    ) {
        let dir = TempDir::new().unwrap();
        let catalog_dir = dir.path().join("nvme-catalog");
        let hdd_member_dir = dir.path().join("hdd-member-1");
        let nvme_member_dir = dir.path().join("nvme-member-2");
        let hdd_external_dir = dir.path().join("hdd-member-2-files");
        let recovery_dir = dir.path().join("hdd-mirror-recovery");

        let pool = PoolStore::open(&catalog_dir, test_pool_config()).unwrap();

        let m1_cfg = PoolMemberConfig::new(hdd_member_dir.clone(), 64 * 1024 * 1024)
            .with_map_size_bytes(32 * 1024 * 1024);
        let m1 = pool.add_member(m1_cfg).unwrap();

        let m1_blob = b"member-1 intact mirrored hdd blob".to_vec();
        let m1_hash = sha256(&m1_blob);
        assert!(pool.put_sync(m1_hash, &m1_blob).unwrap());

        let m2_cfg = PoolMemberConfig::new(nvme_member_dir.clone(), 512 * 1024 * 1024)
            .with_map_size_bytes(32 * 1024 * 1024)
            .with_external_blobs(hdd_external_dir.clone(), 1, true, Some(64 * 1024));
        let m2 = pool.add_member(m2_cfg).unwrap();
        pool.begin_drain(m1).unwrap();

        let legacy_batch: Vec<(Hash, Vec<u8>)> = (0..12u8)
            .map(|i| {
                let data = vec![i.wrapping_add(11); 4096 + (i as usize) * 137];
                (sha256(&data), data)
            })
            .collect();
        let inserted = pool.put_many_sync(&legacy_batch).unwrap();
        assert_eq!(inserted, legacy_batch.len());

        let pre_loose = vec![0xAB; 8192];
        let pre_loose_hash = sha256(&pre_loose);
        assert!(pool.put_sync(pre_loose_hash, &pre_loose).unwrap());

        let empty_blob = Vec::new();
        let empty_hash = sha256(&empty_blob);
        assert!(pool.put_sync(empty_hash, &empty_blob).unwrap());

        pool.pin_sync(&m1_hash).unwrap();
        #[cfg(unix)]
        let dp = {
            let lease_id = sha256(b"empty-ssd-drill-lease");
            let dp = pool
                .acquire_delete_protection(lease_id, "mirror-recovery-drill")
                .unwrap();
            assert!(dp.changed);
            dp
        };
        drop(pool);

        let expected_manifest_sha256 = {
            let ro = ReadOnlyPoolStore::open(&catalog_dir).unwrap();
            let snap = ro.manifest_snapshot().unwrap();
            to_hex(&snap.sha256)
        };

        let mut stripped_packs = 0usize;
        for prefix in fs::read_dir(hdd_external_dir.join("packs")).unwrap() {
            let prefix = prefix.unwrap();
            for pack in fs::read_dir(prefix.path()).unwrap() {
                let pack = pack.unwrap();
                let file = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(pack.path())
                    .unwrap();
                if let Some(entries) = read_pack_footer(&file).unwrap() {
                    let payload_end = entries.iter().map(|e| e.offset + e.len).max().unwrap();
                    file.set_len(payload_end).unwrap();
                    file.sync_all().unwrap();
                    assert!(read_pack_footer(&file).unwrap().is_none());
                    stripped_packs += 1;
                }
            }
        }
        assert!(stripped_packs >= 1, "expected at least one legacy raw pack");

        let export_report = export_pool_mirror_recovery(
            &catalog_dir,
            &recovery_dir,
            PoolMirrorRecoveryExportOptions {
                snapshot_members: vec![m2],
                ..PoolMirrorRecoveryExportOptions::default()
            },
        )
        .unwrap();
        assert_eq!(export_report.manifest_sha256, expected_manifest_sha256);
        #[cfg(unix)]
        assert_eq!(
            export_report.delete_protection_sha256,
            Some(to_hex(&dp.status.record_sha256))
        );
        #[cfg(not(unix))]
        assert_eq!(export_report.delete_protection_sha256, None);
        assert_eq!(export_report.catalog_pin_count, 1);

        // Intact Member 1 got a txn-stamped sequential catalog-keys snapshot!
        let m1_export = export_report.members.iter().find(|m| m.id == m1).unwrap();
        assert!(m1_export.catalog_keys_file.is_some());
        assert_eq!(m1_export.blob_count, 1);

        let m2_export = export_report.members.iter().find(|m| m.id == m2).unwrap();
        assert_eq!(m2_export.packed_blob_count, legacy_batch.len() as u64);
        assert_eq!(m2_export.loose_blob_count, 1);
        assert_eq!(m2_export.inline_blob_count, 1);

        // Verify JSON serializes member IDs cleanly as UUID strings!
        let export_json = serde_json::to_string(&export_report).unwrap();
        assert!(export_json.contains(&m2.to_string()));

        // Write NEW data AFTER the mirror snapshot (footer-framed pack + loose media chunk)!
        let pool = PoolStore::open(&catalog_dir, test_pool_config()).unwrap();
        let post_pack_batch: Vec<(Hash, Vec<u8>)> = (0..10u8)
            .map(|i| {
                let data = vec![0x40 + i; 5000 + (i as usize) * 251];
                (sha256(&data), data)
            })
            .collect();
        let post_inserted = pool.put_many_sync(&post_pack_batch).unwrap();
        assert_eq!(post_inserted, post_pack_batch.len());

        let media_chunk: Vec<u8> = (0..(256 * 1024))
            .map(|i| ((i * 31 + 7) & 0xFF) as u8)
            .collect();
        let media_hash = sha256(&media_chunk);
        assert!(pool.put_sync(media_hash, &media_chunk).unwrap());

        let tmp_pack_dir = hdd_external_dir.join("packs").join("ff");
        fs::create_dir_all(&tmp_pack_dir).unwrap();
        fs::write(
            tmp_pack_dir.join(".orphan.pack.tmp"),
            b"corrupt partial write",
        )
        .unwrap();

        drop(pool);

        // SIMULATE TOTAL EMPTY NVME SSD: wipe catalog LMDB and Member 2 LMDB completely!
        fs::remove_dir_all(&catalog_dir).unwrap();
        fs::remove_dir_all(&nvme_member_dir).unwrap();

        let rebuild_report = rebuild_pool_from_mirror_recovery(
            &recovery_dir,
            &catalog_dir,
            PoolMirrorRebuildOptions {
                verify_new_payloads: true,
                validate_after_rebuild: true,
                ..PoolMirrorRebuildOptions::default()
            },
        )
        .unwrap();

        let expected_total = 1 + legacy_batch.len() + 1 + 1 + post_pack_batch.len() + 1;
        assert_eq!(rebuild_report.manifest_sha256, expected_manifest_sha256);
        #[cfg(unix)]
        assert!(rebuild_report.delete_protection_restored);
        #[cfg(not(unix))]
        assert!(!rebuild_report.delete_protection_restored);
        assert_eq!(rebuild_report.catalog_pins_restored, 1);
        assert_eq!(
            rebuild_report.catalog_stored_locations,
            expected_total as u64
        );
        assert_eq!(rebuild_report.cross_member_duplicates_resolved, 0);

        let m1_rebuilt = rebuild_report.members.iter().find(|m| m.id == m1).unwrap();
        assert!(!m1_rebuilt.rebuilt);
        assert!(m1_rebuilt.used_catalog_keys_fast_path);

        let m2_rebuilt = rebuild_report.members.iter().find(|m| m.id == m2).unwrap();
        assert!(m2_rebuilt.rebuilt);
        assert_eq!(
            m2_rebuilt.legacy_blobs_restored,
            (legacy_batch.len() + 2) as u64
        );
        assert_eq!(
            m2_rebuilt.footer_pack_blobs_recovered,
            post_pack_batch.len() as u64
        );
        assert_eq!(m2_rebuilt.loose_blobs_recovered, 1);
        assert_eq!(m2_rebuilt.legacy_raw_packs_seen, stripped_packs as u64);
        assert!(m2_rebuilt.footer_packs_scanned >= 1);

        let rebuilt_pool = PoolStore::open(&catalog_dir, test_pool_config()).unwrap();
        #[cfg(unix)]
        {
            let rebuilt_dp = rebuilt_pool.delete_protection_status().unwrap().unwrap();
            assert_eq!(rebuilt_dp, dp.status);
            let err = rebuilt_pool.delete_sync(&m1_hash).unwrap_err();
            assert!(err.to_string().contains(crate::POOL_DELETE_PROTECTED));
        }
        assert_eq!(rebuilt_pool.pin_count(&m1_hash), 1);

        assert_eq!(rebuilt_pool.get_sync(&m1_hash).unwrap(), Some(m1_blob));
        assert_eq!(
            rebuilt_pool.get_sync(&pre_loose_hash).unwrap(),
            Some(pre_loose)
        );
        assert_eq!(
            rebuilt_pool.get_sync(&empty_hash).unwrap(),
            Some(empty_blob)
        );

        let all_pack_hashes: Vec<Hash> = legacy_batch
            .iter()
            .chain(post_pack_batch.iter())
            .map(|(h, _)| *h)
            .collect();

        let fetched = rebuilt_pool.get_many_sync(&all_pack_hashes).unwrap();
        for ((_, expected), actual) in legacy_batch
            .iter()
            .chain(post_pack_batch.iter())
            .zip(fetched.iter())
        {
            assert_eq!(actual.as_deref(), Some(expected.as_slice()));
        }

        let range = rebuilt_pool
            .get_range_sync(&media_hash, 65_536, 65_536 + 4096 - 1)
            .unwrap()
            .unwrap();
        assert_eq!(range, &media_chunk[65_536..65_536 + 4096]);

        drop(rebuilt_pool);

        let ro = ReadOnlyPoolStore::open(&catalog_dir).unwrap();
        let present = ro.committed_hashes_sync(&all_pack_hashes).unwrap();
        assert!(present.iter().all(|&ok| ok));
        drop(ro);

        let reader = crate::PoolStoreReader::open(&catalog_dir, test_pool_config()).unwrap();
        let audit = reader.validate_terminal_catalog_and_payloads().unwrap();
        assert_eq!(audit.stored_locations, expected_total as u64);
    }

    #[test]
    fn rebuild_falls_back_to_live_metadata_when_intact_member_mutates_after_snapshot() {
        let dir = TempDir::new().unwrap();
        let catalog_dir = dir.path().join("catalog");
        let m1_dir = dir.path().join("m1-hdd");
        let m2_dir = dir.path().join("m2-nvme");
        let m2_ext = dir.path().join("m2-hdd-ext");
        let recovery_dir = dir.path().join("recovery");

        let pool = PoolStore::open(&catalog_dir, test_pool_config()).unwrap();
        let m1 = pool
            .add_member(
                PoolMemberConfig::new(m1_dir.clone(), 64 * 1024 * 1024)
                    .with_map_size_bytes(32 * 1024 * 1024),
            )
            .unwrap();
        let b1 = b"intact-member-1-before".to_vec();
        assert!(pool.put_sync(sha256(&b1), &b1).unwrap());
        let m2 = pool
            .add_member(
                PoolMemberConfig::new(m2_dir.clone(), 128 * 1024 * 1024)
                    .with_map_size_bytes(32 * 1024 * 1024)
                    .with_external_blobs(m2_ext.clone(), 1, true, Some(64 * 1024)),
            )
            .unwrap();
        pool.begin_drain(m1).unwrap();
        let b2 = b"member-2-before".to_vec();
        assert!(pool.put_sync(sha256(&b2), &b2).unwrap());
        drop(pool);

        let exp = export_pool_mirror_recovery(
            &catalog_dir,
            &recovery_dir,
            PoolMirrorRecoveryExportOptions {
                snapshot_members: vec![m2],
                ..PoolMirrorRecoveryExportOptions::default()
            },
        )
        .unwrap();
        assert!(exp
            .members
            .iter()
            .find(|m| m.id == m1)
            .unwrap()
            .catalog_keys_file
            .is_some());

        // Mutate intact Member 1 directly AFTER the snapshot so its last_txn_id changes!
        let b3 = b"intact-member-1-mutated-after-snapshot".to_vec();
        let b3_hash = sha256(&b3);
        {
            let m1_store = LmdbBlobStore::with_map_size(&m1_dir, 32 * 1024 * 1024).unwrap();
            assert!(m1_store.put_sync(b3_hash, &b3).unwrap());
        }

        fs::remove_dir_all(&catalog_dir).unwrap();
        fs::remove_dir_all(&m2_dir).unwrap();

        let report = rebuild_pool_from_mirror_recovery(
            &recovery_dir,
            &catalog_dir,
            PoolMirrorRebuildOptions::default(),
        )
        .unwrap();
        let m1_rep = report.members.iter().find(|m| m.id == m1).unwrap();
        assert!(!m1_rep.used_catalog_keys_fast_path);
        assert_eq!(report.catalog_stored_locations, 3);

        let ro = ReadOnlyPoolStore::open(&catalog_dir).unwrap();
        assert_eq!(ro.get_sync(&b3_hash).unwrap(), Some(b3));
    }

    #[test]
    fn rebuild_rejects_corrupt_locator_snapshot_and_corrupt_pack_footer() {
        let dir = TempDir::new().unwrap();
        let catalog_dir = dir.path().join("catalog");
        let member_dir = dir.path().join("member");
        let ext_dir = dir.path().join("ext");
        let recovery_dir = dir.path().join("recovery");

        let pool = PoolStore::open(&catalog_dir, test_pool_config()).unwrap();
        let m = pool
            .add_member(
                PoolMemberConfig::new(member_dir.clone(), 128 * 1024 * 1024)
                    .with_map_size_bytes(32 * 1024 * 1024)
                    .with_external_blobs(ext_dir.clone(), 1, true, Some(64 * 1024)),
            )
            .unwrap();
        let batch: Vec<(Hash, Vec<u8>)> = (0..4u8)
            .map(|i| {
                let d = vec![i + 1; 2048];
                (sha256(&d), d)
            })
            .collect();
        pool.put_many_sync(&batch).unwrap();
        drop(pool);

        let export = export_pool_mirror_recovery(
            &catalog_dir,
            &recovery_dir,
            PoolMirrorRecoveryExportOptions::default(),
        )
        .unwrap();
        let locator_file = export.members[0].locator_file.clone().unwrap();
        let mut pre_packs = HashSet::new();
        for prefix in fs::read_dir(ext_dir.join("packs")).unwrap() {
            for pack in fs::read_dir(prefix.unwrap().path()).unwrap() {
                pre_packs.insert(pack.unwrap().path());
            }
        }

        let pool = PoolStore::open(&catalog_dir, test_pool_config()).unwrap();
        let batch2: Vec<(Hash, Vec<u8>)> = (0..3u8)
            .map(|i| {
                let d = vec![0x80 + i; 2048];
                (sha256(&d), d)
            })
            .collect();
        pool.put_many_sync(&batch2).unwrap();
        drop(pool);

        let err = rebuild_pool_from_mirror_recovery(
            &recovery_dir,
            &catalog_dir,
            PoolMirrorRebuildOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("refusing to overwrite"));

        fs::remove_dir_all(&catalog_dir).unwrap();
        fs::remove_dir_all(&member_dir).unwrap();

        let locator_path = recovery_dir.join(&locator_file);
        let original_locator = fs::read(&locator_path).unwrap();
        let mut corrupted = original_locator.clone();
        corrupted[30] ^= 0xFF;
        fs::write(&locator_path, &corrupted).unwrap();
        let err = rebuild_pool_from_mirror_recovery(
            &recovery_dir,
            &catalog_dir,
            PoolMirrorRebuildOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"));
        assert!(!catalog_dir.exists());

        fs::write(&locator_path, &original_locator).unwrap();
        let mut pack_to_corrupt = None;
        for prefix in fs::read_dir(ext_dir.join("packs")).unwrap() {
            for pack in fs::read_dir(prefix.unwrap().path()).unwrap() {
                let p = pack.unwrap().path();
                if !pre_packs.contains(&p) {
                    pack_to_corrupt = Some(p);
                }
            }
        }
        let pack_path = pack_to_corrupt.expect("expected post-snapshot pack");
        let mut pack_bytes = fs::read(&pack_path).unwrap();
        let idx = pack_bytes.len() - 20;
        pack_bytes[idx] ^= 0x01;
        fs::write(&pack_path, &pack_bytes).unwrap();
        let err = rebuild_pool_from_mirror_recovery(
            &recovery_dir,
            &catalog_dir,
            PoolMirrorRebuildOptions::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("corrupt external pack footer"),
            "unexpected error: {err}"
        );
        let _ = m;
    }

    #[test]
    fn rebuild_supports_path_overrides_and_deduplicates_against_intact_member() {
        let dir = TempDir::new().unwrap();
        let catalog_dir = dir.path().join("catalog");
        let m1_dir = dir.path().join("m1-hdd");
        let m2_dir = dir.path().join("m2-nvme");
        let m2_ext = dir.path().join("m2-hdd-ext");
        let recovery_dir = dir.path().join("recovery");

        let pool = PoolStore::open(&catalog_dir, test_pool_config()).unwrap();
        let m1 = pool
            .add_member(
                PoolMemberConfig::new(m1_dir.clone(), 64 * 1024 * 1024)
                    .with_map_size_bytes(32 * 1024 * 1024),
            )
            .unwrap();
        let shared_blob = b"already-in-intact-member-1".to_vec();
        let shared_hash = sha256(&shared_blob);
        assert!(pool.put_sync(shared_hash, &shared_blob).unwrap());

        let m2 = pool
            .add_member(
                PoolMemberConfig::new(m2_dir.clone(), 128 * 1024 * 1024)
                    .with_map_size_bytes(32 * 1024 * 1024)
                    .with_external_blobs(m2_ext.clone(), 1, true, Some(64 * 1024)),
            )
            .unwrap();
        pool.begin_drain(m1).unwrap();

        let m2_blob = b"member-2-pre-snapshot-blob".to_vec();
        let m2_hash = sha256(&m2_blob);
        assert!(pool.put_sync(m2_hash, &m2_blob).unwrap());
        drop(pool);

        export_pool_mirror_recovery(
            &catalog_dir,
            &recovery_dir,
            PoolMirrorRecoveryExportOptions {
                snapshot_members: vec![m2],
                ..PoolMirrorRecoveryExportOptions::default()
            },
        )
        .unwrap();

        let hex = to_hex(&shared_hash);
        let dup_path = m2_ext.join(&hex[..2]).join(&hex[2..4]).join(&hex[4..]);
        fs::create_dir_all(dup_path.parent().unwrap()).unwrap();
        fs::write(&dup_path, &shared_blob).unwrap();

        let alt_catalog = dir.path().join("alt-nvme-catalog");
        let alt_m2 = dir.path().join("alt-nvme-m2");
        let mut overrides = HashMap::new();
        overrides.insert(m2, alt_m2.clone());

        let report = rebuild_pool_from_mirror_recovery(
            &recovery_dir,
            &alt_catalog,
            PoolMirrorRebuildOptions {
                member_path_overrides: overrides,
                update_manifest_paths: true,
                verify_new_payloads: true,
                validate_after_rebuild: true,
                ..PoolMirrorRebuildOptions::default()
            },
        )
        .unwrap();
        assert_eq!(report.catalog_stored_locations, 2);
        let m2_summary = report.members.iter().find(|m| m.id == m2).unwrap();
        assert_eq!(m2_summary.blob_count, 1);
        assert_eq!(m2_summary.legacy_blobs_restored, 1);
        assert_eq!(m2_summary.loose_blobs_recovered, 0);
        assert_eq!(m2_summary.duplicate_entries_skipped, 2);

        let reader = crate::PoolStoreReader::open(&alt_catalog, test_pool_config()).unwrap();
        let audit = reader.validate_terminal_catalog_and_payloads().unwrap();
        assert_eq!(audit.stored_locations, 2);
    }
}
