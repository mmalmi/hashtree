mod adaptive;
mod catalog;
mod delete_protection;
mod gate;
mod maintenance;
mod maintenance_batch;
mod maintenance_move;
#[cfg(test)]
mod maintenance_tests;
mod map_size;
mod member;
mod model;
mod move_catalog;
mod read_only;
mod reader;
mod recovery;
mod temperature;
mod temperature_balancer;
mod temperature_catalog;
mod temperature_worker;
#[cfg(test)]
mod tests;

use self::adaptive::AdaptivePoolState;
pub use self::delete_protection::{PoolDeleteProtectionGuard, POOL_DELETE_PROTECTED};
use self::gate::ConcurrencyGate;
use self::member::{open_member_store, prepare_member_paths, validate_member_config};
use self::model::{LocationRecord, MemberRecord, PoolManifest, MIN_MEMBER_MAP_SIZE_BYTES};
pub use self::model::{
    PoolDeleteProtectionChange, PoolDeleteProtectionStatus, PoolMaintenanceReport,
    PoolMemberConfig, PoolMemberId, PoolMemberRuntimePaths, PoolMemberState, PoolMemberStatus,
    PoolStalePending, PoolStalePendingCleanupReport, PoolStoreConfig, PoolTemperatureConfig,
    PoolTemperatureReport,
};
use self::move_catalog::{
    move_cleanup_member_index_is_complete_txn, move_cleanup_state_key, move_state_key,
    rebuild_move_cleanup_member_index_txn, validate_move_cleanup_member_index,
};
pub use self::read_only::{
    ReadOnlyPoolCatalogAudit, ReadOnlyPoolManifestMember, ReadOnlyPoolManifestSnapshot,
    ReadOnlyPoolStore,
};
pub use self::reader::{
    PoolCatalogLocation, PoolManifestIdentity, PoolPhysicalAudit, PoolReadBatchItem,
    PoolStoreReader, PoolTerminalAudit,
};
pub use self::recovery::{
    export_pool_mirror_recovery, rebuild_pool_from_mirror_recovery, PoolMirrorMemberExportSummary,
    PoolMirrorMemberRebuildSummary, PoolMirrorRebuildOptions, PoolMirrorRebuildReport,
    PoolMirrorRecoveryExportOptions, PoolMirrorRecoveryExportReport,
};
use self::temperature::{AccessRecord, TemperatureRuntime};
use self::temperature_worker::TemperatureWorker;
use crate::{
    managed_env::ManagedEnv, pinned_lmdb_data_len, LmdbBlobStore, VerifiedBlob, VerifyBatchOutcome,
};
use async_trait::async_trait;
use hashtree_core::store::{slice_blob_range, PutManyReport, Store, StoreError, StoreStats};
use hashtree_core::{sha256, to_hex, types::Hash};
use heed::types::{Bytes, Unit};
use heed::{Database, EnvOpenOptions, Error as HeedError, MdbError, PutFlags};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CATALOG_DATABASES: u32 = 6;
const CATALOG_MAX_READERS: u32 = 1024;
const MANIFEST_KEY: &[u8] = b"pool-manifest-v1";
const MEMBER_MARKER_NAME: &str = ".hashtree-pool-member-v1";
const EXTERNAL_MARKER_NAME: &str = ".hashtree-pool-external-v1";
const MAX_STALE_PENDING_CLEANUP_ITEMS: usize = 4_096;

type BatchWriteAssignment<'a> = (Hash, &'a Vec<u8>, PoolMemberId);

fn align_catalog_map_size_bytes(bytes: u64) -> Result<u64, StoreError> {
    let page_size = (page_size::get() as u64).max(4_096);
    let remainder = bytes % page_size;
    if remainder == 0 {
        Ok(bytes)
    } else {
        bytes
            .checked_add(page_size - remainder)
            .ok_or_else(|| StoreError::Other("pool catalog map size overflows alignment".into()))
    }
}

#[derive(Default)]
struct RuntimeMembers {
    generation: Option<u64>,
    manifest_bytes: Option<Vec<u8>>,
    manifest: Option<PoolManifest>,
    stores: HashMap<PoolMemberId, Arc<LmdbBlobStore>>,
    read_gates: HashMap<PoolMemberId, Arc<ConcurrencyGate>>,
    write_gates: HashMap<PoolMemberId, Arc<ConcurrencyGate>>,
    errors: HashMap<PoolMemberId, String>,
}

#[derive(Clone)]
pub struct PoolStore {
    inner: Arc<PoolStoreInner>,
}

#[doc(hidden)]
pub struct PoolStoreInner {
    env: ManagedEnv,
    catalog_path: PathBuf,
    manifest_db: Database<Bytes, Bytes>,
    locations: Database<Bytes, Bytes>,
    by_member: Database<Bytes, Unit>,
    pins: Database<Bytes, Bytes>,
    last_accessed: Database<Bytes, Bytes>,
    temperature_state: Database<Bytes, Bytes>,
    runtime: RwLock<RuntimeMembers>,
    adaptive: Mutex<AdaptivePoolState>,
    temperature_config: PoolTemperatureConfig,
    temperature: Mutex<TemperatureRuntime>,
    temperature_access_counter: AtomicU64,
    temperature_owner: PoolMemberId,
    temperature_cycle: Mutex<()>,
    temperature_worker: TemperatureWorker,
    member_runtime_paths: HashMap<PoolMemberId, PoolMemberRuntimePaths>,
    expected_manifest_sha256: Option<Hash>,
    physical_space: Option<crate::PhysicalSpaceGuard>,
    skip_last_accessed_on_optimistic_put: bool,
}

impl Deref for PoolStore {
    type Target = PoolStoreInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

fn validate_new_member_paths(
    manifest: &PoolManifest,
    config: &PoolMemberConfig,
) -> Result<(), StoreError> {
    if manifest
        .members
        .iter()
        .any(|member| member.config.path == config.path)
    {
        return Err(StoreError::Other(format!(
            "pool member path is already configured: {}",
            config.path.display()
        )));
    }
    if let Some(external) = config.external_blob_dir.as_ref() {
        if manifest
            .members
            .iter()
            .any(|member| member.config.external_blob_dir.as_ref() == Some(external))
        {
            return Err(StoreError::Other(format!(
                "pool external blob path is already configured: {}",
                external.display()
            )));
        }
    }
    Ok(())
}

fn open_required_catalog_database<K: 'static, D: 'static>(
    env: &ManagedEnv,
    txn: &heed::RoTxn<'_>,
    name: &str,
) -> Result<Database<K, D>, StoreError> {
    env.open_database(txn, Some(name))
        .map_err(map_heed)?
        .ok_or_else(|| StoreError::Other(format!("pool {name} database is missing")))
}

fn validate_controlled_manifest(
    bytes: &[u8],
    expected_sha256: Hash,
    bindings: &HashMap<PoolMemberId, PoolMemberRuntimePaths>,
) -> Result<PoolManifest, StoreError> {
    let actual_sha256 = sha256(bytes);
    if actual_sha256 != expected_sha256 {
        return Err(StoreError::Other(format!(
            "live pool manifest SHA-256 differs from controlled authority: expected {}, found {}",
            to_hex(&expected_sha256),
            to_hex(&actual_sha256)
        )));
    }
    let manifest = decode_manifest(bytes)?;
    validate_controlled_manifest_members(&manifest, bindings)?;
    Ok(manifest)
}

fn configured_paths_match(pinned: &Path, live: &Path) -> bool {
    pinned == live
        || fs::canonicalize(pinned)
            .ok()
            .zip(fs::canonicalize(live).ok())
            .is_some_and(|(pinned, live)| pinned == live)
}

fn configured_optional_paths_match(pinned: Option<&Path>, live: Option<&Path>) -> bool {
    match (pinned, live) {
        (Some(pinned), Some(live)) => configured_paths_match(pinned, live),
        (None, None) => true,
        _ => false,
    }
}

fn validate_controlled_manifest_members(
    manifest: &PoolManifest,
    bindings: &HashMap<PoolMemberId, PoolMemberRuntimePaths>,
) -> Result<(), StoreError> {
    if bindings.len() != manifest.members.len() {
        return Err(StoreError::Other(format!(
            "pinned pool topology has {} members, live manifest has {}",
            bindings.len(),
            manifest.members.len()
        )));
    }
    for member in &manifest.members {
        let binding = bindings.get(&member.id).ok_or_else(|| {
            StoreError::Other(format!(
                "live pool member {} is absent from pinned topology",
                member.id
            ))
        })?;
        if !configured_paths_match(&binding.configured_path, &member.config.path)
            || !configured_optional_paths_match(
                binding.configured_external_path.as_deref(),
                member.config.external_blob_dir.as_deref(),
            )
        {
            return Err(StoreError::Other(format!(
                "live pool member {} paths differ from pinned topology",
                member.id
            )));
        }
        if !member.config.external_blob_sync {
            return Err(StoreError::Other(format!(
                "controlled migration requires external_blob_sync=true for pool member {}",
                member.id
            )));
        }
    }
    Ok(())
}

impl PoolStore {
    pub fn open<P: AsRef<Path>>(path: P, config: PoolStoreConfig) -> Result<Self, StoreError> {
        config.temperature.validate()?;
        let mut member_runtime_paths = HashMap::new();
        for binding in &config.member_runtime_paths {
            if member_runtime_paths
                .insert(binding.id, binding.clone())
                .is_some()
            {
                return Err(StoreError::Other(format!(
                    "duplicate runtime path binding for pool member {}",
                    binding.id
                )));
            }
            if binding.configured_external_path.is_some() != binding.runtime_external_path.is_some()
            {
                return Err(StoreError::Other(format!(
                    "incomplete external runtime path binding for pool member {}",
                    binding.id
                )));
            }
        }
        let controlled = !member_runtime_paths.is_empty()
            || config.catalog_lmdb_identity.is_some()
            || config.expected_manifest_sha256.is_some();
        if controlled
            && (member_runtime_paths.is_empty()
                || config.catalog_lmdb_identity.is_none()
                || config.expected_manifest_sha256.is_none())
        {
            return Err(StoreError::Other(
                "controlled Pool open requires catalog identity, exact manifest SHA-256, and every member runtime binding".into(),
            ));
        }
        let path = path.as_ref();
        if !controlled {
            if let Some(guard) = &config.physical_space {
                guard.create_dir_all(path)?;
            } else {
                fs::create_dir_all(path).map_err(StoreError::Io)?;
            }
        }
        let existing_size = match config.catalog_lmdb_identity {
            Some(identity) => pinned_lmdb_data_len(path, identity)?,
            None => fs::metadata(path.join("data.mdb"))
                .map(|metadata| metadata.len())
                .unwrap_or(0),
        };
        let requested = if controlled {
            config.catalog_map_size_bytes.max(MIN_MEMBER_MAP_SIZE_BYTES)
        } else {
            config
                .catalog_map_size_bytes
                .max(existing_size.saturating_add(existing_size / 10))
                .max(MIN_MEMBER_MAP_SIZE_BYTES)
        };
        let requested = align_catalog_map_size_bytes(requested)?;
        let map_size = usize::try_from(requested)
            .map_err(|_| StoreError::Other("pool catalog map size exceeds usize".into()))?;

        let mut options = EnvOpenOptions::new();
        if let Some(guard) = &config.physical_space {
            guard.install(&mut options)?;
        }
        if !controlled {
            options.map_size(map_size);
        }
        options
            .max_dbs(CATALOG_DATABASES)
            .max_readers(CATALOG_MAX_READERS);
        unsafe {
            options.flags(super::env_flags_from_env());
        }
        let env = unsafe {
            match config.catalog_lmdb_identity {
                Some(identity) => ManagedEnv::open_pinned(&options, path, identity),
                None => ManagedEnv::open(&options, path),
            }
        }
        .map_err(|error| {
            StoreError::Other(format!("open pool catalog {}: {error}", path.display()))
        })?;
        if controlled && env.info().map_size < map_size {
            return Err(StoreError::Other(format!(
                "controlled Pool catalog map is {} bytes, below its manifest-owned {} bytes; pre-size it before exact migration",
                env.info().map_size,
                map_size
            )));
        }
        if !controlled {
            let _ = env.clear_stale_readers();
        }
        let (
            manifest_db,
            locations,
            by_member,
            pins,
            last_accessed,
            temperature_state,
            needs_cleanup_rebuild,
        ) = if controlled {
            let rtxn = env.read_txn().map_err(map_heed)?;
            let manifest_db: Database<Bytes, Bytes> =
                open_required_catalog_database(&env, &rtxn, "manifest")?;
            let locations: Database<Bytes, Bytes> =
                open_required_catalog_database(&env, &rtxn, "locations")?;
            let by_member: Database<Bytes, Unit> =
                open_required_catalog_database(&env, &rtxn, "by_member")?;
            let pins: Database<Bytes, Bytes> = open_required_catalog_database(&env, &rtxn, "pins")?;
            let last_accessed: Database<Bytes, Bytes> =
                open_required_catalog_database(&env, &rtxn, "last_accessed")?;
            let temperature_state: Database<Bytes, Bytes> =
                open_required_catalog_database(&env, &rtxn, "temperature_state")?;
            let manifest_bytes = manifest_db
                .get(&rtxn, MANIFEST_KEY)
                .map_err(map_heed)?
                .ok_or_else(|| StoreError::Other("pool manifest is missing".into()))?;
            validate_controlled_manifest(
                manifest_bytes,
                config
                    .expected_manifest_sha256
                    .expect("controlled manifest identity checked above"),
                &member_runtime_paths,
            )?;
            rtxn.commit().map_err(map_heed)?;
            (
                manifest_db,
                locations,
                by_member,
                pins,
                last_accessed,
                temperature_state,
                false,
            )
        } else {
            // Fast path: open existing catalog databases inside a read transaction so
            // reopens never block on an active catalog writer.
            let opened = {
                let rtxn = env.read_txn().map_err(map_heed)?;
                let dbs = (
                    env.open_database::<Bytes, Bytes>(&rtxn, Some("manifest"))
                        .map_err(map_heed)?,
                    env.open_database::<Bytes, Bytes>(&rtxn, Some("locations"))
                        .map_err(map_heed)?,
                    env.open_database::<Bytes, Unit>(&rtxn, Some("by_member"))
                        .map_err(map_heed)?,
                    env.open_database::<Bytes, Bytes>(&rtxn, Some("pins"))
                        .map_err(map_heed)?,
                    env.open_database::<Bytes, Bytes>(&rtxn, Some("last_accessed"))
                        .map_err(map_heed)?,
                    env.open_database::<Bytes, Bytes>(&rtxn, Some("temperature_state"))
                        .map_err(map_heed)?,
                );
                let result = match dbs {
                    (
                        Some(manifest_db),
                        Some(locations),
                        Some(by_member),
                        Some(pins),
                        Some(last_accessed),
                        Some(temperature_state),
                    ) if manifest_db
                        .get(&rtxn, MANIFEST_KEY)
                        .map_err(map_heed)?
                        .is_some() =>
                    {
                        let index_complete = move_cleanup_member_index_is_complete_txn(
                            &temperature_state,
                            &by_member,
                            &rtxn,
                        )?;
                        Some((
                            manifest_db,
                            locations,
                            by_member,
                            pins,
                            last_accessed,
                            temperature_state,
                            !index_complete,
                        ))
                    }
                    _ => None,
                };
                rtxn.commit().map_err(map_heed)?;
                result
            };

            if let Some(existing) = opened {
                existing
            } else {
                let mut wtxn = env.write_txn().map_err(map_heed)?;
                let manifest_db = env
                    .create_database(&mut wtxn, Some("manifest"))
                    .map_err(map_heed)?;
                let locations = env
                    .create_database(&mut wtxn, Some("locations"))
                    .map_err(map_heed)?;
                let by_member = env
                    .create_database(&mut wtxn, Some("by_member"))
                    .map_err(map_heed)?;
                let pins = env
                    .create_database(&mut wtxn, Some("pins"))
                    .map_err(map_heed)?;
                let last_accessed = env
                    .create_database(&mut wtxn, Some("last_accessed"))
                    .map_err(map_heed)?;
                let temperature_state = env
                    .create_database(&mut wtxn, Some("temperature_state"))
                    .map_err(map_heed)?;
                if manifest_db
                    .get(&wtxn, MANIFEST_KEY)
                    .map_err(map_heed)?
                    .is_none()
                {
                    let bytes = encode_manifest(&PoolManifest::default())?;
                    manifest_db
                        .put(&mut wtxn, MANIFEST_KEY, bytes.as_slice())
                        .map_err(map_heed)?;
                }
                let cleanup_rebuild_started = Instant::now();
                let cleanup_rebuild_count = rebuild_move_cleanup_member_index_txn(
                    &temperature_state,
                    &by_member,
                    &mut wtxn,
                )?;
                let cleanup_rebuild_elapsed = cleanup_rebuild_started.elapsed();
                wtxn.commit().map_err(map_heed)?;
                if cleanup_rebuild_count > 0 || cleanup_rebuild_elapsed >= Duration::from_millis(10)
                {
                    eprintln!(
                        "Pool cleanup ownership index rebuild: entries {cleanup_rebuild_count}, elapsed {} us",
                        cleanup_rebuild_elapsed.as_micros()
                    );
                }
                (
                    manifest_db,
                    locations,
                    by_member,
                    pins,
                    last_accessed,
                    temperature_state,
                    false,
                )
            }
        };
        if !controlled && env.info().map_size < map_size {
            unsafe { env.resize(map_size) }.map_err(map_heed)?;
        }

        if controlled {
            validate_move_cleanup_member_index(&temperature_state, &by_member, &env)?;
        } else if needs_cleanup_rebuild {
            let mut wtxn = env.write_txn().map_err(map_heed)?;
            let cleanup_rebuild_started = Instant::now();
            let cleanup_rebuild_count =
                rebuild_move_cleanup_member_index_txn(&temperature_state, &by_member, &mut wtxn)?;
            let cleanup_rebuild_elapsed = cleanup_rebuild_started.elapsed();
            wtxn.commit().map_err(map_heed)?;
            if cleanup_rebuild_count > 0 || cleanup_rebuild_elapsed >= Duration::from_millis(10) {
                eprintln!(
                    "Pool cleanup ownership index rebuild: entries {cleanup_rebuild_count}, elapsed {} us",
                    cleanup_rebuild_elapsed.as_micros()
                );
            }
        }

        let mut temperature_config = config.temperature.clone();
        // Guarded catch-up is append-only. Background relocation has separate
        // publication/retention ownership and must not bypass this writer.
        if config.physical_space.is_some() {
            temperature_config.enabled = false;
        }
        let store = Self {
            inner: Arc::new(PoolStoreInner {
                env,
                catalog_path: path.to_path_buf(),
                manifest_db,
                locations,
                by_member,
                pins,
                last_accessed,
                temperature_state,
                runtime: RwLock::new(RuntimeMembers::default()),
                adaptive: Mutex::new(AdaptivePoolState::new(config.member_failure_cooldown)),
                temperature: Mutex::new(TemperatureRuntime::new(
                    temperature_config.candidate_capacity,
                )),
                temperature_config,
                temperature_access_counter: AtomicU64::new(0),
                temperature_owner: PoolMemberId::new(),
                temperature_cycle: Mutex::new(()),
                temperature_worker: TemperatureWorker::default(),
                member_runtime_paths,
                expected_manifest_sha256: config.expected_manifest_sha256,
                physical_space: config.physical_space,
                skip_last_accessed_on_optimistic_put: config.skip_last_accessed_on_optimistic_put,
            }),
        };
        store.refresh_members()?;
        store.start_temperature_worker()?;
        Ok(store)
    }

