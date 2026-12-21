use anyhow::{bail, Context, Result};
use hashtree_core::from_hex;
use std::path::{Path, PathBuf};

use super::args::PoolCommands;

pub(super) fn run_pool_command(data_dir: &Path, command: PoolCommands) -> Result<()> {
    #[cfg(feature = "lmdb")]
    {
        use hashtree_lmdb::{
            PoolMemberConfig, PoolMemberId, PoolStore, PoolStoreConfig, SHARED_BLOB_POOL_DIR_NAME,
        };

        let pool_path = data_dir.join(SHARED_BLOB_POOL_DIR_NAME);
        let open_existing = || -> Result<PoolStore> {
            if !pool_path.join("data.mdb").exists() {
                bail!(
                    "no storage pool exists at {}; add a member first",
                    pool_path.display()
                );
            }
            PoolStore::open(&pool_path, PoolStoreConfig::default()).map_err(Into::into)
        };
        let resolve_path = |path: PathBuf| {
            if path.is_absolute() {
                path
            } else {
                data_dir.join(path)
            }
        };
        let gib = 1024u64 * 1024 * 1024;
        let parse_exact_sha256 = |value: &str, label: &str| {
            if value.len() != 64
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                bail!("{label} must be exactly 64 lowercase hexadecimal characters");
            }
            from_hex(value).with_context(|| format!("decode {label}"))
        };

        match command {
            PoolCommands::Status => {
                let pool = open_existing()?;
                let members = pool.members_summary()?;
                println!("Storage pool: {}", pool_path.display());
                println!("Catalog LMDB map: {} bytes", pool.catalog_map_size_bytes());
                match pool.delete_protection_status()? {
                    Some(status) => {
                        println!("Delete protection: active");
                        println!("  lease: {}", hashtree_core::to_hex(&status.lease_id));
                        println!("  reason: {}", status.reason);
                        println!("  acquired: {}", status.acquired_at_unix_secs);
                        println!(
                            "  record SHA-256: {}",
                            hashtree_core::to_hex(&status.record_sha256)
                        );
                    }
                    None => println!("Delete protection: inactive"),
                }
                println!("Members: {}", members.len());
                for member in members {
                    println!("  {}", member.id);
                    println!("    state: {:?}", member.state);
                    println!("    path: {}", member.path.display());
                    println!(
                        "    usage: {} / {} bytes ({} blobs)",
                        member.logical_bytes, member.capacity_bytes, member.located_blobs
                    );
                    println!("    LMDB map: {} bytes", member.map_size_bytes);
                    if let Some(external) = member.external_blob_dir {
                        println!("    external path: {}", external.display());
                        println!(
                            "    external threshold: {} bytes, sync: {}, pack target: {:?}",
                            member.external_blob_min_bytes.unwrap_or(0),
                            member.external_blob_sync,
                            member.external_pack_target_bytes
                        );
                    }
                    println!(
                        "    concurrency: {} reads, {} writes per process",
                        member.max_read_concurrency, member.max_write_concurrency
                    );
                    println!(
                        "    temperature watermarks: {}% low / {}% high",
                        member.temperature_low_watermark_percent,
                        member.temperature_high_watermark_percent
                    );
                    println!("    available: {}", member.available);
                    if let Some(error) = member.last_error {
                        println!("    error: {error}");
                    }
                }
            }
            PoolCommands::ProtectDeletes { lease_id, reason } => {
                let pool = open_existing()?;
                let lease_id = parse_exact_sha256(&lease_id, "--lease-id")?;
                let change = pool.acquire_delete_protection(lease_id, &reason)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "schema": "hashtree-pool-delete-protection/v1",
                        "action": "acquire",
                        "changed": change.changed,
                        "leaseId": hashtree_core::to_hex(&change.status.lease_id),
                        "reason": change.status.reason,
                        "acquiredAtUnixSecs": change.status.acquired_at_unix_secs,
                        "recordSha256": hashtree_core::to_hex(&change.status.record_sha256),
                    }))?
                );
            }
            PoolCommands::ReleaseDeleteProtection {
                lease_id,
                record_sha256,
            } => {
                let pool = open_existing()?;
                let lease_id = parse_exact_sha256(&lease_id, "--lease-id")?;
                let record_sha256 = parse_exact_sha256(&record_sha256, "--record-sha256")?;
                let change = pool.release_delete_protection(lease_id, record_sha256)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "schema": "hashtree-pool-delete-protection/v1",
                        "action": "release",
                        "changed": change.changed,
                        "leaseId": hashtree_core::to_hex(&change.status.lease_id),
                        "reason": change.status.reason,
                        "acquiredAtUnixSecs": change.status.acquired_at_unix_secs,
                        "recordSha256": hashtree_core::to_hex(&change.status.record_sha256),
                    }))?
                );
            }
            PoolCommands::Add {
                path,
                capacity_gb,
                map_size_gb,
                external_dir,
                external_min_bytes,
                external_pack_mib,
                external_no_sync,
                max_reads,
                max_writes,
                temperature_high_percent,
                temperature_low_percent,
            } => {
                if capacity_gb == 0 || max_reads == 0 || max_writes == 0 {
                    bail!("capacity and concurrency limits must be non-zero");
                }
                let pool = PoolStore::open(&pool_path, PoolStoreConfig::default())?;
                let capacity_bytes = capacity_gb.saturating_mul(gib);
                let mut member = PoolMemberConfig::new(resolve_path(path), capacity_bytes)
                    .with_map_size_bytes(map_size_gb.unwrap_or(capacity_gb).saturating_mul(gib));
                member.max_read_concurrency = max_reads;
                member.max_write_concurrency = max_writes;
                member = member
                    .with_temperature_watermarks(temperature_low_percent, temperature_high_percent);
                if let Some(external_dir) = external_dir {
                    member = member.with_external_blobs(
                        resolve_path(external_dir),
                        external_min_bytes,
                        !external_no_sync,
                        external_pack_mib.map(|mib| mib.saturating_mul(1024 * 1024)),
                    );
                }
                let id = pool.add_member(member)?;
                println!("Added pool member {id}");
            }
            PoolCommands::Configure {
                id,
                capacity_gb,
                max_reads,
                max_writes,
                temperature_high_percent,
                temperature_low_percent,
            } => {
                let pool = open_existing()?;
                let id: PoolMemberId = id.parse()?;
                let member = pool.member(id)?;
                pool.update_member_limits(
                    id,
                    capacity_gb
                        .map(|value| value.saturating_mul(gib))
                        .unwrap_or(member.capacity_bytes),
                    max_reads.unwrap_or(member.max_read_concurrency),
                    max_writes.unwrap_or(member.max_write_concurrency),
                )?;
                if temperature_high_percent.is_some() || temperature_low_percent.is_some() {
                    pool.update_member_temperature_watermarks(
                        id,
                        temperature_low_percent.unwrap_or(member.temperature_low_watermark_percent),
                        temperature_high_percent
                            .unwrap_or(member.temperature_high_watermark_percent),
                    )?;
                }
                println!("Updated pool member {id}");
            }
            PoolCommands::Drain { id } => {
                let pool = open_existing()?;
                let id: PoolMemberId = id.parse()?;
                pool.begin_drain(id)?;
                println!("Pool member {id} is draining");
            }
            PoolCommands::Maintain {
                max_items,
                batch_items,
            } => {
                let pool = open_existing()?;
                let report = pool.maintain_with_batch_items(max_items, batch_items)?;
                println!(
                    "Examined {}, moved {} blobs / {} bytes, {} failures",
                    report.examined,
                    report.moved,
                    report.bytes_moved,
                    report.failed.len()
                );
                for failure in &report.failed {
                    eprintln!("  {failure}");
                }
                if !report.failed.is_empty() {
                    bail!("pool maintenance completed with failures");
                }
            }
            PoolCommands::BalanceTemperature {
                max_moves,
                max_bytes_gb,
                max_concurrency,
            } => {
                let mut config = PoolStoreConfig::default();
                if let Some(max_moves) = max_moves {
                    config.temperature.max_moves_per_cycle = max_moves;
                }
                if let Some(max_bytes_gb) = max_bytes_gb {
                    config.temperature.max_bytes_per_cycle = max_bytes_gb.saturating_mul(gib);
                }
                if let Some(max_concurrency) = max_concurrency {
                    config.temperature.max_concurrent_moves = max_concurrency;
                }
                let pool = PoolStore::open(&pool_path, config)?;
                let report = pool.balance_temperature()?;
                println!(
                    "Scanned {}, considered {} candidates, attempted {} / moved {} blobs and {} bytes (peak concurrency {}, resumed {}, throttled {}, lease {})",
                    report.scanned,
                    report.candidates,
                    report.attempted_moves,
                    report.moved,
                    report.bytes_moved,
                    report.peak_concurrent_moves,
                    report.resumed,
                    report.throttled,
                    report.lease_acquired
                );
                for failure in &report.failed {
                    eprintln!("  {failure}");
                }
                if !report.failed.is_empty() {
                    bail!("pool temperature balance completed with failures");
                }
            }
            #[cfg(feature = "ops")]
            PoolCommands::MigrateLmdb {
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
            } => {
                super::pool_migration_run::run_migrate_lmdb(
                    data_dir,
                    &pool_path,
                    super::pool_migration_run::MigrateLmdbArgs {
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
                    },
                )?;
            }
            #[cfg(feature = "ops")]
            PoolCommands::LaunchMigrateLmdbV3(_) => {
                bail!("Pool migration v3 controller must dispatch before configuration loading");
            }
            PoolCommands::Remove { id } => {
                let pool = open_existing()?;
                let id: PoolMemberId = id.parse()?;
                pool.remove_member(id)?;
                println!("Removed pool member {id}");
            }
            PoolCommands::ExportMirrorRecovery {
                out,
                catalog_path,
                members,
                member_paths,
            } => {
                let snapshot_members = members
                    .into_iter()
                    .map(|raw| raw.parse::<PoolMemberId>())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let mut member_path_overrides = std::collections::HashMap::new();
                for raw in member_paths {
                    let (id_str, path_str) = raw.split_once('=').ok_or_else(|| {
                        anyhow::anyhow!("--member-path must have format UUID=PATH, got {raw:?}")
                    })?;
                    let id: PoolMemberId = id_str.parse()?;
                    if path_str.is_empty() {
                        bail!("--member-path path for member {id} must not be empty");
                    }
                    if member_path_overrides
                        .insert(id, PathBuf::from(path_str))
                        .is_some()
                    {
                        bail!("duplicate --member-path override for member {id}");
                    }
                }
                let source_catalog = catalog_path.unwrap_or_else(|| pool_path.clone());
                let report = hashtree_lmdb::export_pool_mirror_recovery(
                    &source_catalog,
                    &out,
                    hashtree_lmdb::PoolMirrorRecoveryExportOptions {
                        snapshot_members,
                        member_path_overrides,
                    },
                )?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            PoolCommands::RebuildFromMirror {
                recovery_dir,
                catalog_path,
                member_paths,
                member_external_dirs,
                update_manifest_paths,
                verify_new_payloads,
                skip_validation,
            } => {
                let parse_member_override =
                    |raw: &str, flag: &str| -> Result<(PoolMemberId, PathBuf)> {
                        let (id_str, path_str) = raw.split_once('=').ok_or_else(|| {
                            anyhow::anyhow!("{flag} must have format UUID=PATH, got {raw:?}")
                        })?;
                        let id: PoolMemberId = id_str.parse()?;
                        if path_str.is_empty() {
                            bail!("{flag} path for member {id} must not be empty");
                        }
                        Ok((id, PathBuf::from(path_str)))
                    };
                let mut member_path_overrides = std::collections::HashMap::new();
                for raw in member_paths {
                    let (id, path) = parse_member_override(&raw, "--member-path")?;
                    if member_path_overrides.insert(id, path).is_some() {
                        bail!("duplicate --member-path override for member {id}");
                    }
                }
                let mut member_external_dir_overrides = std::collections::HashMap::new();
                for raw in member_external_dirs {
                    let (id, path) = parse_member_override(&raw, "--member-external-dir")?;
                    if member_external_dir_overrides.insert(id, path).is_some() {
                        bail!("duplicate --member-external-dir override for member {id}");
                    }
                }
                let target_catalog = catalog_path.unwrap_or_else(|| pool_path.clone());
                let report = hashtree_lmdb::rebuild_pool_from_mirror_recovery(
                    &recovery_dir,
                    &target_catalog,
                    hashtree_lmdb::PoolMirrorRebuildOptions {
                        catalog_map_size_bytes: None,
                        member_path_overrides,
                        member_external_dir_overrides,
                        update_manifest_paths,
                        verify_new_payloads,
                        validate_after_rebuild: !skip_validation,
                    },
                )?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        }
        Ok(())
    }

    #[cfg(not(feature = "lmdb"))]
    {
        let _ = (data_dir, command);
        bail!("LMDB support not enabled in this build");
    }
}
