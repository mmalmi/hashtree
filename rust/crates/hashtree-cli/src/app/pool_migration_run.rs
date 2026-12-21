use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::args::PoolMigrationControllerArgs;
use super::pool_migration_controller::{
    run_pool_migration_controller, PoolMigrationControllerOptions,
};
#[cfg(feature = "lmdb")]
use super::pool_migration_evidence::validate_terminal_catalog_target_evidence;
use super::pool_migration_evidence::{
    consume_matching_source_evidence, SourceEvidenceManifestReaderV3, SourceEvidenceUnionReaderV3,
};
#[cfg(test)]
use super::pool_migration_launch::write_durable_pool_migration_cursor;
use super::pool_migration_launch::{
    acknowledge_pool_migration_launch, validate_source_read_concurrency,
    validate_stopped_final_batch_size, PoolMigrationLaunchContext, PoolMigrationSourceUnionAuditV3,
    MAX_FINAL_REOPEN_BATCHES,
};
use super::pool_migration_receipt::{
    validate_frozen_source_generation, PoolMigrationSourceTerminalReceiptV3, SourceContentAuditV3,
};

pub(super) struct MigrateLmdbArgs {
    pub(super) launch_request: PathBuf,
    pub(super) launch_request_wait_seconds: u64,
    pub(super) source: PathBuf,
    pub(super) source_external_dir: Option<PathBuf>,
    pub(super) state_file: PathBuf,
    pub(super) batch_size: usize,
    pub(super) max_buffer_mib: u64,
    pub(super) source_read_concurrency: usize,
    pub(super) reopen_batches: usize,
    pub(super) max_items: Option<usize>,
    pub(super) resume: bool,
}

pub(super) fn run_launch_migrate_lmdb_v3(arguments: PoolMigrationControllerArgs) -> Result<()> {
    let arguments = Box::new(arguments);
    let PoolMigrationControllerArgs {
        preflight,
        rollout_dir,
        rollout_id,
        phase,
        controller_executable,
        controller_systemd_unit,
        controller_systemd_fragment,
        controller_systemd_environment_file,
        controller_state_input,
        source_baseline_input,
        pool_topology_input,
        additional_cas,
        writer_units,
        systemd_unit,
        systemctl,
        systemd_fragment,
        systemd_environment_file,
        service_gid,
        migration_binary,
        target_data_dir,
        pool,
        delete_protection_lease_id,
        delete_protection_record_sha256,
        source,
        source_external_dir,
        state_file,
        batch_size,
        max_buffer_mib,
        source_read_concurrency,
        reopen_batches,
        max_items,
        launch_request_wait_seconds,
        acknowledgement_wait_seconds,
    } = *arguments;
    run_pool_migration_controller(PoolMigrationControllerOptions {
        preflight,
        rollout_dir,
        rollout_id,
        phase,
        controller_executable,
        controller_systemd_unit,
        controller_systemd_fragment,
        controller_systemd_environment_file,
        controller_state_input,
        source_baseline_input,
        pool_topology_input,
        additional_cas,
        writer_units,
        systemd_unit,
        systemctl,
        systemd_fragment,
        systemd_environment_file,
        service_gid,
        migration_binary,
        target_data_dir,
        pool,
        delete_protection_lease_id,
        delete_protection_record_sha256,
        source,
        source_external_dir,
        state_file,
        batch_size,
        max_buffer_mib,
        source_read_concurrency,
        reopen_batches,
        max_items,
        launch_request_wait: Duration::from_secs(launch_request_wait_seconds),
        acknowledgement_wait: Duration::from_secs(acknowledgement_wait_seconds),
    })?;
    Ok(())
}