    fn start_temperature_worker(&self) -> Result<(), StoreError> {
        if !self.temperature_config.enabled {
            return Ok(());
        }
        self.temperature_worker.start(
            Arc::downgrade(&self.inner),
            self.temperature_config.interval,
        )
    }

    /// Stop this process's background temperature balancer.
    ///
    /// Exact maintenance and recovery commands use this before taking
    /// catalog snapshots so the same Pool handle cannot relocate blobs behind
    /// their authority checks.
    pub fn stop_temperature_worker(&self) -> Result<(), StoreError> {
        self.temperature_worker.stop()
    }

    pub fn add_member(&self, config: PoolMemberConfig) -> Result<PoolMemberId, StoreError> {
        self.add_member_inner(config, false)?
            .ok_or_else(|| StoreError::Other("pool member was not added".into()))
    }

    pub(crate) fn ensure_initial_member(
        &self,
        config: PoolMemberConfig,
    ) -> Result<Option<PoolMemberId>, StoreError> {
        if !self.read_manifest()?.members.is_empty() {
            self.refresh_members()?;
            return Ok(None);
        }
        self.add_member_inner(config, true)
    }

    fn add_member_inner(
        &self,
        config: PoolMemberConfig,
        only_if_empty: bool,
    ) -> Result<Option<PoolMemberId>, StoreError> {
        if !self.member_runtime_paths.is_empty() {
            return Err(StoreError::Other(
                "cannot change pool membership while exact runtime paths are pinned".into(),
            ));
        }
        validate_member_config(&config)?;
        let wtxn = self.env.write_txn().map_err(map_heed)?;
        let manifest = self.manifest_from_txn(&wtxn)?;
        if only_if_empty && !manifest.members.is_empty() {
            drop(wtxn);
            self.refresh_members()?;
            return Ok(None);
        }
        validate_new_member_paths(&manifest, &config)?;
        let id = prepare_member_paths(&config, PoolMemberId::new(), self.physical_space.as_ref())?;
        drop(wtxn);
        let store = Arc::new(open_member_store(
            id,
            &config,
            None,
            self.physical_space.as_ref(),
        )?);

        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let mut manifest = self.manifest_from_txn(&wtxn)?;
        if only_if_empty && !manifest.members.is_empty() {
            drop(wtxn);
            self.refresh_members()?;
            return Ok(None);
        }
        validate_new_member_paths(&manifest, &config)?;
        if manifest.members.iter().any(|member| member.id == id) {
            return Err(StoreError::Other(format!(
                "pool member identity is already configured: {id}"
            )));
        }
        manifest.members.push(MemberRecord {
            id,
            state: PoolMemberState::Active,
            config,
        });
        manifest.generation = manifest.generation.saturating_add(1);
        let encoded_manifest = encode_manifest(&manifest)?;
        self.manifest_db
            .put(&mut wtxn, MANIFEST_KEY, encoded_manifest.as_slice())
            .map_err(map_heed)?;
        wtxn.commit().map_err(map_heed)?;

        let mut runtime = self
            .runtime
            .write()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        runtime.generation = Some(manifest.generation);
        runtime.stores.insert(id, store);
        let member = manifest
            .members
            .iter()
            .find(|member| member.id == id)
            .expect("new pool member is in committed manifest");
        runtime.read_gates.insert(
            id,
            Arc::new(ConcurrencyGate::new(member.config.max_read_concurrency)),
        );
        runtime.write_gates.insert(
            id,
            Arc::new(ConcurrencyGate::new(member.config.max_write_concurrency)),
        );
        runtime.errors.remove(&id);
        runtime.manifest_bytes = Some(encoded_manifest);
        runtime.manifest = Some(manifest);
        Ok(Some(id))
    }

    pub fn begin_drain(&self, id: PoolMemberId) -> Result<(), StoreError> {
        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let mut manifest = self.manifest_from_txn(&wtxn)?;
        let has_other_active = manifest
            .members
            .iter()
            .any(|member| member.id != id && member.state == PoolMemberState::Active);
        let member = manifest
            .members
            .iter_mut()
            .find(|member| member.id == id)
            .ok_or_else(|| StoreError::Other(format!("unknown pool member {id}")))?;
        if member.state == PoolMemberState::Draining {
            return Ok(());
        }
        if !has_other_active && self.member_has_locations_txn(&wtxn, id)? {
            return Err(StoreError::Other(
                "cannot drain the final member while it still owns blobs".into(),
            ));
        }
        member.state = PoolMemberState::Draining;
        manifest.generation = manifest.generation.saturating_add(1);
        self.put_manifest_txn(&mut wtxn, &manifest)?;
        wtxn.commit().map_err(map_heed)?;
        self.refresh_members()?;
        Ok(())
    }

    pub fn update_member_limits(
        &self,
        id: PoolMemberId,
        capacity_bytes: u64,
        max_read_concurrency: u32,
        max_write_concurrency: u32,
    ) -> Result<(), StoreError> {
        if capacity_bytes == 0 || max_read_concurrency == 0 || max_write_concurrency == 0 {
            return Err(StoreError::Other(
                "pool member capacity and concurrency limits must be non-zero".into(),
            ));
        }
        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let mut manifest = self.manifest_from_txn(&wtxn)?;
        let member = manifest
            .members
            .iter_mut()
            .find(|member| member.id == id)
            .ok_or_else(|| StoreError::Other(format!("unknown pool member {id}")))?;
        member.config.capacity_bytes = capacity_bytes;
        member.config.max_read_concurrency = max_read_concurrency;
        member.config.max_write_concurrency = max_write_concurrency;
        manifest.generation = manifest.generation.saturating_add(1);
        self.put_manifest_txn(&mut wtxn, &manifest)?;
        wtxn.commit().map_err(map_heed)?;
        self.refresh_members()
    }

    pub fn update_member_temperature_watermarks(
        &self,
        id: PoolMemberId,
        low_percent: u8,
        high_percent: u8,
    ) -> Result<(), StoreError> {
        if low_percent >= high_percent || high_percent > 100 {
            return Err(StoreError::Other(
                "pool temperature watermarks must satisfy 0 <= low < high <= 100".into(),
            ));
        }
        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let mut manifest = self.manifest_from_txn(&wtxn)?;
        let member = manifest
            .members
            .iter_mut()
            .find(|member| member.id == id)
            .ok_or_else(|| StoreError::Other(format!("unknown pool member {id}")))?;
        member.config.temperature_low_watermark_percent = low_percent;
        member.config.temperature_high_watermark_percent = high_percent;
        manifest.generation = manifest.generation.saturating_add(1);
        self.put_manifest_txn(&mut wtxn, &manifest)?;
        wtxn.commit().map_err(map_heed)?;
        self.refresh_members()
    }

    pub fn remove_member(&self, id: PoolMemberId) -> Result<(), StoreError> {
        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let mut manifest = self.manifest_from_txn(&wtxn)?;
        let index = manifest
            .members
            .iter()
            .position(|member| member.id == id)
            .ok_or_else(|| StoreError::Other(format!("unknown pool member {id}")))?;
        if manifest.members[index].state != PoolMemberState::Draining {
            return Err(StoreError::Other(
                "pool member must be draining before removal".into(),
            ));
        }
        if self.member_has_locations_txn(&wtxn, id)? {
            return Err(StoreError::Other(format!(
                "pool member {id} still owns blob(s)"
            )));
        }
        manifest.members.remove(index);
        manifest.generation = manifest.generation.saturating_add(1);
        self.put_manifest_txn(&mut wtxn, &manifest)?;
        wtxn.commit().map_err(map_heed)?;
        self.refresh_members()?;
        Ok(())
    }

    pub fn member(&self, id: PoolMemberId) -> Result<PoolMemberStatus, StoreError> {
        self.refresh_members()?;
        let manifest = self.read_manifest()?;
        let member = manifest
            .members
            .iter()
            .find(|member| member.id == id)
            .ok_or_else(|| StoreError::Other(format!("unknown pool member {id}")))?;
        let located_blobs = if manifest.members.len() == 1 {
            let rtxn = self.env.read_txn().map_err(map_heed)?;
            self.by_member.len(&rtxn).map_err(map_heed)?
        } else {
            self.count_member_locations(id)?
        };
        let runtime = self
            .runtime
            .read()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        let (logical_bytes, available, last_error) = match runtime.stores.get(&id) {
            Some(store) => match store.stats() {
                Ok(stats) => (stats.total_bytes, true, None),
                Err(error) => (0, false, Some(error.to_string())),
            },
            None => (0, false, runtime.errors.get(&id).cloned()),
        };
        Ok(PoolMemberStatus {
            id,
            state: member.state,
            path: member.config.path.clone(),
            capacity_bytes: member.config.capacity_bytes,
            map_size_bytes: member.config.map_size_bytes,
            external_blob_dir: member.config.external_blob_dir.clone(),
            external_blob_min_bytes: member.config.external_blob_min_bytes,
            external_blob_sync: member.config.external_blob_sync,
            external_pack_target_bytes: member.config.external_pack_target_bytes,
            max_read_concurrency: member.config.max_read_concurrency,
            max_write_concurrency: member.config.max_write_concurrency,
            temperature_low_watermark_percent: member.config.temperature_low_watermark_percent,
            temperature_high_watermark_percent: member.config.temperature_high_watermark_percent,
            logical_bytes,
            located_blobs,
            available,
            last_error,
        })
    }

    pub fn members(&self) -> Result<Vec<PoolMemberStatus>, StoreError> {
        let manifest = self.read_manifest()?;
        manifest
            .members
            .iter()
            .map(|member| self.member(member.id))
            .collect()
    }

    /// Constant-time member status summary that avoids scanning `by_member`.
    ///
    /// Single-member pools report exact `by_member.len()`; multi-member pools
    /// report each open member's transactional LMDB blob count.
    pub fn members_summary(&self) -> Result<Vec<PoolMemberStatus>, StoreError> {
        self.refresh_members()?;
        let manifest = self.read_manifest()?;
        let single_member_count = if manifest.members.len() == 1 {
            let rtxn = self.env.read_txn().map_err(map_heed)?;
            Some(self.by_member.len(&rtxn).map_err(map_heed)?)
        } else {
            None
        };
        let runtime = self
            .runtime
            .read()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        let mut statuses = Vec::with_capacity(manifest.members.len());
        for member in &manifest.members {
            let (logical_bytes, member_blob_count, available, last_error) =
                match runtime.stores.get(&member.id) {
                    Some(store) => match store.stats() {
                        Ok(stats) => (stats.total_bytes, stats.count as u64, true, None),
                        Err(error) => (0, 0, false, Some(error.to_string())),
                    },
                    None => (0, 0, false, runtime.errors.get(&member.id).cloned()),
                };
            statuses.push(PoolMemberStatus {
                id: member.id,
                state: member.state,
                path: member.config.path.clone(),
                capacity_bytes: member.config.capacity_bytes,
                map_size_bytes: member.config.map_size_bytes,
                external_blob_dir: member.config.external_blob_dir.clone(),
                external_blob_min_bytes: member.config.external_blob_min_bytes,
                external_blob_sync: member.config.external_blob_sync,
                external_pack_target_bytes: member.config.external_pack_target_bytes,
                max_read_concurrency: member.config.max_read_concurrency,
                max_write_concurrency: member.config.max_write_concurrency,
                temperature_low_watermark_percent: member.config.temperature_low_watermark_percent,
                temperature_high_watermark_percent: member
                    .config
                    .temperature_high_watermark_percent,
                logical_bytes,
                located_blobs: single_member_count.unwrap_or(member_blob_count),
                available,
                last_error,
            });
        }
        Ok(statuses)
    }

    pub fn blob_location(&self, hash: &Hash) -> Result<Option<PoolMemberId>, StoreError> {
        Ok(self
            .read_location(hash)?
            .map(LocationRecord::preferred_member))
    }

    pub fn put_sync(&self, hash: Hash, data: &[u8]) -> Result<bool, StoreError> {
        if sha256(data) != hash {
            return Err(StoreError::Other(
                "pool rejected bytes that do not match their hash".into(),
            ));
        }
        self.put_hash_checked_input(hash, data)
    }

    // Both the single entry point and the batch preflight verify the supplied
    // bytes. Always verify the stored copy independently before acknowledging it.
    fn put_hash_checked_input(&self, hash: Hash, data: &[u8]) -> Result<bool, StoreError> {
        if let Some(location) = self.read_location(&hash)? {
            match self.read_verified_location(&hash, location) {
                Ok(Some(_)) => {
                    if matches!(location, LocationRecord::Pending { .. }) {
                        self.finalize_pending(hash, location)?;
                    }
                    return Ok(false);
                }
                Ok(None) | Err(_) => return self.repair_location(hash, data, location),
            }
        }

        let target = self.choose_write_member(data.len() as u64, None)?;
        let pending = LocationRecord::Pending {
            member: target,
            size: data.len() as u64,
        };
        let location = self.reserve_if_absent(hash, pending)?;
        if location != pending {
            match self.read_verified_location(&hash, location) {
                Ok(Some(_)) => {
                    if matches!(location, LocationRecord::Pending { .. }) {
                        self.finalize_pending(hash, location)?;
                    }
                    return Ok(false);
                }
                Ok(None) | Err(_) => return self.repair_location(hash, data, location),
            }
        }

        let target = location.preferred_member();
        let store = self.get_member(target)?;
        match self.write_verified_member(target, &store, hash, data) {
            Ok(inserted) => {
                self.finalize_pending(hash, location)?;
                Ok(inserted)
            }
            Err(error)
                if self
                    .physical_space
                    .as_ref()
                    .is_some_and(|guard| guard.stop_after_write_error(&error)) =>
            {
                return Err(self.physical_space.as_ref().unwrap().refusal_error().into())
            }
            Err(_) => {
                let mut excluded = HashSet::new();
                excluded.insert(target);
                self.repair_location_excluding(hash, data, location, excluded)
            }
        }
    }

    pub fn put_many_report_sync(
        &self,
        items: &[(Hash, Vec<u8>)],
    ) -> Result<PutManyReport, StoreError> {
        self.put_many_report_sync_with_existing_verification(items, true)
    }

    /// Insert a locally generated content-addressed batch while trusting
    /// catalogued committed locations. Pending locations still take the
    /// ordinary repair path; stored and moving locations need no payload read.
    pub fn put_many_optimistic_report_sync(
        &self,
        items: &[(Hash, Vec<u8>)],
    ) -> Result<PutManyReport, StoreError> {
        self.put_many_report_sync_with_existing_verification(items, false)
    }

    fn put_many_report_sync_with_existing_verification(
        &self,
        items: &[(Hash, Vec<u8>)],
        verify_existing: bool,
    ) -> Result<PutManyReport, StoreError> {
        // Coalesce up to 65,536 sorted blobs per member+catalog commit so one
        // 256-author index flush sweeps each B-tree monotonically once without
        // splitting across commits while keeping dirty LMDB pages bounded (~530 MiB).
        const POOL_PUT_MANY_COMMIT_CHUNK: usize = 65_536;
        self.put_many_report_sync_with_chunk_size(
            items,
            verify_existing,
            POOL_PUT_MANY_COMMIT_CHUNK,
        )
    }

    pub(crate) fn put_many_report_sync_with_chunk_size(
        &self,
        items: &[(Hash, Vec<u8>)],
        verify_existing: bool,
        chunk_size: usize,
    ) -> Result<PutManyReport, StoreError> {
        let mut seen = HashSet::new();
        let mut unique = Vec::with_capacity(items.len());
        let mut ordered = Vec::with_capacity(items.len());
        for (hash, data) in items {
            if sha256(data) != *hash {
                return Err(StoreError::Other(
                    "pool rejected batch bytes that do not match their hash".into(),
                ));
            }
            if seen.insert(*hash) {
                unique.push((*hash, data));
                ordered.push((*hash, data.len() as u64));
            }
        }
        // Sort unique hashes once so every catalog/member LMDB lookup and
        // write walks B-tree pages monotonically left-to-right.
        unique.sort_unstable_by_key(|(hash, _)| *hash);

        let chunk_size = chunk_size.max(1);
        let mut inserted = HashSet::new();
        for chunk in unique.chunks(chunk_size) {
            self.put_many_unique_chunk(chunk, verify_existing, &mut inserted)?;
        }
        Ok(put_many_report(items.len(), &ordered, &inserted))
    }