#[cfg(feature = "lmdb")]
pub(super) fn run_migrate_lmdb(
    data_dir: &Path,
    pool_path: &Path,
    args: MigrateLmdbArgs,
) -> Result<()> {
    use hashtree_lmdb::{PoolMemberRuntimePaths, PoolStore, PoolStoreConfig};

    let MigrateLmdbArgs {
        launch_request,
        launch_request_wait_seconds,
        source,
        source_external_dir,
        state_file,
        batch_size,
        max_buffer_mib,
        source_read_concurrency,
        reopen_batches,
        max_items,
        resume,
    } = args;
    let resolve_path = |path: PathBuf| {
        if path.is_absolute() {
            path
        } else {
            data_dir.join(path)
        }
    };
    use hashtree_lmdb::{
        reconcile_lmdb_source_hashes_with_max_buffer_bytes_and_authorizer, ExternalBlobOptions,
        LmdbBlobReader, PoolMigrationAuditStore,
    };

    if batch_size == 0
        || max_buffer_mib == 0
        || source_read_concurrency == 0
        || reopen_batches == 0
        || max_items == Some(0)
    {
        bail!(
            "migration batch size, max buffer MiB, source read concurrency, reopen batches, and max items must be non-zero"
        );
    }
    validate_source_read_concurrency(source_read_concurrency)?;
    let max_buffer_bytes = max_buffer_mib
        .checked_mul(1024 * 1024)
        .and_then(|bytes| usize::try_from(bytes).ok())
        .context("migration max buffer MiB is too large for this platform")?;
    let source = resolve_path(source);
    let state_file = resolve_path(state_file);
    let source_external_dir = source_external_dir.map(resolve_path);
    let launch = acknowledge_pool_migration_launch(PoolMigrationLaunchContext {
        launch_request: &launch_request,
        source: &source,
        source_external_dir: source_external_dir.as_deref(),
        pool: &pool_path,
        state_file: &state_file,
        resume,
        max_items,
        request_wait: Duration::from_secs(launch_request_wait_seconds),
    })?;
    if launch.final_stopped_pass && reopen_batches > MAX_FINAL_REOPEN_BATCHES {
        bail!(
            "stopped final migration requires --reopen-batches <= {MAX_FINAL_REOPEN_BATCHES} for bounded fence revalidation"
        );
    }
    validate_stopped_final_batch_size(launch.final_stopped_pass, batch_size)?;
    if launch.final_stopped_source_pass {
        run_final_stopped_source_audit(
            &launch,
            batch_size,
            max_buffer_bytes,
            source_read_concurrency,
            reopen_batches,
        )?;
        println!("Cursor: {}", state_file.display());
        return Ok(());
    }
    if launch.final_stopped_full_pass {
        run_final_stopped_full_reconciliation(
            &launch,
            batch_size,
            max_buffer_bytes,
            source_read_concurrency,
            reopen_batches,
        )?;
        println!("Cursor: {}", state_file.display());
        return Ok(());
    }
    launch.ensure_store_paths()?;
    let online_audit_path = launch.online_audit_path()?;
    if online_audit_path.canonicalize().with_context(|| {
        format!(
            "canonicalize online migration audit directory {}",
            online_audit_path.display()
        )
    })? != online_audit_path
    {
        bail!("online migration audit directory is not an exact canonical path");
    }
    let audit_metadata = std::fs::symlink_metadata(&online_audit_path)
        .context("inspect online migration audit directory")?;
    if !audit_metadata.file_type().is_dir() {
        bail!("online migration audit path is not a directory");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let service_gid = unsafe { libc::getegid() };
        if audit_metadata.uid() != 0
            || audit_metadata.gid() != service_gid
            || audit_metadata.mode() & 0o7777 != 0o750
        {
            bail!(
                "online migration audit directory must be root-owned by the service GID with mode 0750"
            );
        }
        for (name, mode) in [("data.mdb", 0o640), ("lock.mdb", 0o660)] {
            let metadata = std::fs::symlink_metadata(online_audit_path.join(name))
                .with_context(|| format!("inspect online audit {name}"))?;
            if !metadata.file_type().is_file()
                || metadata.nlink() != 1
                || metadata.uid() != 0
                || metadata.gid() != service_gid
                || metadata.mode() & 0o7777 != mode
            {
                bail!("online audit {name} differs from root-owned authority");
            }
        }
    }
    let online_audit =
        PoolMigrationAuditStore::open_read_only(&online_audit_path, launch.online_audit_binding()?)
            .map_err(anyhow::Error::from)?;
    let online_retirement = launch.online_retirement_authority_held()?;
    let mut cursor = launch.cursor;
    let mut verified = 0usize;
    let mut scanned = 0usize;
    let mut already_present = 0usize;
    let mut audit_reused = 0usize;
    let mut target_audit_reused = 0usize;
    let mut inserted = 0usize;
    let mut inserted_bytes = 0u64;
    let mut source_completed = false;
    'mapping_epochs: loop {
        if max_items.is_some_and(|maximum| scanned >= maximum) {
            break;
        }

        launch.ensure_store_paths()?;
        launch.ensure_final_writer_fence()?;
        let mut pool_config = PoolStoreConfig::default();
        pool_config.temperature.enabled = false;
        pool_config.catalog_lmdb_identity = Some(launch.pool_catalog_lmdb_identity());
        pool_config.expected_manifest_sha256 = Some(launch.pool_manifest_sha256());
        pool_config.member_runtime_paths = launch
            .pool_member_runtime_paths()
            .into_iter()
            .map(|paths| {
                Ok(PoolMemberRuntimePaths {
                    id: paths.id.parse()?,
                    configured_path: paths.configured_path,
                    runtime_path: paths.runtime_path,
                    configured_external_path: paths.configured_external_path,
                    runtime_external_path: paths.runtime_external_path,
                    lmdb_identity: paths.lmdb_identity,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let pool = PoolStore::open(launch.pool(), pool_config.clone())?;
        let external = launch.source_external().map(|path| ExternalBlobOptions {
            base_path: path.to_path_buf(),
            min_bytes: 1,
            sync: true,
            pack_target_bytes: None,
        });
        let reader = LmdbBlobReader::open_with_external_read_concurrency_and_pinned_identity(
            launch.source(),
            external,
            source_read_concurrency,
            launch.source_lmdb_identity(),
        )?;
        let mut source_key_scanner =
            reader.parallel_raw_key_scanner(cursor, source_read_concurrency)?;
        let mut epoch_batches = 0usize;

        loop {
            let remaining = max_items
                .map(|maximum| maximum.saturating_sub(scanned))
                .unwrap_or(batch_size);
            if remaining == 0 {
                break 'mapping_epochs;
            }
            let limit = batch_size.min(remaining);
            launch.ensure_final_writer_masks()?;
            let mut authorize_target_write = |batch_cursor, write_count| {
                launch
                    .authorize_checkpoint("migration-batch", batch_cursor, Some(write_count))
                    .map_err(|error| {
                        hashtree_core::store::StoreError::Other(format!(
                            "root checkpoint rejected target mutation: {error:#}"
                        ))
                    })
            };
            let hashes = source_key_scanner.next_page(limit)?;
            if hashes.is_empty() {
                drop(source_key_scanner);
                launch.ensure_checkpoint_broker_alive()?;
                launch.ensure_final_writer_masks()?;
                if let Some(missing) = online_audit.first_unreconciled_source_key_parallel(
                    &reader,
                    batch_size,
                    source_read_concurrency,
                )? {
                    launch.reset_online_cursor()?;
                    cursor = None;
                    println!(
                        "Online source reconciliation catch-up: source key {} is not yet in the durable reconciled set; restarting the key scan",
                        hashtree_core::to_hex(&missing),
                    );
                    if max_items.is_some_and(|maximum| scanned >= maximum) {
                        break 'mapping_epochs;
                    }
                    break;
                }
                source_completed = true;
                break 'mapping_epochs;
            }
            let batch = reconcile_lmdb_source_hashes_with_max_buffer_bytes_and_authorizer(
                &reader,
                &pool,
                &hashes,
                max_buffer_bytes,
                &mut authorize_target_write,
            )?;
            if batch.last_hash != hashes.last().copied()
                || batch.source_entries.len() != hashes.len()
            {
                bail!("key-only source reconciliation changed its exact scanned page");
            }
            let source_entries = batch.source_entries.clone();
            let covered = online_audit.contains_source_reconciled_exact_sorted(&source_entries)?;
            let missing_entries = source_entries
                .iter()
                .zip(&covered)
                .filter_map(|(entry, present)| (!present).then_some(*entry))
                .collect::<Vec<_>>();
            launch.ensure_checkpoint_broker_alive()?;
            launch.ensure_final_writer_masks()?;
            scanned = scanned.saturating_add(batch.scanned);
            audit_reused =
                audit_reused.saturating_add(covered.iter().filter(|present| **present).count());
            already_present = already_present.saturating_add(batch.already_present);
            verified = verified.saturating_add(batch.verified);
            inserted = inserted.saturating_add(batch.inserted);
            inserted_bytes = inserted_bytes.saturating_add(batch.inserted_bytes);
            cursor = batch.last_hash;
            let cursor_hash = cursor.expect("non-empty migration batch has a cursor");
            if batch.write_batches > 0 {
                pool.validate_controlled_authority_and_sync()?;
            }
            if !missing_entries.is_empty() {
                if batch.write_batches == 0 {
                    pool.validate_controlled_authority()?;
                }
                launch.authorize_online_source_audit_batch(
                    cursor_hash,
                    batch.scanned,
                    &missing_entries,
                )?;
            }
            launch.ensure_store_paths()?;
            launch.write_cursor(&hashtree_core::to_hex(&cursor_hash))?;
            println!(
                "Migration batch: scanned {}, reconciliation reused {}, exact Stored {}, source bodies read+verified {}, writes {}, peak buffered {} bytes, scan {} us, catalog probe {} us, source read {} us, source verify {} us, target write {} us",
                batch.scanned,
                covered.iter().filter(|present| **present).count(),
                batch.already_present,
                batch.verified,
                batch.write_batches,
                batch.peak_buffered_bytes,
                batch.scan_micros,
                batch.catalog_probe_micros,
                batch.source_read_micros,
                batch.source_verify_micros,
                batch.target_write_micros,
            );
            epoch_batches = epoch_batches.saturating_add(1);
            if epoch_batches >= reopen_batches {
                println!(
                    "Migration mappings reopened after {epoch_batches} batches at cursor {}",
                    hashtree_core::to_hex(&cursor_hash)
                );
                break;
            }
        }
    }
    let mut target_completed = false;
    if source_completed && online_retirement {
        target_completed = true;
    } else if source_completed && max_items.is_none_or(|maximum| scanned < maximum) {
        let require_terminal_target = launch.target_writers_fenced();
        let mut target_cursor = online_audit.target_cursor()?;
        'target_epochs: loop {
            if max_items.is_some_and(|maximum| scanned >= maximum) {
                break;
            }
            launch.ensure_store_paths()?;
            launch.ensure_final_writer_fence()?;
            let mut pool_config = PoolStoreConfig::default();
            pool_config.temperature.enabled = false;
            pool_config.catalog_lmdb_identity = Some(launch.pool_catalog_lmdb_identity());
            pool_config.expected_manifest_sha256 = Some(launch.pool_manifest_sha256());
            pool_config.member_runtime_paths = launch
                .pool_member_runtime_paths()
                .into_iter()
                .map(|paths| {
                    Ok(PoolMemberRuntimePaths {
                        id: paths.id.parse()?,
                        configured_path: paths.configured_path,
                        runtime_path: paths.runtime_path,
                        configured_external_path: paths.configured_external_path,
                        runtime_external_path: paths.runtime_external_path,
                        lmdb_identity: paths.lmdb_identity,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let pool = PoolStore::open(launch.pool(), pool_config)?;
            let mut epoch_batches = 0usize;
            loop {
                let remaining = max_items
                    .map(|maximum| maximum.saturating_sub(scanned))
                    .unwrap_or(batch_size);
                if remaining == 0 {
                    break 'target_epochs;
                }
                let limit = batch_size.min(remaining);
                launch.ensure_final_writer_masks()?;
                let page = pool.scan_catalog_locations_after(target_cursor, limit)?;
                if page.is_empty() {
                    launch.ensure_checkpoint_broker_alive()?;
                    launch.ensure_final_writer_masks()?;
                    if let Some((missing, size)) = first_unverified_pool_target(
                        &online_audit,
                        &pool,
                        batch_size,
                        require_terminal_target,
                    )? {
                        launch.reset_online_target_audit_cursor()?;
                        target_cursor = None;
                        println!(
                            "Online target audit catch-up: Pool {} / {} bytes is not yet in the root-owned target proof set; restarting the catalog scan",
                            hashtree_core::to_hex(&missing),
                            size,
                        );
                        break;
                    }
                    target_completed = true;
                    break 'target_epochs;
                }
                let stored_entries = page
                    .iter()
                    .filter_map(|(hash, location)| match location {
                        hashtree_lmdb::PoolCatalogLocation::Stored { size, .. } => {
                            Some(Ok((*hash, *size)))
                        }
                        hashtree_lmdb::PoolCatalogLocation::Pending { .. } => {
                            require_terminal_target.then(|| {
                                bail!(
                                    "target-fenced online audit found pending Pool location {}",
                                    hashtree_core::to_hex(hash)
                                )
                            })
                        }
                        hashtree_lmdb::PoolCatalogLocation::Moving { .. } => {
                            require_terminal_target.then(|| {
                                bail!(
                                    "target-fenced online audit found moving Pool location {}",
                                    hashtree_core::to_hex(hash)
                                )
                            })
                        }
                        hashtree_lmdb::PoolCatalogLocation::Missing => require_terminal_target
                            .then(|| {
                                bail!(
                                    "target-fenced online audit found missing Pool location {}",
                                    hashtree_core::to_hex(hash)
                                )
                            }),
                    })
                    .collect::<Result<Vec<_>>>()?;
                let covered = online_audit.contains_target_exact_sorted(&stored_entries)?;
                let missing = stored_entries
                    .iter()
                    .zip(&covered)
                    .filter_map(|(entry, present)| (!present).then_some(*entry))
                    .collect::<Vec<_>>();
                let page_cursor = page
                    .last()
                    .map(|(hash, _)| *hash)
                    .context("nonempty target catalog page has no cursor")?;
                pool.validate_controlled_authority()?;
                launch.authorize_online_target_audit_batch(page_cursor, page.len(), &missing)?;
                launch.ensure_store_paths()?;
                target_cursor = Some(page_cursor);
                scanned = scanned.saturating_add(page.len());
                target_audit_reused = target_audit_reused
                    .saturating_add(covered.iter().filter(|present| **present).count());
                println!(
                    "Target audit batch: scanned {}, reused {}, newly root-verified {}",
                    page.len(),
                    covered.iter().filter(|present| **present).count(),
                    missing.len(),
                );
                epoch_batches = epoch_batches.saturating_add(1);
                if epoch_batches >= reopen_batches {
                    println!(
                        "Target audit mappings reopened after {epoch_batches} batches at cursor {}",
                        hashtree_core::to_hex(&page_cursor)
                    );
                    break;
                }
            }
        }
    }
    let retirement_authority_held =
        online_retirement && launch.online_retirement_authority_held()?;
    let completed = source_completed
        && target_completed
        && ((launch.source_writers_fenced() && launch.target_writers_fenced())
            || retirement_authority_held);
    if completed {
        launch.authorize_checkpoint("online-evidence-publication", cursor, None)?;
        let mut source_evidence = launch.create_source_evidence_writer()?;
        let source_summary =
            online_audit.for_each_source_reconciled_batch(batch_size, |entries| {
                source_evidence.append(entries).map_err(|error| {
                    hashtree_core::store::StoreError::Other(format!(
                        "append online source evidence: {error:#}"
                    ))
                })
            })?;
        let source_evidence = source_evidence.finish()?;
        let mut target_evidence = launch.create_online_target_evidence_writer()?;
        let target_summary =
            online_audit.for_each_target_verified_batch(batch_size, |entries| {
                target_evidence.append(entries).map_err(|error| {
                    hashtree_core::store::StoreError::Other(format!(
                        "append online target evidence: {error:#}"
                    ))
                })
            })?;
        let target_evidence = target_evidence.finish()?;
        launch.ensure_checkpoint_broker_alive()?;
        launch.authorize_checkpoint("online-audit-publication", cursor, None)?;
        launch.write_online_target_audit_receipt(
            online_audit_path,
            online_audit.binding(),
            source_evidence,
            &source_summary,
            target_evidence,
            &target_summary,
        )?;
        launch.ensure_checkpoint_broker_alive()?;
        launch.authorize_checkpoint("online-readiness", cursor, None)?;
    }
    println!(
        "Migration pass: scanned {scanned}, source reconciliation reused {audit_reused}, target body audit reused {target_audit_reused}, exact Stored {already_present}, source bodies read+verified {verified}, inserted {inserted} blobs / {inserted_bytes} bytes, source reconciled: {source_completed}, target bodies covered: {target_completed}, source fence held: {}, target fence held: {}, completed: {completed}",
        launch.source_writers_fenced(),
        launch.target_writers_fenced(),
    );
    println!("Cursor: {}", state_file.display());
    Ok(())
}

#[cfg(feature = "lmdb")]
fn first_unverified_pool_target(
    audit: &hashtree_lmdb::PoolMigrationAuditStore,
    pool: &hashtree_lmdb::PoolStore,
    page_size: usize,
    require_terminal: bool,
) -> Result<Option<([u8; 32], u64)>> {
    if page_size == 0 {
        bail!("online target audit coverage page size must be non-zero");
    }
    let mut cursor = None;
    loop {
        let page = pool.scan_catalog_locations_after(cursor, page_size)?;
        if page.is_empty() {
            return Ok(None);
        }
        let stored = page
            .iter()
            .filter_map(|(hash, location)| match location {
                hashtree_lmdb::PoolCatalogLocation::Stored { size, .. } => Some(Ok((*hash, *size))),
                hashtree_lmdb::PoolCatalogLocation::Pending { .. } => require_terminal.then(|| {
                    bail!(
                        "target-fenced coverage scan found pending Pool location {}",
                        hashtree_core::to_hex(hash)
                    )
                }),
                hashtree_lmdb::PoolCatalogLocation::Moving { .. } => require_terminal.then(|| {
                    bail!(
                        "target-fenced coverage scan found moving Pool location {}",
                        hashtree_core::to_hex(hash)
                    )
                }),
                hashtree_lmdb::PoolCatalogLocation::Missing => require_terminal.then(|| {
                    bail!(
                        "target-fenced coverage scan found missing Pool location {}",
                        hashtree_core::to_hex(hash)
                    )
                }),
            })
            .collect::<Result<Vec<_>>>()?;
        let covered = audit.contains_target_exact_sorted(&stored)?;
        if let Some((entry, _)) = stored.iter().zip(covered).find(|(_, present)| !present) {
            return Ok(Some(*entry));
        }
        cursor = page.last().map(|(hash, _)| *hash);
    }
}

#[cfg(feature = "lmdb")]
fn run_final_stopped_source_audit(
    launch: &super::pool_migration_launch::AcknowledgedPoolMigrationLaunch,
    batch_size: usize,
    _max_buffer_bytes: usize,
    source_read_concurrency: usize,
    reopen_batches: usize,
) -> Result<()> {
    use hashtree_lmdb::{
        ExternalBlobOptions, LmdbBlobReader, LmdbEnvironmentGeneration, LmdbSourceKeyAuditBuilder,
    };

    let online = launch.online_target_audit()?.receipt.clone();
    let mut online_evidence = SourceEvidenceManifestReaderV3::open(&online.source_evidence)?;
    let mut next_online = online_evidence.next_entry()?;
    let mut cursor = None;
    let mut scanned = 0usize;
    let mut verified = 0usize;
    let mut verified_bytes = 0u64;
    let mut source_content_hasher = Sha256::new();
    source_content_hasher.update(b"hashtree-pool-migration-source-content/v3\0");
    let mut source_key_audit = LmdbSourceKeyAuditBuilder::new();
    let mut source_evidence = launch.create_source_evidence_writer()?;
    let mut generation: Option<LmdbEnvironmentGeneration> = None;
    loop {
        launch.ensure_source_paths()?;
        launch.ensure_final_writer_fence()?;
        let external = launch.source_external().map(|path| ExternalBlobOptions {
            base_path: path.to_path_buf(),
            min_bytes: 1,
            sync: true,
            pack_target_bytes: None,
        });
        let reader = LmdbBlobReader::open_with_external_read_concurrency_and_pinned_identity(
            launch.source(),
            external,
            source_read_concurrency,
            launch.source_lmdb_identity(),
        )?;
        let opened_generation = reader.environment_generation();
        if generation.is_some_and(|expected| expected != opened_generation) {
            bail!("source LMDB generation changed across mapping reopen");
        }
        generation = Some(opened_generation);
        let mut source_key_scanner =
            reader.parallel_raw_key_scanner(cursor, source_read_concurrency)?;
        if source_key_scanner.snapshot_transaction_id() != opened_generation.last_txn_id as usize {
            bail!("terminal source key workers opened a different LMDB generation");
        }
        let mut epoch_batches = 0usize;
        loop {
            launch.ensure_final_writer_masks()?;
            let hashes = source_key_scanner.next_page(batch_size)?;
            launch.ensure_checkpoint_broker_alive()?;
            launch.ensure_final_writer_masks()?;
            if hashes.is_empty() {
                drop(source_key_scanner);
                launch.authorize_checkpoint("source-keyset-audit", cursor, None)?;
                let (source_blob_entries, _) = reader.database_entry_counts()?;
                if source_key_audit.blob_entries() != source_blob_entries {
                    bail!(
                        "terminal source key scan count {} differs from LMDB blob entry count {}",
                        source_key_audit.blob_entries(),
                        source_blob_entries
                    );
                }
                let source_audit = source_key_audit.finish();
                launch.ensure_checkpoint_broker_alive()?;
                if reader.environment_generation() != opened_generation {
                    bail!("source LMDB generation changed during terminal source audit");
                }
                while next_online.is_some() {
                    next_online = online_evidence.next_entry()?;
                }
                let online_summary = online_evidence.validated_summary()?;
                if online_summary.entries != online.source_verified_entries
                    || online_summary.bytes != online.source_verified_bytes
                    || hashtree_core::to_hex(&online_summary.content_sha256)
                        != online.source_content_sha256
                {
                    bail!("online target audit evidence changed during stopped boundary scan");
                }
                drop(reader);
                launch.ensure_source_paths()?;
                launch.ensure_final_writer_fence()?;
                launch.authorize_checkpoint("source-evidence-publication", cursor, None)?;
                let source_evidence = source_evidence.finish()?;
                launch.ensure_checkpoint_broker_alive()?;
                launch.authorize_checkpoint("source-generation-fingerprint", cursor, None)?;
                let source_generation = launch.capture_source_generation(opened_generation)?;
                launch.ensure_checkpoint_broker_alive()?;
                let content = SourceContentAuditV3 {
                    verified_entries: verified as u64,
                    verified_bytes,
                    sha256: source_content_hasher.finalize().into(),
                };
                launch.authorize_checkpoint("source-terminal-publication", cursor, None)?;
                launch.write_source_terminal_receipt(
                    &source_audit,
                    &content,
                    source_evidence,
                    source_generation,
                )?;
                launch.ensure_checkpoint_broker_alive()?;
                launch.ensure_source_paths()?;
                launch.ensure_final_writer_fence()?;
                launch.authorize_checkpoint("terminal-readiness", cursor, None)?;
                println!(
                    "Terminal source boundary: {} exact raw blob keys / {} Pool-sized reconciliation bytes, keyset {}, reconciliation {}",
                    source_audit.blob_entries,
                    content.verified_bytes,
                    hashtree_core::to_hex(&source_audit.sha256),
                    hashtree_core::to_hex(&content.sha256),
                );
                println!(
                    "Source boundary pass: scanned {scanned}, reused online reconciliation evidence {verified}, target writes 0, completed: true"
                );
                return Ok(());
            }
            source_key_audit.append_sorted(&hashes)?;
            let mut entries = Vec::with_capacity(hashes.len());
            for hash in &hashes {
                match consume_matching_source_evidence(
                    &mut online_evidence,
                    &mut next_online,
                    *hash,
                )? {
                    Some(online_size) => {
                        entries.push((*hash, online_size));
                    }
                    None => bail!(
                        "stopped source key {} is absent from the certified online target audit; rerun online-bounded catch-up",
                        hashtree_core::to_hex(hash),
                    ),
                }
            }
            for (hash, bytes) in &entries {
                source_content_hasher.update(hash);
                source_content_hasher.update(bytes.to_be_bytes());
            }
            source_evidence.append(&entries)?;
            let page_bytes = entries.iter().try_fold(0u64, |total, (_, size)| {
                total
                    .checked_add(*size)
                    .context("source page byte total overflow")
            })?;
            verified_bytes = verified_bytes
                .checked_add(page_bytes)
                .context("source audit byte total overflow")?;
            scanned = scanned
                .checked_add(entries.len())
                .context("source audit scan count overflow")?;
            verified = verified
                .checked_add(entries.len())
                .context("source audit verified count overflow")?;
            cursor = hashes.last().copied();
            let cursor_hash = cursor.context("non-empty source audit batch has no cursor")?;
            println!(
                "Source boundary batch: scanned {}, reused online reconciliation evidence {}, payload bytes read 0",
                entries.len(),
                entries.len(),
            );
            epoch_batches = epoch_batches.saturating_add(1);
            if epoch_batches >= reopen_batches {
                println!(
                    "Source audit mappings reopened after {epoch_batches} batches at cursor {}",
                    hashtree_core::to_hex(&cursor_hash)
                );
                break;
            }
        }
    }
}

#[cfg(feature = "lmdb")]
fn run_final_stopped_full_reconciliation(
    launch: &super::pool_migration_launch::AcknowledgedPoolMigrationLaunch,
    batch_size: usize,
    max_buffer_bytes: usize,
    source_read_concurrency: usize,
    reopen_batches: usize,
) -> Result<()> {
    use hashtree_lmdb::{
        reconcile_lmdb_source_union_page_with_max_buffer_bytes_and_authorizer, ExternalBlobOptions,
        LmdbBlobReader, PinnedLmdbFileIdentity, PinnedLmdbIdentity, PoolMemberRuntimePaths,
        PoolStore, PoolStoreConfig, PoolStoreReader,
    };

    struct SourcePlan {
        receipt: PoolMigrationSourceTerminalReceiptV3,
        runtime_path: PathBuf,
        runtime_external_path: Option<PathBuf>,
    }

    let source_plans = launch.source_terminal_runtime_plans()?;
    if source_plans.is_empty() {
        bail!("final-stopped-full requires a nonempty exact source-terminal receipt set");
    }
    let receipt_sha256 = source_plans
        .iter()
        .map(|plan| plan.validated.authority_sha256.clone())
        .collect::<Vec<_>>();
    let mut sources = Vec::with_capacity(source_plans.len());
    for plan in source_plans {
        let receipt = plan.validated.receipt;
        sources.push(SourcePlan {
            receipt,
            runtime_path: plan.runtime_path,
            runtime_external_path: plan.runtime_external_path,
        });
    }
    let evidence_authorities = sources
        .iter()
        .map(|source| source.receipt.source_evidence.clone())
        .collect::<Vec<_>>();
    let mut union = SourceEvidenceUnionReaderV3::open(&evidence_authorities)?;
    let target_evidence_authorities = sources
        .iter()
        .map(|source| source.receipt.online_target_evidence.clone())
        .collect::<Vec<_>>();

    let mut pool_config = PoolStoreConfig::default();
    pool_config.temperature.enabled = false;
    pool_config.catalog_lmdb_identity = Some(launch.pool_catalog_lmdb_identity());
    pool_config.expected_manifest_sha256 = Some(launch.pool_manifest_sha256());
    pool_config.member_runtime_paths = launch
        .pool_member_runtime_paths()
        .into_iter()
        .map(|paths| {
            Ok(PoolMemberRuntimePaths {
                id: paths.id.parse()?,
                configured_path: paths.configured_path,
                runtime_path: paths.runtime_path,
                configured_external_path: paths.configured_external_path,
                runtime_external_path: paths.runtime_external_path,
                lmdb_identity: paths.lmdb_identity,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    launch.ensure_store_paths()?;
    launch.ensure_final_writer_fence()?;

    let mut source_exhausted = false;
    loop {
        let body_readers = sources
            .iter()
            .map(|source| {
                let identity = PinnedLmdbIdentity {
                    data: PinnedLmdbFileIdentity {
                        device: source.receipt.source_lmdb_identity.data.device,
                        inode: source.receipt.source_lmdb_identity.data.inode,
                    },
                    lock: PinnedLmdbFileIdentity {
                        device: source.receipt.source_lmdb_identity.lock.device,
                        inode: source.receipt.source_lmdb_identity.lock.inode,
                    },
                };
                let external =
                    source
                        .runtime_external_path
                        .as_ref()
                        .map(|path| ExternalBlobOptions {
                            base_path: path.clone(),
                            min_bytes: 1,
                            sync: true,
                            pack_target_bytes: None,
                        });
                LmdbBlobReader::open_with_external_read_concurrency_and_pinned_identity(
                    &source.runtime_path,
                    external,
                    source_read_concurrency,
                    identity,
                )
                .map_err(anyhow::Error::from)
            })
            .collect::<Result<Vec<_>>>()?;
        let pool = PoolStore::open(launch.pool(), pool_config.clone())?;
        let mut epoch_pages = 0usize;
        while epoch_pages < reopen_batches {
            let mut page = Vec::with_capacity(batch_size);
            while page.len() < batch_size {
                let Some(entry) = union.next_entry()? else {
                    source_exhausted = true;
                    break;
                };
                page.push(entry);
            }
            if page.is_empty() {
                break;
            }

            let entries = page
                .iter()
                .map(|entry| (entry.hash, entry.size, entry.body_source))
                .collect::<Vec<_>>();
            let source_readers = body_readers.iter().collect::<Vec<_>>();
            launch.ensure_final_writer_masks()?;
            let mut authorize_target_write = |batch_cursor, write_count| {
                launch
                    .authorize_checkpoint("migration-batch", batch_cursor, Some(write_count))
                    .map_err(|error| {
                        hashtree_core::store::StoreError::Other(format!(
                            "root checkpoint rejected target mutation: {error:#}"
                        ))
                    })
            };
            let batch = reconcile_lmdb_source_union_page_with_max_buffer_bytes_and_authorizer(
                &source_readers,
                &pool,
                &entries,
                max_buffer_bytes,
                &mut authorize_target_write,
            )?;
            launch.ensure_checkpoint_broker_alive()?;
            launch.ensure_final_writer_masks()?;
            println!(
                "Final union page: {} keys, exact Stored {}, {} source read groups, source bodies read {}, inserted {} blobs / {} bytes",
                batch.scanned,
                batch.already_present,
                batch.source_read_groups,
                batch.verified,
                batch.inserted,
                batch.inserted_bytes,
            );
            epoch_pages = epoch_pages.saturating_add(1);
        }
        pool.validate_controlled_authority_and_sync()?;
        drop(pool);
        drop(body_readers);
        launch.ensure_store_paths()?;
        launch.ensure_final_writer_fence()?;
        if source_exhausted {
            break;
        }
        println!("Final reconciliation mappings reopened after {epoch_pages} pages");
    }

    let source_summaries = union.validated_source_summaries()?;
    let union_summary = union.validated_union_summary()?;
    for (source, evidence) in sources.iter().zip(source_summaries) {
        if evidence.entries != source.receipt.source_verified_entries
            || evidence.bytes != source.receipt.source_verified_bytes
            || hashtree_core::to_hex(&evidence.content_sha256)
                != source.receipt.source_content_sha256
        {
            bail!(
                "source evidence manifest {} differs from its terminal receipt",
                source.receipt.source_evidence.path.display()
            );
        }
        validate_frozen_source_generation(
            &source.receipt,
            &source.runtime_path,
            source.runtime_external_path.as_deref(),
        )?;
        launch.authorize_checkpoint("source-evidence-consumed", None, None)?;
        launch.ensure_checkpoint_broker_alive()?;
    }
    let revalidated_receipts = launch.source_terminal_receipts(false)?;
    let revalidated_sha256 = revalidated_receipts
        .into_iter()
        .map(|validated| validated.authority_sha256)
        .collect::<Vec<_>>();
    if revalidated_sha256 != receipt_sha256 {
        bail!("source-terminal receipt authority set changed during final reconciliation");
    }

    launch.ensure_store_paths()?;
    launch.ensure_final_writer_fence()?;
    launch.authorize_checkpoint("target-terminal-audit", None, None)?;
    let terminal_reader = PoolStoreReader::open_sequential_with_read_concurrency(
        launch.pool(),
        pool_config,
        source_read_concurrency,
    )?;
    let target_content = validate_terminal_catalog_target_evidence(
        &terminal_reader,
        &target_evidence_authorities,
        batch_size,
        || {
            launch.ensure_checkpoint_broker_alive()?;
            launch.ensure_final_writer_masks()
        },
    )?;
    for (source, evidence) in sources.iter().zip(&target_content.evidence) {
        if evidence.entries != source.receipt.online_target_verified_entries
            || evidence.bytes != source.receipt.online_target_verified_bytes
            || hashtree_core::to_hex(&evidence.content_sha256)
                != source.receipt.online_target_content_sha256
        {
            bail!(
                "certified target evidence manifest {} differs from its source-terminal receipt",
                source.receipt.online_target_evidence.path.display()
            );
        }
    }
    launch.ensure_checkpoint_broker_alive()?;
    launch.ensure_final_writer_masks()?;
    let terminal_audit = terminal_reader.validate_terminal_catalog_and_physical_state()?;
    launch.ensure_checkpoint_broker_alive()?;
    if terminal_audit.manifest_sha256 != launch.pool_manifest_sha256() {
        bail!("terminal Pool audit manifest differs from launch authority");
    }
    if target_content.catalog.entries != terminal_audit.stored_locations
        || target_content.catalog.bytes != terminal_audit.stored_bytes
    {
        bail!("terminal Pool catalog changed between target content proof and physical audit");
    }
    drop(terminal_reader);

    let source_union = PoolMigrationSourceUnionAuditV3 {
        receipt_sha256,
        source_count: sources.len() as u64,
        entries: union_summary.entries,
        bytes: union_summary.bytes,
        sha256: union_summary.content_sha256,
    };
    launch.ensure_store_paths()?;
    launch.ensure_final_writer_fence()?;
    launch.authorize_checkpoint("terminal-receipt-publication", None, None)?;
    launch.write_terminal_audit_receipt(&source_union, &target_content.catalog, &terminal_audit)?;
    launch.ensure_checkpoint_broker_alive()?;
    launch.ensure_store_paths()?;
    launch.ensure_final_writer_fence()?;
    launch.authorize_checkpoint("terminal-readiness", None, None)?;

    println!(
        "Final source union: {} sources / {} entries / {} bytes, reconciliation {}",
        source_union.source_count,
        source_union.entries,
        source_union.bytes,
        hashtree_core::to_hex(&source_union.sha256),
    );
    println!(
        "Single terminal Pool physical audit: stored {} blobs / {} bytes, catalog {}, physical {}",
        terminal_audit.stored_locations,
        terminal_audit.stored_bytes,
        hashtree_core::to_hex(&terminal_audit.catalog_sha256),
        hashtree_core::to_hex(&terminal_audit.physical_sha256),
    );
    Ok(())
}

#[cfg(feature = "lmdb")]
#[cfg(test)]
pub(super) fn write_pool_migration_cursor(path: &Path, value: &str) -> Result<()> {
    write_durable_pool_migration_cursor(path, value)
}