    fn put_many_unique_chunk(
        &self,
        unique: &[(Hash, &Vec<u8>)],
        verify_existing: bool,
        inserted: &mut HashSet<Hash>,
    ) -> Result<(), StoreError> {
        let mut existing_to_check = Vec::new();
        let mut missing = Vec::new();
        const POOL_PREWARM_SLICE_LEN: usize = 16;
        if unique.len() >= 128 {
            let workers = (unique.len() / POOL_PREWARM_SLICE_LEN).clamp(2, 64);
            let next = std::sync::atomic::AtomicUsize::new(0);
            let chunk_results: Vec<
                Result<(Vec<(Hash, &Vec<u8>)>, Vec<(Hash, &Vec<u8>)>), StoreError>,
            > = std::thread::scope(|scope| {
                let next = &next;
                let handles = (0..workers)
                    .map(|_| {
                        scope.spawn(move || {
                            let rtxn = self.env.read_txn().map_err(map_heed)?;
                            let mut chunk_existing = Vec::new();
                            let mut chunk_missing = Vec::new();
                            loop {
                                let start =
                                    next.fetch_add(POOL_PREWARM_SLICE_LEN, Ordering::Relaxed);
                                if start >= unique.len() {
                                    break;
                                }
                                let end = (start + POOL_PREWARM_SLICE_LEN).min(unique.len());
                                for &(hash, data) in &unique[start..end] {
                                    if let Some(encoded) =
                                        self.locations.get(&rtxn, &hash).map_err(map_heed)?
                                    {
                                        let location = LocationRecord::decode(encoded)?;
                                        if verify_existing
                                            || matches!(location, LocationRecord::Pending { .. })
                                        {
                                            chunk_existing.push((hash, data));
                                        }
                                    } else {
                                        chunk_missing.push((hash, data));
                                    }
                                }
                            }
                            Ok((chunk_existing, chunk_missing))
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
                    .collect()
            });
            for result in chunk_results {
                let (chunk_existing, chunk_missing) = result?;
                existing_to_check.extend(chunk_existing);
                missing.extend(chunk_missing);
            }
            existing_to_check.sort_unstable_by_key(|(hash, _)| *hash);
            missing.sort_unstable_by_key(|(hash, _)| *hash);
        } else {
            let rtxn = self.env.read_txn().map_err(map_heed)?;
            for &(hash, data) in unique {
                if let Some(encoded) = self.locations.get(&rtxn, &hash).map_err(map_heed)? {
                    let location = LocationRecord::decode(encoded)?;
                    if verify_existing || matches!(location, LocationRecord::Pending { .. }) {
                        existing_to_check.push((hash, data));
                    }
                } else {
                    missing.push((hash, data));
                }
            }
        }
        for (hash, data) in existing_to_check {
            if self.put_hash_checked_input(hash, data)? {
                inserted.insert(hash);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }

        // Write and SHA-256 verify blobs on target members BEFORE publishing
        // their `Stored` locations in one single catalog transaction. This
        // eliminates the intermediate `Pending` catalog commit + fdatasync and
        // never leaves stale `Pending` records on member failure or crash.
        let assignments = self.choose_write_members_for_batch(&missing)?;
        let mut by_target: BTreeMap<PoolMemberId, Vec<(Hash, &Vec<u8>)>> = BTreeMap::new();
        for (hash, data, target) in assignments {
            by_target.entry(target).or_default().push((hash, data));
        }

        let mut verified_plans: Vec<(Hash, &Vec<u8>, PoolMemberId)> =
            Vec::with_capacity(missing.len());
        let mut fallback_items: Vec<(Hash, &Vec<u8>)> = Vec::new();
        for (target, items) in by_target {
            let (store, gate) = self.get_member_and_gate(target, true)?;
            let permit = gate.acquire()?;
            // `missing` is strictly sorted by hash, so `batch` is strictly sorted.
            let batch: Vec<(Hash, &[u8])> = items
                .iter()
                .map(|(hash, data)| (*hash, data.as_slice()))
                .collect();
            let sorted_hashes: Vec<Hash> = batch.iter().map(|(hash, _)| *hash).collect();
            let started = Instant::now();
            let result = store.put_many_refs_report_sync(&batch);
            let bytes = batch.iter().map(|(_, data)| data.len()).sum::<usize>();
            self.record_write(target, started.elapsed(), bytes, result.is_ok());
            let mut report = match result {
                Ok(report) => report,
                Err(error)
                    if self
                        .physical_space
                        .as_ref()
                        .is_some_and(|guard| guard.stop_after_write_error(&error)) =>
                {
                    return Err(self.physical_space.as_ref().unwrap().refusal_error().into())
                }
                Err(_) => {
                    drop(permit);
                    fallback_items.extend(items);
                    continue;
                }
            };

            let read_gate = self.member_gate(target, false)?;
            let _read_permit = read_gate.acquire()?;
            let mut verify_started = Instant::now();
            let mut verify_outcome = store.verify_many_committed_sync(&sorted_hashes);

            // If some hashes were already uncatalogued on the member and at
            // least one pre-existing copy was corrupt, repair only those
            // pre-existing orphans and retry once.
            if matches!(verify_outcome, Ok(VerifyBatchOutcome::Corrupt))
                && report.inserted < batch.len()
            {
                let newly_inserted: HashSet<Hash> =
                    report.inserted_hashes.iter().copied().collect();
                let mut repaired_any = false;
                for hash in &sorted_hashes {
                    if !newly_inserted.contains(hash)
                        && store
                            .get_sync(hash)?
                            .is_some_and(|existing| sha256(&existing) != *hash)
                    {
                        store.delete_sync(hash)?;
                        repaired_any = true;
                    }
                }
                if repaired_any {
                    let retry_started = Instant::now();
                    let retry_result = store.put_many_refs_report_sync(&batch);
                    self.record_write(target, retry_started.elapsed(), bytes, retry_result.is_ok());
                    report = match retry_result {
                        Ok(report) => report,
                        Err(error)
                            if self
                                .physical_space
                                .as_ref()
                                .is_some_and(|guard| guard.stop_after_write_error(&error)) =>
                        {
                            return Err(self
                                .physical_space
                                .as_ref()
                                .unwrap()
                                .refusal_error()
                                .into())
                        }
                        Err(_) => {
                            drop(_read_permit);
                            drop(permit);
                            fallback_items.extend(items);
                            continue;
                        }
                    };
                    verify_started = Instant::now();
                    verify_outcome = store.verify_many_committed_sync(&sorted_hashes);
                }
            }

            match verify_outcome {
                Ok(VerifyBatchOutcome::Verified) => {
                    self.record_read(target, verify_started.elapsed(), true);
                    let _ = report;
                    for (hash, data) in items {
                        verified_plans.push((hash, data, target));
                    }
                }
                Ok(VerifyBatchOutcome::Missing) => {
                    self.record_read(target, verify_started.elapsed(), true);
                    return Err(StoreError::Other(format!(
                        "pool member {target} lost a committed batch write"
                    )));
                }
                Ok(VerifyBatchOutcome::Corrupt) => {
                    self.record_read(target, verify_started.elapsed(), false);
                    return Err(StoreError::Other(format!(
                        "pool member {target} returned corrupt bytes"
                    )));
                }
                Err(error) => {
                    self.record_read(target, verify_started.elapsed(), false);
                    return Err(error);
                }
            }
        }

        for (hash, data) in fallback_items {
            if self.put_hash_checked_input(hash, data)? {
                inserted.insert(hash);
            }
        }
        if verified_plans.is_empty() {
            return Ok(());
        }
        verified_plans.sort_unstable_by_key(|(hash, _, _)| *hash);

        // Prewarm catalog leaf pages in parallel before taking the single write
        // transaction so locations + by_member (+ optional last_accessed) commit
        // in one monotonic pass without cold HDD page faults.
        let write_last_accessed = verify_existing || !self.skip_last_accessed_on_optimistic_put;
        if verified_plans.len() >= 128 {
            let workers = (verified_plans.len() / POOL_PREWARM_SLICE_LEN).clamp(2, 64);
            let next = std::sync::atomic::AtomicUsize::new(0);
            std::thread::scope(|scope| {
                let next = &next;
                let verified_plans = &verified_plans;
                let handles = (0..workers)
                    .map(|_| {
                        scope.spawn(move || -> Result<(), StoreError> {
                            let rtxn = self.env.read_txn().map_err(map_heed)?;
                            loop {
                                let start =
                                    next.fetch_add(POOL_PREWARM_SLICE_LEN, Ordering::Relaxed);
                                if start >= verified_plans.len() {
                                    break;
                                }
                                let end =
                                    (start + POOL_PREWARM_SLICE_LEN).min(verified_plans.len());
                                let chunk = &verified_plans[start..end];
                                for &(hash, _, _) in chunk {
                                    let _ = self.locations.get(&rtxn, &hash).map_err(map_heed)?;
                                }
                                for &(hash, _, target) in chunk {
                                    let _ = self
                                        .by_member
                                        .get(&rtxn, &member_hash_key(target, hash))
                                        .map_err(map_heed)?;
                                }
                                if write_last_accessed {
                                    for &(hash, _, _) in chunk {
                                        let _ = self
                                            .last_accessed
                                            .get(&rtxn, &hash)
                                            .map_err(map_heed)?;
                                    }
                                }
                            }
                            Ok(())
                        })
                    })
                    .collect::<Vec<_>>();
                let mut first_err = None;
                for handle in handles {
                    if let Err(err) = handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    {
                        first_err.get_or_insert(err);
                    }
                }
                if let Some(err) = first_err {
                    return Err(err);
                }
                Ok(())
            })?;
        }

        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let manifest = self.manifest_from_txn(&wtxn)?;
        let mut target_still_present = BTreeMap::new();
        let mut all_targets_present = true;
        for &(_, _, target) in &verified_plans {
            let present = *target_still_present
                .entry(target)
                .or_insert_with(|| manifest.members.iter().any(|member| member.id == target));
            if !present {
                all_targets_present = false;
                break;
            }
        }
        if !all_targets_present {
            drop(wtxn);
            for (hash, data, _) in verified_plans {
                if self.put_hash_checked_input(hash, data)? {
                    inserted.insert(hash);
                }
            }
            return Ok(());
        }

        let mut committed_plans = Vec::with_capacity(verified_plans.len());
        let mut raced = Vec::new();
        for (hash, data, target) in verified_plans {
            let stored = LocationRecord::Stored {
                member: target,
                size: data.len() as u64,
            }
            .encode();
            match self
                .locations
                .put_with_flags(&mut wtxn, PutFlags::NO_OVERWRITE, &hash, &stored)
            {
                Ok(()) => committed_plans.push((hash, target)),
                Err(HeedError::Mdb(MdbError::KeyExist)) => raced.push((hash, data)),
                Err(err) => return Err(map_heed(err)),
            }
        }
        let mut by_member_plans: BTreeMap<PoolMemberId, Vec<Hash>> = BTreeMap::new();
        for &(hash, target) in &committed_plans {
            by_member_plans.entry(target).or_default().push(hash);
        }
        for (target, hashes) in by_member_plans {
            for hash in hashes {
                self.by_member
                    .put(&mut wtxn, &member_hash_key(target, hash), &())
                    .map_err(map_heed)?;
            }
        }
        if write_last_accessed {
            let access_encoded = AccessRecord::new(unix_timestamp_now()).encode();
            for &(hash, _) in &committed_plans {
                self.last_accessed
                    .put(&mut wtxn, &hash, &access_encoded)
                    .map_err(map_heed)?;
            }
        }
        wtxn.commit().map_err(map_heed)?;

        for (hash, _) in committed_plans {
            inserted.insert(hash);
        }
        for (hash, data) in raced {
            if self.put_hash_checked_input(hash, data)? {
                inserted.insert(hash);
            }
        }
        Ok(())
    }

    pub fn put_many_sync(&self, items: &[(Hash, Vec<u8>)]) -> Result<usize, StoreError> {
        self.put_many_report_sync(items)
            .map(|report| report.inserted)
    }

    pub fn put_many_optimistic_sync(&self, items: &[(Hash, Vec<u8>)]) -> Result<usize, StoreError> {
        self.put_many_optimistic_report_sync(items)
            .map(|report| report.inserted)
    }

    pub fn get_sync(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(location) = self.read_location(hash)? else {
            return Ok(None);
        };
        let data = self.read_verified_location(hash, location)?;
        if data.is_some() && matches!(location, LocationRecord::Pending { .. }) {
            self.finalize_pending(*hash, location)?;
        }
        if data.is_some() {
            self.sample_temperature_access(*hash, location);
        }
        Ok(data)
    }

    /// Sync batched get preserving caller order, deduplicating repeated hashes,
    /// resolving catalog locations in one pass, and reading verified payloads in
    /// sorted per-member batches (in parallel across distinct members).
    pub fn get_many_sync(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        if hashes.len() == 1 {
            return Ok(vec![self.get_sync(&hashes[0])?]);
        }

        let mut indexed: Vec<(Hash, usize)> = hashes
            .iter()
            .copied()
            .enumerate()
            .map(|(idx, hash)| (hash, idx))
            .collect();
        indexed.sort_unstable_by_key(|(hash, _)| *hash);

        let mut unique: Vec<Hash> = Vec::with_capacity(indexed.len());
        for (hash, _) in &indexed {
            if unique.last() != Some(hash) {
                unique.push(*hash);
            }
        }

        let locations = self.lookup_sorted_locations(&unique)?;

        // Determine per-entry member read order (single member for Stored/Pending,
        // adaptive-ordered [primary, fallback] for Moving).
        let mut candidate_order: Vec<[Option<PoolMemberId>; 2]> = vec![[None, None]; unique.len()];
        let mut moving_indices = Vec::new();
        for (u_idx, location) in locations.iter().enumerate() {
            match *location {
                Some(
                    LocationRecord::Pending { member, .. } | LocationRecord::Stored { member, .. },
                ) => {
                    candidate_order[u_idx] = [Some(member), None];
                }
                Some(LocationRecord::Moving { source, target, .. }) => {
                    candidate_order[u_idx] = [Some(target), Some(source)];
                    moving_indices.push(u_idx);
                }
                None => {}
            }
        }
        if !moving_indices.is_empty() {
            let mut adaptive = self
                .adaptive
                .lock()
                .map_err(|_| StoreError::Other("pool adaptive lock poisoned".into()))?;
            for u_idx in moving_indices {
                let mut pair = [
                    candidate_order[u_idx][0].unwrap(),
                    candidate_order[u_idx][1].unwrap(),
                ];
                adaptive.order_reads(&mut pair);
                candidate_order[u_idx] = [Some(pair[0]), Some(pair[1])];
            }
        }

        type BatchItem = (usize, Hash, LocationRecord);
        type ReadOutcome = (
            usize,
            Hash,
            LocationRecord,
            Result<Option<Vec<u8>>, StoreError>,
        );

        let mut unique_values: Vec<Option<Vec<u8>>> = vec![None; unique.len()];
        let mut errors: Vec<Option<StoreError>> = (0..unique.len()).map(|_| None).collect();
        let mut pending_to_finalize: Vec<(Hash, LocationRecord)> = Vec::new();

        for is_primary_pass in [true, false] {
            let mut by_member: BTreeMap<PoolMemberId, Vec<BatchItem>> = BTreeMap::new();
            for (u_idx, (&hash, location)) in unique.iter().zip(&locations).enumerate() {
                if unique_values[u_idx].is_some() {
                    continue;
                }
                let Some(location) = *location else {
                    continue;
                };
                let candidate = if is_primary_pass {
                    candidate_order[u_idx][0]
                } else {
                    candidate_order[u_idx][1]
                };
                if let Some(member_id) = candidate {
                    by_member
                        .entry(member_id)
                        .or_default()
                        .push((u_idx, hash, location));
                }
            }
            if by_member.is_empty() {
                break;
            }

            let read_member =
                |member_id: PoolMemberId, items: Vec<BatchItem>| -> Vec<ReadOutcome> {
                    let (store, gate) = match self.get_member_and_gate(member_id, false) {
                        Ok(pair) => pair,
                        Err(error) => {
                            let msg = error.to_string();
                            return items
                                .into_iter()
                                .map(|(idx, hash, loc)| {
                                    (idx, hash, loc, Err(StoreError::Other(msg.clone())))
                                })
                                .collect();
                        }
                    };
                    let _permit = match gate.acquire() {
                        Ok(permit) => permit,
                        Err(error) => {
                            let msg = error.to_string();
                            return items
                                .into_iter()
                                .map(|(idx, hash, loc)| {
                                    (idx, hash, loc, Err(StoreError::Other(msg.clone())))
                                })
                                .collect();
                        }
                    };
                    let member_hashes: Vec<Hash> = items.iter().map(|(_, h, _)| *h).collect();
                    let started = Instant::now();
                    let raw_values = match store.get_many_sync(&member_hashes) {
                        Ok(values) => values,
                        Err(error) => {
                            self.record_read(member_id, started.elapsed(), false);
                            let msg = error.to_string();
                            return items
                                .into_iter()
                                .map(|(idx, hash, loc)| {
                                    (idx, hash, loc, Err(StoreError::Other(msg.clone())))
                                })
                                .collect();
                        }
                    };

                    // Verify SHA-256 across all returned payloads (in parallel for large batches).
                    let verified: Vec<Result<Option<Vec<u8>>, StoreError>> =
                        verify_batch_payloads(member_id, &member_hashes, raw_values);
                    let all_ok = verified.iter().all(Result::is_ok);
                    self.record_read(member_id, started.elapsed(), all_ok);

                    items
                        .into_iter()
                        .zip(verified)
                        .map(|((idx, hash, loc), outcome)| (idx, hash, loc, outcome))
                        .collect()
                };

            let member_batches: Vec<(PoolMemberId, Vec<BatchItem>)> =
                by_member.into_iter().collect();
            let member_results = if member_batches.len() == 1 {
                let (member_id, items) = member_batches.into_iter().next().unwrap();
                vec![read_member(member_id, items)]
            } else {
                std::thread::scope(|scope| {
                    let handles: Vec<_> = member_batches
                        .into_iter()
                        .map(|(member_id, items)| {
                            scope.spawn(move || read_member(member_id, items))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|handle| handle.join().expect("pool get_many worker panicked"))
                        .collect()
                })
            };

            for batch_outcomes in member_results {
                for (u_idx, hash, loc, outcome) in batch_outcomes {
                    match outcome {
                        Ok(Some(data)) => {
                            unique_values[u_idx] = Some(data);
                            errors[u_idx] = None;
                            if matches!(loc, LocationRecord::Pending { .. }) {
                                pending_to_finalize.push((hash, loc));
                            }
                            self.sample_temperature_access(hash, loc);
                        }
                        Ok(None) => {}
                        Err(err) => {
                            errors[u_idx].get_or_insert(err);
                        }
                    }
                }
            }
        }

        for (u_idx, error) in errors.into_iter().enumerate() {
            if unique_values[u_idx].is_none() {
                if let Some(error) = error {
                    return Err(error);
                }
            }
        }

        for (hash, location) in pending_to_finalize {
            self.finalize_pending(hash, location)?;
        }

        let mut out: Vec<Option<Vec<u8>>> = vec![None; hashes.len()];
        let mut u_idx = 0usize;
        let mut vals = unique_values.into_iter();
        let mut current_val = vals.next().flatten();
        for i in 0..indexed.len() {
            let (hash, orig_idx) = indexed[i];
            let next_same = indexed.get(i + 1).is_some_and(|(h, _)| *h == hash);
            if next_same {
                out[orig_idx] = current_val.clone();
            } else {
                out[orig_idx] = current_val.take();
                u_idx += 1;
                if u_idx < unique.len() {
                    current_val = vals.next().flatten();
                }
            }
        }

        Ok(out)
    }

    fn lookup_sorted_locations(
        &self,
        sorted_hashes: &[Hash],
    ) -> Result<Vec<Option<LocationRecord>>, StoreError> {
        if sorted_hashes.len() >= 32 {
            type LocationChunk = Result<Vec<(usize, Option<LocationRecord>)>, StoreError>;
            const LOOKUP_SLICE_LEN: usize = 16;
            let workers = (sorted_hashes.len() / LOOKUP_SLICE_LEN).clamp(2, 64);
            let next = std::sync::atomic::AtomicUsize::new(0);
            let chunks: Vec<LocationChunk> = std::thread::scope(|scope| {
                let next = &next;
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        scope.spawn(move || {
                            let rtxn = self.env.read_txn().map_err(map_heed)?;
                            let mut local = Vec::new();
                            loop {
                                let start = next.fetch_add(LOOKUP_SLICE_LEN, Ordering::Relaxed);
                                if start >= sorted_hashes.len() {
                                    break;
                                }
                                let end = (start + LOOKUP_SLICE_LEN).min(sorted_hashes.len());
                                for (offset, hash) in sorted_hashes[start..end].iter().enumerate() {
                                    let loc = self
                                        .locations
                                        .get(&rtxn, hash)
                                        .map_err(map_heed)?
                                        .map(LocationRecord::decode)
                                        .transpose()?;
                                    local.push((start + offset, loc));
                                }
                            }
                            Ok(local)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
                    .collect()
            });
            let mut out = vec![None; sorted_hashes.len()];
            for chunk in chunks {
                for (idx, loc) in chunk? {
                    out[idx] = loc;
                }
            }
            return Ok(out);
        }

        let rtxn = self.env.read_txn().map_err(map_heed)?;
        sorted_hashes
            .iter()
            .map(|hash| {
                self.locations
                    .get(&rtxn, hash)
                    .map_err(map_heed)?
                    .map(LocationRecord::decode)
                    .transpose()
            })
            .collect()
    }

    pub fn get_range_sync(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(data) = self.get_sync(hash)? else {
            return Ok(None);
        };
        slice_blob_range(&data, start, end_inclusive).map(Some)
    }

    pub fn blob_size_sync(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        Ok(self.read_location(hash)?.map(LocationRecord::size))
    }

    /// Verify every hash in `hashes` against its catalog size and physical
    /// member payload using one catalog transaction and coalesced member reads.
    ///
    /// Returns `Ok(Some(size))` for verified blobs, `Ok(None)` when a hash is
    /// absent from the catalog or missing from its member(s), and `Err(...)` on
    /// member I/O errors or corrupt/size-mismatched payloads.
    pub fn verify_blobs_sync(&self, hashes: &[Hash]) -> Result<Vec<Option<u64>>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }

        let locations = {
            let rtxn = self.env.read_txn().map_err(map_heed)?;
            hashes
                .iter()
                .map(|hash| {
                    self.locations
                        .get(&rtxn, hash)
                        .map_err(map_heed)?
                        .map(LocationRecord::decode)
                        .transpose()
                })
                .collect::<Result<Vec<_>, _>>()?
        };

        let mut verified_sizes: Vec<Option<u64>> = vec![None; hashes.len()];
        let mut errors: Vec<Option<StoreError>> = (0..hashes.len()).map(|_| None).collect();
        let mut pending_to_finalize: Vec<(Hash, LocationRecord)> = Vec::new();

        for candidate_idx in 0..2 {
            let mut by_member: BTreeMap<PoolMemberId, Vec<(usize, Hash, LocationRecord)>> =
                BTreeMap::new();
            for (idx, (&hash, location)) in hashes.iter().zip(&locations).enumerate() {
                if verified_sizes[idx].is_some() {
                    continue;
                }
                let Some(location) = *location else {
                    continue;
                };
                let candidate = match (location, candidate_idx) {
                    (
                        LocationRecord::Pending { member, .. }
                        | LocationRecord::Stored { member, .. },
                        0,
                    ) => Some(member),
                    (LocationRecord::Moving { target, .. }, 0) => Some(target),
                    (LocationRecord::Moving { source, .. }, 1) => Some(source),
                    _ => None,
                };
                if let Some(member_id) = candidate {
                    by_member
                        .entry(member_id)
                        .or_default()
                        .push((idx, hash, location));
                }
            }
            if by_member.is_empty() {
                break;
            }

            let verify_member = |member_id: PoolMemberId,
                                 items: Vec<(usize, Hash, LocationRecord)>|
             -> Vec<(
                usize,
                Hash,
                LocationRecord,
                Result<Option<u64>, StoreError>,
            )> {
                let (store, gate) = match self.get_member_and_gate(member_id, false) {
                    Ok(pair) => pair,
                    Err(error) => {
                        let msg = error.to_string();
                        return items
                            .into_iter()
                            .map(|(idx, hash, loc)| {
                                (idx, hash, loc, Err(StoreError::Other(msg.clone())))
                            })
                            .collect();
                    }
                };
                let _permit = match gate.acquire() {
                    Ok(permit) => permit,
                    Err(error) => {
                        let msg = error.to_string();
                        return items
                            .into_iter()
                            .map(|(idx, hash, loc)| {
                                (idx, hash, loc, Err(StoreError::Other(msg.clone())))
                            })
                            .collect();
                    }
                };
                let started = Instant::now();
                let member_hashes: Vec<Hash> = items.iter().map(|(_, hash, _)| *hash).collect();
                match store.verify_blobs_sync(&member_hashes) {
                    Ok(statuses) => {
                        let mut all_ok = true;
                        let out = items
                            .into_iter()
                            .zip(statuses)
                            .map(|((idx, hash, loc), status)| {
                                let res = match status {
                                    VerifiedBlob::Verified(size) if size == loc.size() => {
                                        Ok(Some(size))
                                    }
                                    VerifiedBlob::Verified(_) => {
                                        all_ok = false;
                                        Err(StoreError::Other(format!(
                                            "pool member {member_id} returned size-mismatched bytes"
                                        )))
                                    }
                                    VerifiedBlob::Corrupt => {
                                        all_ok = false;
                                        Err(StoreError::Other(format!(
                                            "pool member {member_id} returned corrupt bytes"
                                        )))
                                    }
                                    VerifiedBlob::Missing => Ok(None),
                                };
                                (idx, hash, loc, res)
                            })
                            .collect();
                        self.record_read(member_id, started.elapsed(), all_ok);
                        out
                    }
                    Err(error) => {
                        let has_moving = items
                            .iter()
                            .any(|(_, _, loc)| matches!(loc, LocationRecord::Moving { .. }));
                        if !has_moving {
                            self.record_read(member_id, started.elapsed(), false);
                            let mut err_opt = Some(error);
                            return items
                                .into_iter()
                                .map(|(idx, hash, loc)| {
                                    let err = err_opt.take().unwrap_or_else(|| {
                                        StoreError::Other(format!(
                                            "pool member {member_id} verification failed"
                                        ))
                                    });
                                    (idx, hash, loc, Err(err))
                                })
                                .collect();
                        }
                        // Isolate per-item errors so Moving blobs can still try candidate 1.
                        items
                            .into_iter()
                            .map(|(idx, hash, loc)| {
                                let res = match store.get_sync(&hash) {
                                    Ok(Some(data))
                                        if sha256(&data) == hash
                                            && data.len() as u64 == loc.size() =>
                                    {
                                        Ok(Some(loc.size()))
                                    }
                                    Ok(Some(_)) => Err(StoreError::Other(format!(
                                        "pool member {member_id} returned corrupt bytes"
                                    ))),
                                    Ok(None) => Ok(None),
                                    Err(err) => Err(err),
                                };
                                (idx, hash, loc, res)
                            })
                            .collect()
                    }
                }
            };

            let member_batches: Vec<(PoolMemberId, Vec<(usize, Hash, LocationRecord)>)> =
                by_member.into_iter().collect();
            let member_results = if member_batches.len() == 1 {
                let (member_id, items) = member_batches.into_iter().next().unwrap();
                vec![verify_member(member_id, items)]
            } else {
                std::thread::scope(|scope| {
                    let handles: Vec<_> = member_batches
                        .into_iter()
                        .map(|(member_id, items)| {
                            scope.spawn(move || verify_member(member_id, items))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|handle| handle.join().expect("pool verify worker panicked"))
                        .collect()
                })
            };

            for batch_outcomes in member_results {
                for (idx, hash, loc, outcome) in batch_outcomes {
                    match outcome {
                        Ok(Some(size)) => {
                            verified_sizes[idx] = Some(size);
                            errors[idx] = None;
                            if matches!(loc, LocationRecord::Pending { .. }) {
                                pending_to_finalize.push((hash, loc));
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            errors[idx].get_or_insert(err);
                        }
                    }
                }
            }
        }

        for (idx, error) in errors.into_iter().enumerate() {
            if verified_sizes[idx].is_none() {
                if let Some(error) = error {
                    return Err(error);
                }
            }
        }

        for (hash, location) in pending_to_finalize {
            self.finalize_pending(hash, location)?;
        }

        Ok(verified_sizes)
    }

    pub fn exists(&self, hash: &Hash) -> Result<bool, StoreError> {
        Ok(self.get_sync(hash)?.is_some())
    }

    pub fn existing_hashes_in_sorted_candidates(
        &self,
        sorted_hashes: &[Hash],
    ) -> Result<Vec<bool>, StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        sorted_hashes
            .iter()
            .map(|hash| self.locations.get(&rtxn, hash).map(|value| value.is_some()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_heed)
    }

    /// Mark hashes whose pool catalog entries represent committed data.
    ///
    /// Pending records deliberately return false so an interrupted migration
    /// supplies the source bytes again and lets the ordinary repair/finalize
    /// path complete them. Stored and moving records are already durable and
    /// can be skipped by an incremental migration without rereading payloads.
    pub fn committed_hashes_in_sorted_candidates(
        &self,
        sorted_hashes: &[Hash],
    ) -> Result<Vec<bool>, StoreError> {
        if sorted_hashes.len() >= 32 {
            const LOOKUP_SLICE_LEN: usize = 16;
            let workers = (sorted_hashes.len() / LOOKUP_SLICE_LEN).clamp(2, 64);
            let next = std::sync::atomic::AtomicUsize::new(0);
            let flags: Vec<std::sync::atomic::AtomicBool> = (0..sorted_hashes.len())
                .map(|_| std::sync::atomic::AtomicBool::new(false))
                .collect();
            std::thread::scope(|scope| {
                let next = &next;
                let flags = &flags;
                let handles = (0..workers)
                    .map(|_| {
                        scope.spawn(move || -> Result<(), StoreError> {
                            let rtxn = self.env.read_txn().map_err(map_heed)?;
                            loop {
                                let start = next.fetch_add(LOOKUP_SLICE_LEN, Ordering::Relaxed);
                                if start >= sorted_hashes.len() {
                                    break;
                                }
                                let end = (start + LOOKUP_SLICE_LEN).min(sorted_hashes.len());
                                for (offset, hash) in sorted_hashes[start..end].iter().enumerate() {
                                    if let Some(encoded) =
                                        self.locations.get(&rtxn, hash).map_err(map_heed)?
                                    {
                                        let location = LocationRecord::decode(encoded)?;
                                        if !matches!(location, LocationRecord::Pending { .. }) {
                                            flags[start + offset].store(true, Ordering::Relaxed);
                                        }
                                    }
                                }
                            }
                            Ok(())
                        })
                    })
                    .collect::<Vec<_>>();
                let mut first_err = None;
                for handle in handles {
                    if let Err(err) = handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    {
                        first_err.get_or_insert(err);
                    }
                }
                if let Some(err) = first_err {
                    return Err(err);
                }
                Ok(())
            })?;
            return Ok(flags.into_iter().map(|flag| flag.into_inner()).collect());
        }
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        sorted_hashes
            .iter()
            .map(|hash| {
                self.locations
                    .get(&rtxn, hash)
                    .map_err(map_heed)?
                    .map(LocationRecord::decode)
                    .transpose()
                    .map(|location| {
                        location.is_some_and(|location| {
                            !matches!(location, LocationRecord::Pending { .. })
                        })
                    })
            })
            .collect()
    }

    /// Batch check committed pool catalog residency in caller order without
    /// reading member payloads. Pending records return `false`.
    pub fn committed_hashes_sync(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let mut indexed: Vec<(Hash, usize)> = hashes
            .iter()
            .copied()
            .enumerate()
            .map(|(index, hash)| (hash, index))
            .collect();
        indexed.sort_unstable_by_key(|(hash, _)| *hash);
        let mut unique = Vec::with_capacity(indexed.len());
        for (hash, _) in &indexed {
            if unique.last() != Some(hash) {
                unique.push(*hash);
            }
        }
        let unique_committed = self.committed_hashes_in_sorted_candidates(&unique)?;
        let mut results = vec![false; hashes.len()];
        let mut unique_idx = 0usize;
        for (hash, orig_index) in indexed {
            while unique[unique_idx] != hash {
                unique_idx += 1;
            }
            results[orig_index] = unique_committed[unique_idx];
        }
        Ok(results)
    }

    /// Return the exact catalog state for one sorted source page using a
    /// single read transaction.
    ///
    /// Migration reconciliation uses this to distinguish a terminal
    /// size-matched `Stored` record from `Missing`, crash-left `Pending`, and
    /// non-terminal `Moving` without loading target payload bytes.
    pub fn catalog_locations_in_sorted_candidates(
        &self,
        sorted_hashes: &[Hash],
    ) -> Result<Vec<PoolCatalogLocation>, StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        sorted_hashes
            .iter()
            .map(|hash| {
                let record = self
                    .locations
                    .get(&rtxn, hash)
                    .map_err(map_heed)?
                    .map(LocationRecord::decode)
                    .transpose()?;
                Ok(PoolCatalogLocation::from_record(record))
            })
            .collect()
    }

    /// Scan one bounded raw catalog page in hash order.
    ///
    /// Online migration content audits use the raw catalog key as their
    /// resumable cursor. Pending and moving rows are returned explicitly:
    /// they are not terminal content authorities, but their keys must still
    /// advance the scan so a page containing only transient rows makes
    /// progress.
    pub fn scan_catalog_locations_after(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, PoolCatalogLocation)>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        let mut entries = Vec::with_capacity(limit);
        let decode =
            |hash: &[u8], encoded: &[u8]| -> Result<(Hash, PoolCatalogLocation), StoreError> {
                let hash: Hash = hash
                    .try_into()
                    .map_err(|_| StoreError::Other("invalid pool catalog hash length".into()))?;
                let record = LocationRecord::decode(encoded)?;
                Ok((hash, PoolCatalogLocation::from_record(Some(record))))
            };
        match after {
            Some(after) => {
                use std::ops::Bound;
                let range = (Bound::Excluded(after.as_slice()), Bound::<&[u8]>::Unbounded);
                for item in self.locations.range(&rtxn, &range).map_err(map_heed)? {
                    let (hash, encoded) = item.map_err(map_heed)?;
                    entries.push(decode(hash, encoded)?);
                    if entries.len() >= limit {
                        break;
                    }
                }
            }
            None => {
                for item in self.locations.iter(&rtxn).map_err(map_heed)? {
                    let (hash, encoded) = item.map_err(map_heed)?;
                    entries.push(decode(hash, encoded)?);
                    if entries.len() >= limit {
                        break;
                    }
                }
            }
        }
        Ok(entries)
    }

    /// Largest map size among members that are available in this process.
    ///
    /// The pool catalog is a separate LMDB environment and is intentionally
    /// not reported as blob capacity.
    pub fn largest_member_map_size_bytes(&self) -> Result<Option<usize>, StoreError> {
        self.refresh_members()?;
        let runtime = self
            .runtime
            .read()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        Ok(runtime
            .stores
            .values()
            .map(|store| store.map_size_bytes())
            .max())
    }

    pub fn delete_sync(&self, hash: &Hash) -> Result<bool, StoreError> {
        let _coordination = self.acquire_delete_coordination_lock(false)?;
        self.require_deletes_unprotected()?;
        let Some(location) = self.read_location(hash)? else {
            return Ok(false);
        };
        let (members, len) = location.members();
        let mut deleted = false;
        for member in members.into_iter().take(len) {
            if let Ok(store) = self.get_member(member) {
                let gate = self.member_gate(member, true)?;
                let _permit = gate.acquire()?;
                deleted |= store.delete_sync(hash)?;
            }
        }
        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        self.set_location_txn(&mut wtxn, *hash, None)?;
        self.pins.delete(&mut wtxn, hash).map_err(map_heed)?;
        wtxn.commit().map_err(map_heed)?;
        Ok(deleted)
    }

    /// Delete a batch with one transaction per affected member (in parallel across
    /// distinct members) and one sorted, leaf-prewarmed pool catalog transaction.
    pub fn delete_many_sync(&self, hashes: &[Hash]) -> Result<usize, StoreError> {
        if hashes.is_empty() {
            return Ok(0);
        }
        let _coordination = self.acquire_delete_coordination_lock(false)?;
        self.require_deletes_unprotected()?;

        let mut unique: Vec<Hash> = hashes.to_vec();
        unique.sort_unstable();
        unique.dedup();

        let locations = self.lookup_sorted_locations(&unique)?;
        let mut located: Vec<(Hash, LocationRecord)> = Vec::new();
        let mut by_member = BTreeMap::<PoolMemberId, Vec<Hash>>::new();
        for (hash, location) in unique.into_iter().zip(locations) {
            let Some(location) = location else {
                continue;
            };
            let (members, len) = location.members();
            for member in members.into_iter().take(len) {
                by_member.entry(member).or_default().push(hash);
            }
            located.push((hash, location));
        }

        if located.is_empty() {
            return Ok(0);
        }

        let delete_member =
            |member: PoolMemberId, member_hashes: Vec<Hash>| -> Result<(), StoreError> {
                if let Ok(store) = self.get_member(member) {
                    let gate = self.member_gate(member, true)?;
                    let _permit = gate.acquire()?;
                    store.delete_many_sync(&member_hashes)?;
                }
                Ok(())
            };

        let member_batches: Vec<(PoolMemberId, Vec<Hash>)> = by_member.into_iter().collect();
        if member_batches.len() == 1 {
            let (member, member_hashes) = member_batches.into_iter().next().unwrap();
            delete_member(member, member_hashes)?;
        } else {
            let results: Vec<Result<(), StoreError>> = std::thread::scope(|scope| {
                let handles: Vec<_> = member_batches
                    .into_iter()
                    .map(|(member, member_hashes)| {
                        scope.spawn(move || delete_member(member, member_hashes))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
                    .collect()
            });
            for result in results {
                result?;
            }
        }

        // Prewarm catalog leaf pages before taking the write transaction so
        // deletes commit monotonically without cold HDD faults.
        if located.len() >= 128 {
            const DELETE_PREWARM_SLICE_LEN: usize = 16;
            let (pins_empty, last_accessed_empty) = {
                let rtxn = self.env.read_txn().map_err(map_heed)?;
                (
                    self.pins.is_empty(&rtxn).map_err(map_heed)?,
                    self.last_accessed.is_empty(&rtxn).map_err(map_heed)?,
                )
            };
            let workers = (located.len() / DELETE_PREWARM_SLICE_LEN).clamp(2, 64);
            let next = std::sync::atomic::AtomicUsize::new(0);
            let located_ref = &located;
            std::thread::scope(|scope| {
                let next = &next;
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        scope.spawn(move || -> Result<(), StoreError> {
                            let rtxn = self.env.read_txn().map_err(map_heed)?;
                            loop {
                                let start =
                                    next.fetch_add(DELETE_PREWARM_SLICE_LEN, Ordering::Relaxed);
                                if start >= located_ref.len() {
                                    break;
                                }
                                let end = (start + DELETE_PREWARM_SLICE_LEN).min(located_ref.len());
                                let chunk = &located_ref[start..end];
                                for &(hash, location) in chunk {
                                    let (members, len) = location.members();
                                    for member in members.into_iter().take(len) {
                                        let _ = self
                                            .by_member
                                            .get(&rtxn, &member_hash_key(member, hash))
                                            .map_err(map_heed)?;
                                    }
                                }
                                if !last_accessed_empty {
                                    for &(hash, _) in chunk {
                                        let _ = self
                                            .last_accessed
                                            .get(&rtxn, &hash)
                                            .map_err(map_heed)?;
                                    }
                                }
                                if !pins_empty {
                                    for &(hash, _) in chunk {
                                        let _ = self.pins.get(&rtxn, &hash).map_err(map_heed)?;
                                    }
                                }
                            }
                            Ok(())
                        })
                    })
                    .collect();
                let mut first_err = None;
                for handle in handles {
                    if let Err(err) = handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    {
                        first_err.get_or_insert(err);
                    }
                }
                if let Some(err) = first_err {
                    return Err(err);
                }
                Ok(())
            })?;
        }

        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let pins_empty = self.pins.is_empty(&wtxn).map_err(map_heed)?;
        let last_accessed_empty = self.last_accessed.is_empty(&wtxn).map_err(map_heed)?;
        let temperature_empty = self.temperature_state.is_empty(&wtxn).map_err(map_heed)?;

        if temperature_empty {
            let mut by_member_deletes = BTreeMap::<PoolMemberId, Vec<Hash>>::new();
            for &(hash, _) in &located {
                if let Some(encoded) = self.locations.get(&wtxn, &hash).map_err(map_heed)? {
                    let previous = LocationRecord::decode(encoded)?;
                    let (members, len) = previous.members();
                    for member in members.into_iter().take(len) {
                        by_member_deletes.entry(member).or_default().push(hash);
                    }
                    self.locations.delete(&mut wtxn, &hash).map_err(map_heed)?;
                }
            }
            for (member, member_hashes) in by_member_deletes {
                for hash in member_hashes {
                    self.by_member
                        .delete(&mut wtxn, &member_hash_key(member, hash))
                        .map_err(map_heed)?;
                }
            }
            if !last_accessed_empty {
                for &(hash, _) in &located {
                    self.last_accessed
                        .delete(&mut wtxn, &hash)
                        .map_err(map_heed)?;
                }
            }
            if !pins_empty {
                for &(hash, _) in &located {
                    self.pins.delete(&mut wtxn, &hash).map_err(map_heed)?;
                }
            }
        } else {
            for &(hash, _) in &located {
                self.set_location_txn(&mut wtxn, hash, None)?;
                if !pins_empty {
                    self.pins.delete(&mut wtxn, &hash).map_err(map_heed)?;
                }
            }
        }
        wtxn.commit().map_err(map_heed)?;
        Ok(located.len())
    }

    /// Clear one exact, bounded set of crash-abandoned `Pending` records.
    ///
    /// This is deliberately narrower than [`Self::delete_many_sync`]: every
    /// live location must still equal the authorized `(hash, member, size)`,
    /// no hash may be pinned or owned by a move, and no member may contain a
    /// physical record for the hash. The catalog and all secondary indexes
    /// change in one transaction and are force-synced before success.
    ///
    /// A caller must stop and fence **every** Pool writer before its strict
    /// read-only audit and keep that fence through this call. This includes
    /// clones and handles in this process: a writer can commit `Pending`, pause
    /// before entering its member gate, and otherwise resume after cleanup.
    /// Catalog and member LMDB environments do not provide one atomic
    /// cross-environment transaction, so this method intentionally makes no
    /// online-safety claim.
    pub fn cleanup_stale_pending_exact_offline_sync(
        &self,
        expected: &[PoolStalePending],
    ) -> Result<PoolStalePendingCleanupReport, StoreError> {
        if expected.is_empty() || expected.len() > MAX_STALE_PENDING_CLEANUP_ITEMS {
            return Err(StoreError::Other(format!(
                "stale Pending cleanup requires 1..={MAX_STALE_PENDING_CLEANUP_ITEMS} exact records"
            )));
        }
        if self.expected_manifest_sha256.is_none() || self.member_runtime_paths.is_empty() {
            return Err(StoreError::Other(
                "stale Pending cleanup requires a controlled Pool open".into(),
            ));
        }
        if self.temperature_config.enabled {
            return Err(StoreError::Other(
                "stale Pending cleanup requires temperature tracking to be disabled".into(),
            ));
        }
        if expected.windows(2).any(|pair| pair[0].hash >= pair[1].hash) {
            return Err(StoreError::Other(
                "stale Pending cleanup records must be strictly hash-sorted and unique".into(),
            ));
        }
        let declared_bytes = expected.iter().try_fold(0u64, |total, item| {
            total.checked_add(item.size).ok_or_else(|| {
                StoreError::Other("stale Pending declared byte total overflow".into())
            })
        })?;

        self.validate_controlled_authority_and_sync()?;

        let mut member_ids = expected.iter().map(|item| item.member).collect::<Vec<_>>();
        member_ids.sort_unstable();
        member_ids.dedup();
        let member_resources = member_ids
            .iter()
            .map(|member| {
                Ok((
                    *member,
                    self.get_member(*member)?,
                    self.member_gate(*member, true)?,
                ))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let _exclusive_permits = member_resources
            .iter()
            .map(|(_, _, gate)| gate.acquire_exclusive())
            .collect::<Result<Vec<_>, StoreError>>()?;

        let ensure_physically_absent = || -> Result<(), StoreError> {
            for (member, store, _) in &member_resources {
                let hashes = expected
                    .iter()
                    .filter(|item| item.member == *member)
                    .map(|item| item.hash)
                    .collect::<Vec<_>>();
                let present = store.existing_hashes_in_sorted_candidates(&hashes)?;
                if let Some(hash) = hashes
                    .iter()
                    .zip(present)
                    .find_map(|(hash, present)| present.then_some(hash))
                {
                    return Err(StoreError::Other(format!(
                        "stale Pending cleanup rejected physically present member record {} on {member}",
                        to_hex(hash)
                    )));
                }
            }
            Ok(())
        };
        ensure_physically_absent()?;

        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let mut exact_pending = 0usize;
        let mut already_missing = 0usize;
        for item in expected {
            let current = self
                .locations
                .get(&wtxn, &item.hash)
                .map_err(map_heed)?
                .map(LocationRecord::decode)
                .transpose()?;
            let authorized = LocationRecord::Pending {
                member: item.member,
                size: item.size,
            };
            match current {
                Some(current) if current == authorized => {
                    exact_pending = exact_pending.saturating_add(1);
                    if self
                        .by_member
                        .get(&wtxn, &member_hash_key(item.member, item.hash))
                        .map_err(map_heed)?
                        .is_none()
                    {
                        return Err(StoreError::Other(format!(
                            "stale Pending cleanup found a missing member index for {}",
                            to_hex(&item.hash)
                        )));
                    }
                }
                None => {
                    already_missing = already_missing.saturating_add(1);
                    if self
                        .by_member
                        .get(&wtxn, &member_hash_key(item.member, item.hash))
                        .map_err(map_heed)?
                        .is_some()
                        || self
                            .last_accessed
                            .get(&wtxn, &item.hash)
                            .map_err(map_heed)?
                            .is_some()
                    {
                        return Err(StoreError::Other(format!(
                            "already-cleared stale Pending record {} retains catalog indexes",
                            to_hex(&item.hash)
                        )));
                    }
                }
                current => {
                    return Err(StoreError::Other(format!(
                        "stale Pending authority no longer matches {}: expected {authorized:?}, found {current:?}",
                        to_hex(&item.hash)
                    )));
                }
            }
            let pin_count = self
                .pins
                .get(&wtxn, &item.hash)
                .map_err(map_heed)?
                .map(decode_pin_count)
                .transpose()?
                .unwrap_or(0);
            if pin_count != 0 {
                return Err(StoreError::Other(format!(
                    "stale Pending cleanup rejected pinned hash {}",
                    to_hex(&item.hash)
                )));
            }
            if self
                .temperature_state
                .get(&wtxn, &move_state_key(item.hash))
                .map_err(map_heed)?
                .is_some()
                || self
                    .temperature_state
                    .get(&wtxn, &move_cleanup_state_key(item.hash))
                    .map_err(map_heed)?
                    .is_some()
            {
                return Err(StoreError::Other(format!(
                    "stale Pending cleanup rejected move-owned hash {}",
                    to_hex(&item.hash)
                )));
            }
        }
        if exact_pending != 0 && already_missing != 0 {
            return Err(StoreError::Other(
                "stale Pending cleanup refuses a partially changed authority set".into(),
            ));
        }

        // Repeat the cross-environment absence proof as late as possible. The
        // operational writer fence remains mandatory for other Pool handles.
        ensure_physically_absent()?;
        if exact_pending != 0 {
            for item in expected {
                self.set_location_txn(&mut wtxn, item.hash, None)?;
                self.pins.delete(&mut wtxn, &item.hash).map_err(map_heed)?;
            }
        }
        wtxn.commit().map_err(map_heed)?;
        self.validate_controlled_authority_and_sync()?;

        let rtxn = self.env.read_txn().map_err(map_heed)?;
        for item in expected {
            if self
                .locations
                .get(&rtxn, &item.hash)
                .map_err(map_heed)?
                .is_some()
                || self
                    .by_member
                    .get(&rtxn, &member_hash_key(item.member, item.hash))
                    .map_err(map_heed)?
                    .is_some()
                || self
                    .pins
                    .get(&rtxn, &item.hash)
                    .map_err(map_heed)?
                    .is_some()
                || self
                    .last_accessed
                    .get(&rtxn, &item.hash)
                    .map_err(map_heed)?
                    .is_some()
            {
                return Err(StoreError::Other(format!(
                    "stale Pending cleanup did not durably clear {}",
                    to_hex(&item.hash)
                )));
            }
        }
        rtxn.commit().map_err(map_heed)?;
        Ok(PoolStalePendingCleanupReport {
            requested: expected.len(),
            declared_bytes,
            already_cleaned: exact_pending == 0,
        })
    }

    pub fn pin_sync(&self, hash: &Hash) -> Result<(), StoreError> {
        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let previous = self
            .pins
            .get(&wtxn, hash)
            .map_err(map_heed)?
            .map(decode_pin_count)
            .transpose()?
            .unwrap_or(0);
        self.pins
            .put(&mut wtxn, hash, &previous.saturating_add(1).to_be_bytes())
            .map_err(map_heed)?;
        wtxn.commit().map_err(map_heed)
    }

    pub fn unpin_sync(&self, hash: &Hash) -> Result<(), StoreError> {
        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let count = self
            .pins
            .get(&wtxn, hash)
            .map_err(map_heed)?
            .map(decode_pin_count)
            .transpose()?
            .unwrap_or(0);
        if count <= 1 {
            self.pins.delete(&mut wtxn, hash).map_err(map_heed)?;
        } else {
            self.pins
                .put(&mut wtxn, hash, &(count - 1).to_be_bytes())
                .map_err(map_heed)?;
        }
        wtxn.commit().map_err(map_heed)
    }

    pub fn pin_count_sync(&self, hash: &Hash) -> Result<u32, StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        self.pins
            .get(&rtxn, hash)
            .map_err(map_heed)?
            .map(decode_pin_count)
            .transpose()
            .map(|count| count.unwrap_or(0))
    }

    pub fn touch_accessed_sync(&self, hash: &Hash, now: u64) -> Result<bool, StoreError> {
        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        if self.locations.get(&wtxn, hash).map_err(map_heed)?.is_none() {
            return Ok(false);
        }
        let previous = self
            .last_accessed
            .get(&wtxn, hash)
            .map_err(map_heed)?
            .and_then(self::temperature::AccessRecord::decode)
            .unwrap_or_else(|| self::temperature::AccessRecord::new(now));
        let access = self::temperature::AccessRecord {
            last_accessed_at: now,
            ..previous
        }
        .encode();
        self.last_accessed
            .put(&mut wtxn, hash, &access)
            .map_err(map_heed)?;
        wtxn.commit().map_err(map_heed)?;
        Ok(true)
    }

    pub fn touch_many_accessed_sync(&self, hashes: &[Hash], now: u64) -> Result<usize, StoreError> {
        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let mut updated = 0usize;
        let mut seen = HashSet::new();
        for hash in hashes {
            if !seen.insert(*hash) || self.locations.get(&wtxn, hash).map_err(map_heed)?.is_none() {
                continue;
            }
            let previous = self
                .last_accessed
                .get(&wtxn, hash)
                .map_err(map_heed)?
                .and_then(self::temperature::AccessRecord::decode)
                .unwrap_or_else(|| self::temperature::AccessRecord::new(now));
            let access = self::temperature::AccessRecord {
                last_accessed_at: now,
                ..previous
            }
            .encode();
            self.last_accessed
                .put(&mut wtxn, hash, &access)
                .map_err(map_heed)?;
            updated += 1;
        }
        wtxn.commit().map_err(map_heed)?;
        Ok(updated)
    }

    pub fn last_accessed_at_sync(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        self.last_accessed
            .get(&rtxn, hash)
            .map_err(map_heed)?
            .map(|bytes| {
                self::temperature::AccessRecord::decode(bytes)
                    .map(|access| access.last_accessed_at)
                    .ok_or_else(|| StoreError::Other("invalid pool access record".into()))
            })
            .transpose()
    }

    pub fn many_last_accessed_at_sync(
        &self,
        hashes: &[Hash],
    ) -> Result<Vec<(Hash, u64)>, StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        let mut values = Vec::new();
        for hash in hashes {
            if let Some(value) = self.last_accessed.get(&rtxn, hash).map_err(map_heed)? {
                let access = self::temperature::AccessRecord::decode(value)
                    .ok_or_else(|| StoreError::Other("invalid pool access record".into()))?;
                values.push((*hash, access.last_accessed_at));
            }
        }
        Ok(values)
    }

    pub fn list(&self) -> Result<Vec<Hash>, StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        let mut hashes = Vec::new();
        for item in self.locations.iter(&rtxn).map_err(map_heed)? {
            let (hash, _) = item.map_err(map_heed)?;
            let hash: Hash = hash
                .try_into()
                .map_err(|_| StoreError::Other("invalid pool hash key".into()))?;
            hashes.push(hash);
        }
        Ok(hashes)
    }

    pub fn stats(&self) -> Result<StoreStats, StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        let mut stats = StoreStats::default();
        for item in self.locations.iter(&rtxn).map_err(map_heed)? {
            let (_, location) = item.map_err(map_heed)?;
            let location = LocationRecord::decode(location)?;
            stats.count = stats.count.saturating_add(1);
            stats.bytes = stats.bytes.saturating_add(location.size());
        }
        for item in self.pins.iter(&rtxn).map_err(map_heed)? {
            let (hash, count) = item.map_err(map_heed)?;
            if decode_pin_count(count)? == 0 {
                continue;
            }
            let Some(location) = self.locations.get(&rtxn, hash).map_err(map_heed)? else {
                continue;
            };
            stats.pinned_count = stats.pinned_count.saturating_add(1);
            stats.pinned_bytes = stats
                .pinned_bytes
                .saturating_add(LocationRecord::decode(location)?.size());
        }
        Ok(stats)
    }

    /// Return exact catalog stats for pools with at most `max_scan_entries`
    /// locations, and fall back to O(1) catalog count plus member physical
    /// counters above that threshold so live HTTP stats never scan a multi-GB
    /// catalog.
    pub fn stats_bounded(&self, max_scan_entries: u64) -> Result<StoreStats, StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        let location_count = self.locations.len(&rtxn).map_err(map_heed)?;
        drop(rtxn);
        if location_count <= max_scan_entries {
            return self.stats();
        }
        let mut stats = self.writable_physical_stats()?;
        stats.count = location_count;
        Ok(stats)
    }

    /// Return conservative physical usage for quota admission without scanning
    /// the logical Pool catalog.
    ///
    /// Every member LMDB maintains its own totals transactionally, so summing
    /// those counters is constant in the member count and remains accurate
    /// across processes and mixed binary versions. Blobs temporarily duplicated
    /// during a move are counted in both members, which is intentionally
    /// conservative for writable-space admission. Missing member statistics
    /// fail closed rather than undercounting storage.
    pub fn writable_physical_stats(&self) -> Result<StoreStats, StoreError> {
        self.refresh_members()?;
        let manifest = self.read_manifest()?;
        let runtime = self
            .runtime
            .read()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        let mut total = StoreStats::default();
        for member in manifest.members {
            let store = runtime.stores.get(&member.id).ok_or_else(|| {
                let detail = runtime
                    .errors
                    .get(&member.id)
                    .map(String::as_str)
                    .unwrap_or("member store is not open");
                StoreError::Other(format!(
                    "pool member {} unavailable for physical quota accounting: {detail}",
                    member.id
                ))
            })?;
            let stats = store.stats().map_err(|error| {
                StoreError::Other(format!(
                    "pool member {} unavailable for physical quota accounting: {error}",
                    member.id
                ))
            })?;
            let count = u64::try_from(stats.count)
                .map_err(|_| StoreError::Other("pool physical blob count exceeds u64".into()))?;
            let pinned_count = u64::try_from(stats.pinned_count)
                .map_err(|_| StoreError::Other("pool physical pin count exceeds u64".into()))?;
            total.count = total
                .count
                .checked_add(count)
                .ok_or_else(|| StoreError::Other("pool physical blob count overflow".into()))?;
            total.bytes = total
                .bytes
                .checked_add(stats.total_bytes)
                .ok_or_else(|| StoreError::Other("pool physical byte count overflow".into()))?;
            total.pinned_count = total
                .pinned_count
                .checked_add(pinned_count)
                .ok_or_else(|| StoreError::Other("pool physical pin count overflow".into()))?;
            total.pinned_bytes = total
                .pinned_bytes
                .checked_add(stats.pinned_bytes)
                .ok_or_else(|| StoreError::Other("pool physical pinned bytes overflow".into()))?;
        }
        Ok(total)
    }

    pub fn force_sync(&self) -> Result<(), StoreError> {
        self.env.force_sync().map_err(map_heed)?;
        self.refresh_members()?;
        let runtime = self
            .runtime
            .read()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        for store in runtime.stores.values() {
            store.force_sync()?;
        }
        Ok(())
    }

    pub fn prune_unreferenced_external_packs(
        &self,
    ) -> Result<crate::ExternalPackReclaimReport, StoreError> {
        self.refresh_members()?;
        let runtime = self
            .runtime
            .read()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        let mut total = crate::ExternalPackReclaimReport::default();
        for store in runtime.stores.values() {
            total.merge(store.prune_unreferenced_external_packs()?);
        }
        Ok(total)
    }

    /// Current LMDB virtual map size for the Pool catalog.
    pub fn catalog_map_size_bytes(&self) -> u64 {
        u64::try_from(self.env.info().map_size).unwrap_or(u64::MAX)
    }

    /// Exhaustively prove every controlled member's physical indexes and
    /// persisted aggregate counters before the first migration mutation.
    ///
    /// Controlled reopen performs only constant-time structural checks so
    /// bounded mapping epochs do not rescan the complete target. The caller
    /// must hold the external writer fence while this one full proof runs and
    /// must keep that fence held until migration completion.
    pub fn validate_controlled_member_state_exact(&self) -> Result<(), StoreError> {
        if self.expected_manifest_sha256.is_none() {
            return Err(StoreError::Other(
                "exact controlled member validation requires an exact manifest SHA-256".into(),
            ));
        }
        self.refresh_members()?;
        let manifest = self.read_manifest()?;
        let runtime = self
            .runtime
            .read()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        if runtime.stores.len() != manifest.members.len() {
            return Err(StoreError::Other(
                "not every authority-pinned Pool member is open for exact validation".into(),
            ));
        }
        for member in manifest.members {
            let store = runtime.stores.get(&member.id).ok_or_else(|| {
                StoreError::Other(format!(
                    "controlled Pool member {} is unavailable for exact validation",
                    member.id
                ))
            })?;
            store.validate_exact_member_state().map_err(|error| {
                StoreError::Other(format!(
                    "controlled Pool member {} failed exact state validation: {error}",
                    member.id
                ))
            })?;
        }
        Ok(())
    }

    /// Revalidate every controlled catalog/member authority without forcing
    /// unrelated writer commits to storage.
    ///
    /// This is sufficient before advancing a migration cursor when the
    /// migration observed exact `Stored` rows and performed no target writes.
    /// Any batch that attempted target writes must use
    /// [`Self::validate_controlled_authority_and_sync`] instead.
    pub fn validate_controlled_authority(&self) -> Result<(), StoreError> {
        if self.expected_manifest_sha256.is_none() {
            return Err(StoreError::Other(
                "controlled authority validation requires an exact manifest SHA-256".into(),
            ));
        }
        self.refresh_members()?;
        {
            let runtime = self
                .runtime
                .read()
                .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
            if runtime.stores.len() != self.member_runtime_paths.len() {
                return Err(StoreError::Other(
                    "not every authority-pinned Pool member is open".into(),
                ));
            }
        }
        self.refresh_members()
    }

    /// Revalidate every controlled authority and force the catalog/member
    /// commits durable before an external migration cursor may advance.
    pub fn validate_controlled_authority_and_sync(&self) -> Result<(), StoreError> {
        self.validate_controlled_authority()?;
        self.env.force_sync().map_err(map_heed)?;
        {
            let runtime = self
                .runtime
                .read()
                .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
            for store in runtime.stores.values() {
                store.force_sync()?;
            }
        }
        self.validate_controlled_authority()
    }

    fn refresh_members(&self) -> Result<(), StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed)?;
        let bytes = self
            .manifest_db
            .get(&rtxn, MANIFEST_KEY)
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other("pool manifest is missing".into()))?;
        {
            let runtime = self
                .runtime
                .read()
                .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
            if runtime.manifest_bytes.as_deref() == Some(bytes) {
                return Ok(());
            }
        }

        let manifest = decode_manifest(bytes)?;
        let manifest_bytes = bytes.to_vec();
        drop(rtxn);

        if let Some(expected) = self.expected_manifest_sha256 {
            let manifest_sha256 = sha256(&manifest_bytes);
            if manifest_sha256 != expected {
                return Err(StoreError::Other(format!(
                    "live pool manifest SHA-256 differs from controlled authority: expected {}, found {}",
                    to_hex(&expected),
                    to_hex(&manifest_sha256)
                )));
            }
            validate_controlled_manifest_members(&manifest, &self.member_runtime_paths)?;
        }
        let mut runtime = self
            .runtime
            .write()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        if runtime.manifest_bytes.as_deref() == Some(manifest_bytes.as_slice()) {
            return Ok(());
        }
        if runtime.generation == Some(manifest.generation) {
            runtime.manifest_bytes = Some(manifest_bytes);
            runtime.manifest = Some(manifest);
            return Ok(());
        }

        let configured = manifest
            .members
            .iter()
            .map(|member| member.id)
            .collect::<HashSet<_>>();
        runtime.stores.retain(|id, _| configured.contains(id));
        runtime.read_gates.retain(|id, _| configured.contains(id));
        runtime.write_gates.retain(|id, _| configured.contains(id));
        runtime.errors.retain(|id, _| configured.contains(id));
        for member in &manifest.members {
            let read_gate = runtime
                .read_gates
                .entry(member.id)
                .or_insert_with(|| {
                    Arc::new(ConcurrencyGate::new(member.config.max_read_concurrency))
                })
                .clone();
            read_gate.set_limit(member.config.max_read_concurrency)?;
            let write_gate = runtime
                .write_gates
                .entry(member.id)
                .or_insert_with(|| {
                    Arc::new(ConcurrencyGate::new(member.config.max_write_concurrency))
                })
                .clone();
            write_gate.set_limit(member.config.max_write_concurrency)?;
            if runtime.stores.contains_key(&member.id) {
                continue;
            }
            let config = self.runtime_member_config(member)?;
            let pinned_identity = self
                .member_runtime_paths
                .get(&member.id)
                .map(|binding| binding.lmdb_identity);
            match open_member_store(
                member.id,
                &config,
                pinned_identity,
                self.physical_space.as_ref(),
            ) {
                Ok(store) => {
                    runtime.stores.insert(member.id, Arc::new(store));
                    runtime.errors.remove(&member.id);
                }
                Err(error) => {
                    if self.expected_manifest_sha256.is_some() {
                        return Err(StoreError::Other(format!(
                            "controlled Pool member {} failed its exact open: {error}",
                            member.id
                        )));
                    }
                    runtime.errors.insert(member.id, error.to_string());
                }
            }
        }
        runtime.generation = Some(manifest.generation);
        runtime.manifest_bytes = Some(manifest_bytes);
        runtime.manifest = Some(manifest);
        drop(runtime);
        self.adaptive
            .lock()
            .map_err(|_| StoreError::Other("pool adaptive lock poisoned".into()))?
            .retain(&configured);
        Ok(())
    }

    fn runtime_member_config(&self, member: &MemberRecord) -> Result<PoolMemberConfig, StoreError> {
        let Some(binding) = self.member_runtime_paths.get(&member.id) else {
            if self.member_runtime_paths.is_empty() {
                return Ok(member.config.clone());
            }
            return Err(StoreError::Other(format!(
                "pool member {} has no pinned runtime path",
                member.id
            )));
        };
        if !configured_paths_match(&binding.configured_path, &member.config.path)
            || !configured_optional_paths_match(
                binding.configured_external_path.as_deref(),
                member.config.external_blob_dir.as_deref(),
            )
        {
            return Err(StoreError::Other(format!(
                "pool member {} paths differ from pinned runtime authority",
                member.id
            )));
        }
        let mut config = member.config.clone();
        config.path = binding.runtime_path.clone();
        config.external_blob_dir = binding.runtime_external_path.clone();
        Ok(config)
    }

    fn get_member(&self, id: PoolMemberId) -> Result<Arc<LmdbBlobStore>, StoreError> {
        self.refresh_members()?;
        if let Some(store) = self
            .runtime
            .read()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?
            .stores
            .get(&id)
            .cloned()
        {
            return Ok(store);
        }

        let member = self
            .read_manifest()?
            .members
            .into_iter()
            .find(|member| member.id == id)
            .ok_or_else(|| StoreError::Other(format!("unknown pool member {id}")))?;
        let config = self.runtime_member_config(&member)?;
        let pinned_identity = self
            .member_runtime_paths
            .get(&id)
            .map(|binding| binding.lmdb_identity);
        match open_member_store(id, &config, pinned_identity, self.physical_space.as_ref()) {
            Ok(store) => {
                let store = Arc::new(store);
                let mut runtime = self
                    .runtime
                    .write()
                    .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
                runtime.stores.insert(id, Arc::clone(&store));
                runtime.errors.remove(&id);
                Ok(store)
            }
            Err(error) => {
                self.record_member_failure(id, false);
                let mut runtime = self
                    .runtime
                    .write()
                    .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
                runtime.errors.insert(id, error.to_string());
                Err(error)
            }
        }
    }

    fn member_state(&self, id: PoolMemberId) -> Result<Option<PoolMemberState>, StoreError> {
        Ok(self
            .read_manifest()?
            .members
            .into_iter()
            .find(|member| member.id == id)
            .map(|member| member.state))
    }

    fn member_gate(
        &self,
        id: PoolMemberId,
        write: bool,
    ) -> Result<Arc<ConcurrencyGate>, StoreError> {
        self.refresh_members()?;
        let runtime = self
            .runtime
            .read()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        let gates = if write {
            &runtime.write_gates
        } else {
            &runtime.read_gates
        };
        gates
            .get(&id)
            .cloned()
            .ok_or_else(|| StoreError::Other(format!("unknown pool member {id}")))
    }

    fn get_member_and_gate(
        &self,
        id: PoolMemberId,
        write: bool,
    ) -> Result<(Arc<LmdbBlobStore>, Arc<ConcurrencyGate>), StoreError> {
        self.refresh_members()?;
        {
            let runtime = self
                .runtime
                .read()
                .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
            let gates = if write {
                &runtime.write_gates
            } else {
                &runtime.read_gates
            };
            if let (Some(store), Some(gate)) = (runtime.stores.get(&id), gates.get(&id)) {
                return Ok((Arc::clone(store), Arc::clone(gate)));
            }
        }
        let store = self.get_member(id)?;
        let gate = self.member_gate(id, write)?;
        Ok((store, gate))
    }

    fn choose_write_members_for_batch<'a>(
        &self,
        missing: &[(Hash, &'a Vec<u8>)],
    ) -> Result<Vec<BatchWriteAssignment<'a>>, StoreError> {
        self.refresh_members()?;
        let mut active_members = {
            let runtime = self
                .runtime
                .read()
                .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
            let manifest = runtime
                .manifest
                .as_ref()
                .ok_or_else(|| StoreError::Other("pool manifest is missing".into()))?;
            let mut active = Vec::with_capacity(manifest.members.len());
            for member in manifest
                .members
                .iter()
                .filter(|member| member.state == PoolMemberState::Active)
            {
                let Some(store) = runtime.stores.get(&member.id) else {
                    continue;
                };
                let Ok(stats) = store.stats() else {
                    continue;
                };
                active.push((
                    member.id,
                    stats.total_bytes,
                    member.config.capacity_bytes,
                    member.config.temperature_high_watermark_percent,
                ));
            }
            active
        };

        let mut adaptive = self
            .adaptive
            .lock()
            .map_err(|_| StoreError::Other("pool adaptive lock poisoned".into()))?;
        let mut candidates = Vec::with_capacity(active_members.len());
        let mut below_high_watermark = Vec::with_capacity(active_members.len());
        let mut assignments = Vec::with_capacity(missing.len());

        let mut current_target: Option<PoolMemberId> = None;
        for (hash, data) in missing {
            let incoming_bytes = data.len() as u64;
            candidates.clear();
            below_high_watermark.clear();
            for &(id, effective_bytes, capacity_bytes, high_watermark) in &active_members {
                if capacity_bytes > 0
                    && effective_bytes.saturating_add(incoming_bytes) > capacity_bytes
                {
                    continue;
                }
                candidates.push((id, effective_bytes, capacity_bytes));
                let projected_fill = effective_bytes
                    .saturating_add(incoming_bytes)
                    .saturating_mul(100)
                    .saturating_div(capacity_bytes)
                    .min(100);
                if projected_fill <= u64::from(high_watermark) {
                    below_high_watermark.push((id, effective_bytes, capacity_bytes));
                }
            }
            let pool = if below_high_watermark.is_empty() {
                candidates.as_slice()
            } else {
                below_high_watermark.as_slice()
            };
            // Keep one batch coalesced onto the chosen member as long as it
            // remains eligible in the active watermark/capacity tier.
            let target = match current_target {
                Some(id) if pool.iter().any(|&(cand, _, _)| cand == id) => id,
                _ => {
                    let chosen = adaptive.choose_write(pool).ok_or_else(|| {
                        StoreError::Other("no writable pool member has capacity".into())
                    })?;
                    current_target = Some(chosen);
                    chosen
                }
            };
            if let Some(entry) = active_members.iter_mut().find(|entry| entry.0 == target) {
                entry.1 = entry.1.saturating_add(incoming_bytes);
            }
            assignments.push((*hash, *data, target));
        }

        Ok(assignments)
    }

    fn choose_write_member(
        &self,
        incoming_bytes: u64,
        exclude: Option<PoolMemberId>,
    ) -> Result<PoolMemberId, StoreError> {
        self.choose_write_member_with_reserved(incoming_bytes, exclude, &HashMap::new())
    }

    fn choose_write_member_with_reserved(
        &self,
        incoming_bytes: u64,
        exclude: Option<PoolMemberId>,
        reserved_bytes: &HashMap<PoolMemberId, u64>,
    ) -> Result<PoolMemberId, StoreError> {
        let excluded = exclude.into_iter().collect::<HashSet<_>>();
        self.choose_write_member_excluding(incoming_bytes, &excluded, reserved_bytes)
    }

    fn choose_write_member_excluding(
        &self,
        incoming_bytes: u64,
        excluded: &HashSet<PoolMemberId>,
        reserved_bytes: &HashMap<PoolMemberId, u64>,
    ) -> Result<PoolMemberId, StoreError> {
        self.refresh_members()?;
        let manifest = self.read_manifest()?;
        let runtime = self
            .runtime
            .read()
            .map_err(|_| StoreError::Other("pool runtime lock poisoned".into()))?;
        let mut candidates = Vec::new();
        let mut below_high_watermark = Vec::new();
        for member in manifest.members.iter().filter(|member| {
            member.state == PoolMemberState::Active && !excluded.contains(&member.id)
        }) {
            let Some(store) = runtime.stores.get(&member.id) else {
                continue;
            };
            let stats = match store.stats() {
                Ok(stats) => stats,
                Err(_) => continue,
            };
            let effective_bytes = stats
                .total_bytes
                .saturating_add(reserved_bytes.get(&member.id).copied().unwrap_or(0));
            if member.config.capacity_bytes > 0
                && effective_bytes.saturating_add(incoming_bytes) > member.config.capacity_bytes
            {
                continue;
            }
            candidates.push((member.id, effective_bytes, member.config.capacity_bytes));
            let projected_fill = effective_bytes
                .saturating_add(incoming_bytes)
                .saturating_mul(100)
                .saturating_div(member.config.capacity_bytes)
                .min(100);
            if projected_fill <= u64::from(member.config.temperature_high_watermark_percent) {
                below_high_watermark.push((
                    member.id,
                    effective_bytes,
                    member.config.capacity_bytes,
                ));
            }
        }
        drop(runtime);
        if !below_high_watermark.is_empty() {
            candidates = below_high_watermark;
        }
        self.adaptive
            .lock()
            .map_err(|_| StoreError::Other("pool adaptive lock poisoned".into()))?
            .choose_write(&candidates)
            .ok_or_else(|| StoreError::Other("no writable pool member has capacity".into()))
    }

    fn repair_location(
        &self,
        hash: Hash,
        data: &[u8],
        expected: LocationRecord,
    ) -> Result<bool, StoreError> {
        self.repair_location_excluding(hash, data, expected, HashSet::new())
    }

    fn repair_location_excluding(
        &self,
        hash: Hash,
        data: &[u8],
        expected: LocationRecord,
        mut excluded: HashSet<PoolMemberId>,
    ) -> Result<bool, StoreError> {
        let preferred = expected.preferred_member();
        let mut next = (!excluded.contains(&preferred)
            && self.member_state(preferred)? == Some(PoolMemberState::Active))
        .then_some(preferred);
        let mut last_error = None;
        let (target, inserted) = loop {
            let target = match next.take() {
                Some(target) => target,
                None => match self.choose_write_member_excluding(
                    data.len() as u64,
                    &excluded,
                    &HashMap::new(),
                ) {
                    Ok(target) => target,
                    Err(error) => {
                        return Err(last_error.unwrap_or(error));
                    }
                },
            };
            let result = self
                .get_member(target)
                .and_then(|store| self.write_verified_member(target, &store, hash, data));
            match result {
                Ok(inserted) => break (target, inserted),
                Err(error)
                    if self
                        .physical_space
                        .as_ref()
                        .is_some_and(|guard| guard.stop_after_write_error(&error)) =>
                {
                    return Err(self.physical_space.as_ref().unwrap().refusal_error().into())
                }
                Err(error) => {
                    excluded.insert(target);
                    last_error = Some(error);
                }
            }
        };
        let stored = LocationRecord::Stored {
            member: target,
            size: data.len() as u64,
        };

        let mut wtxn = self.env.write_txn().map_err(map_heed)?;
        let current = self
            .locations
            .get(&wtxn, &hash)
            .map_err(map_heed)?
            .map(LocationRecord::decode)
            .transpose()?;
        if current == Some(expected) {
            self.set_location_txn(&mut wtxn, hash, Some(stored))?;
            wtxn.commit().map_err(map_heed)?;
            return Ok(inserted);
        }
        drop(wtxn);

        if let Some(current) = current {
            if self.read_verified_location(&hash, current)?.is_some() {
                return Ok(false);
            }
        }
        Err(StoreError::Other(format!(
            "pool location changed while repairing {hash:?}"
        )))
    }

    fn read_verified_location(
        &self,
        hash: &Hash,
        location: LocationRecord,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let mut ids_buf = [PoolMemberId::ZERO; 2];
        let ids_len = match location {
            LocationRecord::Pending { member, .. } | LocationRecord::Stored { member, .. } => {
                ids_buf[0] = member;
                1
            }
            LocationRecord::Moving { source, target, .. } => {
                ids_buf[0] = target;
                ids_buf[1] = source;
                2
            }
        };
        let ids = &mut ids_buf[..ids_len];
        if ids.len() > 1 {
            self.adaptive
                .lock()
                .map_err(|_| StoreError::Other("pool adaptive lock poisoned".into()))?
                .order_reads(ids);
        }

        let mut first_error = None;
        for &id in ids.iter() {
            let (store, gate) = match self.get_member_and_gate(id, false) {
                Ok(pair) => pair,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            match self.read_verified_member_with_gate(id, &store, &gate, hash) {
                Ok(Some(data)) => return Ok(Some(data)),
                Ok(None) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }

    fn read_verified_member_with_gate(
        &self,
        id: PoolMemberId,
        store: &LmdbBlobStore,
        gate: &ConcurrencyGate,
        hash: &Hash,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let _permit = gate.acquire()?;
        let started = Instant::now();
        let result = store.get_sync(hash);
        match result {
            Ok(Some(data)) if sha256(&data) == *hash => {
                self.record_read(id, started.elapsed(), true);
                Ok(Some(data))
            }
            Ok(Some(_)) => {
                self.record_read(id, started.elapsed(), false);
                Err(StoreError::Other(format!(
                    "pool member {id} returned corrupt bytes"
                )))
            }
            Ok(None) => {
                self.record_read(id, started.elapsed(), true);
                Ok(None)
            }
            Err(error) => {
                self.record_read(id, started.elapsed(), false);
                Err(error)
            }
        }
    }

    fn write_verified_member(
        &self,
        id: PoolMemberId,
        store: &LmdbBlobStore,
        hash: Hash,
        data: &[u8],
    ) -> Result<bool, StoreError> {
        let gate = self.member_gate(id, true)?;
        let _permit = gate.acquire()?;
        if let Some(existing) = store.get_sync(&hash)? {
            if sha256(&existing) == hash {
                return Ok(false);
            }
            store.delete_sync(&hash)?;
        }
        let started = Instant::now();
        let result = store.put_sync(hash, data);
        let success = result.is_ok();
        self.record_write(id, started.elapsed(), data.len(), success);
        let inserted = result?;
        let written = store
            .get_sync(&hash)?
            .ok_or_else(|| StoreError::Other(format!("pool member {id} lost a committed write")))?;
        if sha256(&written) != hash {
            self.record_member_failure(id, true);
            return Err(StoreError::Other(format!(
                "pool member {id} committed corrupt bytes"
            )));
        }
        Ok(inserted)
    }

    fn delete_member_blob(
        &self,
        id: PoolMemberId,
        store: &LmdbBlobStore,
        hash: &Hash,
    ) -> Result<bool, StoreError> {
        let gate = self.member_gate(id, true)?;
        let _permit = gate.acquire()?;
        store.delete_sync(hash)
    }

    fn record_read(&self, id: PoolMemberId, elapsed: Duration, success: bool) {
        if let Ok(mut adaptive) = self.adaptive.lock() {
            adaptive.record_read(id, elapsed, success);
        }
    }

    fn record_write(&self, id: PoolMemberId, elapsed: Duration, bytes: usize, success: bool) {
        if let Ok(mut adaptive) = self.adaptive.lock() {
            adaptive.record_write(id, elapsed, bytes, success);
        }
    }

    fn record_member_failure(&self, id: PoolMemberId, write: bool) {
        if write {
            self.record_write(id, Duration::ZERO, 0, false);
        } else {
            self.record_read(id, Duration::ZERO, false);
        }
    }

    fn sample_temperature_access(&self, hash: Hash, location: LocationRecord) {
        if !self.temperature_config.enabled {
            return;
        }
        let sample_rate = u64::from(self.temperature_config.read_sample_rate.max(1));
        let access = self
            .temperature_access_counter
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if !access.is_multiple_of(sample_rate) {
            return;
        }
        if let Ok(mut temperature) = self.temperature.lock() {
            temperature
                .samples
                .observe(hash, location, unix_timestamp_now());
        }
    }
}

#[async_trait]
impl Store for PoolStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.put_sync(hash, &data)
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.put_many_sync(&items)
    }

    async fn put_many_optimistic(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.put_many_optimistic_sync(&items)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.get_sync(hash)
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.get_many_sync(hashes)
    }

    async fn get_range(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.get_range_sync(hash, start, end_inclusive)
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        self.blob_size_sync(hash)
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.exists(hash)
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        self.committed_hashes_sync(hashes)
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.delete_sync(hash)
    }

    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        self.delete_many_sync(&hashes)
    }

    async fn stats(&self) -> StoreStats {
        PoolStore::stats(self).unwrap_or_default()
    }

    async fn pin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.pin_sync(hash)
    }

    async fn unpin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.unpin_sync(hash)
    }

    fn pin_count(&self, hash: &Hash) -> u32 {
        self.pin_count_sync(hash).unwrap_or(0)
    }
}

fn encode_manifest(manifest: &PoolManifest) -> Result<Vec<u8>, StoreError> {
    rmp_serde::to_vec_named(manifest)
        .map_err(|error| StoreError::Other(format!("encode pool manifest: {error}")))
}

fn decode_manifest(bytes: &[u8]) -> Result<PoolManifest, StoreError> {
    let manifest: PoolManifest = rmp_serde::from_slice(bytes)
        .map_err(|error| StoreError::Other(format!("decode pool manifest: {error}")))?;
    if manifest.version != 1 {
        return Err(StoreError::Other(format!(
            "unsupported pool manifest version {}",
            manifest.version
        )));
    }
    Ok(manifest)
}

fn member_hash_key(member: PoolMemberId, hash: Hash) -> [u8; 48] {
    let mut key = [0u8; 48];
    key[..16].copy_from_slice(member.as_bytes());
    key[16..].copy_from_slice(&hash);
    key
}

fn decode_pin_count(bytes: &[u8]) -> Result<u32, StoreError> {
    Ok(u32::from_be_bytes(bytes.try_into().map_err(|_| {
        StoreError::Other("invalid pool pin count".into())
    })?))
}

fn unix_timestamp_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn verify_batch_payloads(
    member_id: PoolMemberId,
    hashes: &[Hash],
    raw_values: Vec<Option<Vec<u8>>>,
) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
    const PARALLEL_VERIFY_THRESHOLD: usize = 32;
    let verify_one = |hash: &Hash, value: Option<Vec<u8>>| -> Result<Option<Vec<u8>>, StoreError> {
        match value {
            Some(data) if sha256(&data) == *hash => Ok(Some(data)),
            Some(_) => Err(StoreError::Other(format!(
                "pool member {member_id} returned corrupt bytes"
            ))),
            None => Ok(None),
        }
    };

    if hashes.len() < PARALLEL_VERIFY_THRESHOLD {
        return hashes
            .iter()
            .zip(raw_values)
            .map(|(hash, value)| verify_one(hash, value))
            .collect();
    }

    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8)
        .min((hashes.len() / 16).max(1));
    if workers <= 1 {
        return hashes
            .iter()
            .zip(raw_values)
            .map(|(hash, value)| verify_one(hash, value))
            .collect();
    }

    let chunk_size = hashes.len().div_ceil(workers);
    let mut paired: Vec<(Hash, Option<Vec<u8>>)> = hashes.iter().copied().zip(raw_values).collect();
    let mut chunks = Vec::with_capacity(workers);
    while !paired.is_empty() {
        let take = chunk_size.min(paired.len());
        let rest = paired.split_off(take);
        chunks.push(paired);
        paired = rest;
    }

    let verified_chunks: Vec<Vec<Result<Option<Vec<u8>>, StoreError>>> =
        std::thread::scope(|scope| {
            let handles: Vec<_> = chunks
                .into_iter()
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk
                            .into_iter()
                            .map(|(hash, value)| verify_one(&hash, value))
                            .collect()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect()
        });

    let mut out = Vec::with_capacity(hashes.len());
    for chunk in verified_chunks {
        out.extend(chunk);
    }
    out
}

fn put_many_report(
    total: usize,
    ordered: &[(Hash, u64)],
    inserted: &HashSet<Hash>,
) -> PutManyReport {
    let mut report = PutManyReport {
        total,
        ..PutManyReport::default()
    };
    for (hash, bytes) in ordered {
        if inserted.contains(hash) {
            report.inserted = report.inserted.saturating_add(1);
            report.inserted_bytes = report.inserted_bytes.saturating_add(*bytes);
            report.inserted_hashes.push(*hash);
        }
    }
    report
}

fn map_heed(error: heed::Error) -> StoreError {
    super::map_heed_error(error)
}
