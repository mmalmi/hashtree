use anyhow::{Context, Result};
use hashtree_cli::config::ensure_keys;
use hashtree_cli::{Config, HashtreeStore};
use hashtree_core::{nhash_decode, Cid};
use std::path::PathBuf;

use super::args::{CacheCommands, GrantCommands, LeaseCommands, StorageCommands};
use super::pool_cmd::run_pool_command;
use super::storage_stats::print_storage_inventory;
use super::util::{chrono_humanize_timestamp, format_bytes};

pub(super) async fn run(cli_data_dir: Option<PathBuf>, command: StorageCommands) -> Result<()> {
    #[cfg(feature = "ops")]
    let command = {
        use super::args::PoolCommands;
        // The migration launcher is an inert rendezvous until its
        // invocation-bound request has been durably acknowledged. In
        // particular, do not call Config::load here: it creates a default
        // config file when one is absent. A controlled migration must
        // therefore name its data directory explicitly and dispatch
        // before any config read/create path.
        match command {
            StorageCommands::Pool {
                command: PoolCommands::LaunchMigrateLmdbV3(arguments),
            } => {
                super::pool_migration_run::run_launch_migrate_lmdb_v3(*arguments)?;
                return Ok(());
            }
            StorageCommands::Pool {
                command: command @ PoolCommands::MigrateLmdb { .. },
            } => {
                let data_dir = cli_data_dir.clone().context(
                    "controlled Pool migration requires an explicit --data-dir before storage pool migrate-lmdb",
                )?;
                if !data_dir.is_absolute() {
                    anyhow::bail!("controlled Pool migration --data-dir must be absolute");
                }
                run_pool_command(&data_dir, command)?;
                return Ok(());
            }
            command => command,
        }
    };
    // Load config
    let config = Config::load()?;

    // Use CLI data_dir if provided, otherwise use config's data_dir
    let data_dir = cli_data_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(&config.storage.data_dir));

    match command {
        StorageCommands::TrimLmdb { env_dir, max_gb } => {
            #[cfg(feature = "lmdb")]
            {
                use hashtree_core::store::Store;
                use hashtree_lmdb::LmdbBlobStore;

                let env_dir = if env_dir.is_absolute() {
                    env_dir
                } else {
                    data_dir.join(env_dir)
                };
                let max_bytes = max_gb.saturating_mul(1024 * 1024 * 1024);
                let file_bytes_before = std::fs::metadata(env_dir.join("data.mdb"))
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                let blob_store = LmdbBlobStore::with_max_bytes_and_external_blob_options(
                    &env_dir,
                    max_bytes,
                    |store_path| Some(hashtree_lmdb::configured_external_blob_options(store_path)),
                )?;
                let freed = blob_store.evict_if_needed().await?;
                let stats = blob_store.stats()?;

                println!("Trimmed {}", env_dir.display());
                println!(
                    "  File bytes before: {} ({:.2} GB)",
                    file_bytes_before,
                    file_bytes_before as f64 / 1024.0 / 1024.0 / 1024.0
                );
                println!(
                    "  Logical bytes after: {} ({:.2} GB)",
                    stats.total_bytes,
                    stats.total_bytes as f64 / 1024.0 / 1024.0 / 1024.0
                );
                println!(
                    "  Logical limit: {} ({:.2} GB)",
                    max_bytes,
                    max_bytes as f64 / 1024.0 / 1024.0 / 1024.0
                );
                println!(
                    "  Additional bytes freed on explicit pass: {} ({:.2} GB)",
                    freed,
                    freed as f64 / 1024.0 / 1024.0 / 1024.0
                );
                println!("  Blobs remaining: {}", stats.count);
            }
            #[cfg(not(feature = "lmdb"))]
            {
                let _ = (env_dir, max_gb);
                anyhow::bail!("LMDB support not enabled in this build");
            }
        }
        StorageCommands::Stats => {
            let max_size_bytes = config.storage.max_size_gb * 1024 * 1024 * 1024;
            let store =
                HashtreeStore::with_options(&data_dir, config.storage.s3.as_ref(), max_size_bytes)?;
            let stats = store.get_storage_stats()?;
            let tracked = store.tracked_size()?;
            let trees = store.list_indexed_trees()?;

            println!("Storage Statistics:");
            println!(
                "  Max size:     {} GiB ({} bytes)",
                config.storage.max_size_gb, stats.quota_limit_bytes
            );
            println!("  Total size:   {}", format_bytes(stats.total_bytes));
            println!(
                "  Writable quota used: {}",
                format_bytes(stats.quota_used_bytes)
            );
            println!(
                "  Tracked:      {} ({:.2} GB)",
                tracked,
                tracked as f64 / 1024.0 / 1024.0 / 1024.0
            );
            println!("  Stored objects: {}", stats.total_dags);
            println!("  Pinned items: {}", stats.pinned_dags);
            println!("  Indexed trees: {}", trees.len());
            print_storage_inventory(&store, &data_dir)?;

            println!();
            if stats.quota_limit_bytes > 0 {
                let utilization =
                    stats.quota_used_bytes as f64 / stats.quota_limit_bytes as f64 * 100.0;
                println!("Utilization: {:.1}%", utilization);
            } else {
                println!("Utilization: N/A (zero-byte limit)");
            }
        }
        StorageCommands::Trees => {
            use hashtree_core::to_hex;
            let max_size_bytes = config.storage.max_size_gb * 1024 * 1024 * 1024;
            let store =
                HashtreeStore::with_options(&data_dir, config.storage.s3.as_ref(), max_size_bytes)?;
            let trees = store.list_indexed_trees()?;

            if trees.is_empty() {
                println!("No indexed trees");
            } else {
                println!("Indexed trees ({}):", trees.len());
                for (root_hash, meta) in trees {
                    let root_hex = to_hex(&root_hash);
                    let priority_str = match meta.priority {
                        255 => "own",
                        128 => "followed",
                        _ => "other",
                    };
                    let name = meta.name.as_deref().unwrap_or("<unnamed>");
                    let synced = chrono_humanize_timestamp(meta.synced_at);
                    println!(
                        "  {}... {} ({}) - {} - {} - synced {}",
                        &root_hex[..12],
                        name,
                        priority_str,
                        &meta.owner[..12.min(meta.owner.len())],
                        format_bytes(meta.total_size),
                        synced
                    );
                }
            }
        }
        StorageCommands::Evict => {
            use hashtree_core::store::Store;
            let max_size_bytes = config.storage.max_size_gb * 1024 * 1024 * 1024;
            let store =
                HashtreeStore::with_options(&data_dir, config.storage.s3.as_ref(), max_size_bytes)?;
            println!("Running eviction...");
            let mut freed = store.evict_if_needed()?;
            let git_root_blobs = data_dir.join("git-root-events").join("blobs");
            if git_root_blobs.is_dir() {
                let root_cache = hashtree_fs::FsBlobStore::with_max_bytes(
                    &git_root_blobs,
                    git_remote_htree::GIT_ROOT_EVENT_CACHE_MAX_BYTES,
                )?;
                let git_root_freed = root_cache.evict_if_needed().await?;
                freed = freed.saturating_add(git_root_freed);
            }
            if freed > 0 {
                println!(
                    "Evicted {} bytes ({:.2} MB)",
                    freed,
                    freed as f64 / 1024.0 / 1024.0
                );
            } else {
                println!("No eviction needed (storage under limit)");
            }
        }
        StorageCommands::Compact {
            env_dirs,
            scratch_dir,
            keep_backup,
        } => {
            let results = hashtree_cli::storage::compact_lmdb_environments_under(
                &data_dir,
                &env_dirs,
                scratch_dir.as_deref(),
                keep_backup,
            )?;
            if results.is_empty() {
                println!("No LMDB environments found under {}", data_dir.display());
            } else {
                for result in &results {
                    let saved_bytes = result.before_bytes.saturating_sub(result.after_bytes);
                    println!(
                        "{}: {} -> {} bytes (saved {} / {:.2} GB)",
                        result.env_dir.display(),
                        result.before_bytes,
                        result.after_bytes,
                        saved_bytes,
                        saved_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
                    );
                    if let Some(backup_path) = &result.backup_path {
                        println!("  recovery backup: {}", backup_path.display());
                    }
                }
            }
        }
        StorageCommands::RetainNostrRoot { state_file, apply } => {
            let state_bytes = std::fs::read(&state_file)
                .with_context(|| format!("read durable crawl state {}", state_file.display()))?;
            let state: serde_json::Value = serde_json::from_slice(&state_bytes)
                .with_context(|| format!("parse durable crawl state {}", state_file.display()))?;
            let root_text = state
                .get("root")
                .and_then(serde_json::Value::as_str)
                .filter(|root| !root.is_empty())
                .with_context(|| {
                    format!("durable crawl state {} has no root", state_file.display())
                })?;
            let root = if root_text.starts_with("nhash1") {
                let decoded = nhash_decode(root_text).context("decode durable root nhash")?;
                Cid {
                    hash: decoded.hash,
                    key: decoded.decrypt_key,
                }
            } else {
                Cid::parse(root_text).context("parse durable root CID")?
            };
            // This closed-writer reachability operation must not invoke
            // quota eviction while opening an intentionally large index.
            let store = HashtreeStore::with_options(&data_dir, config.storage.s3.as_ref(), 0)?;
            if !apply {
                println!("Dry run; pass --apply to delete unreachable blobs.");
            }
            let report = store.retain_nostr_root(&root, apply)?;
            println!("Retained Nostr root from {}", state_file.display());
            println!("  Stored hashes: {}", report.total_hashes);
            println!("  Reachable hashes: {}", report.reachable_hashes);
            println!("  Explicitly pinned hashes: {}", report.pinned_hashes);
            println!("  Unreachable hashes: {}", report.candidate_hashes);
            println!("  Deleted hashes: {}", report.deleted_hashes);
            println!(
                "  Logical bytes: {} -> {}",
                report.logical_bytes_before, report.logical_bytes_after
            );
        }
        StorageCommands::Verify { delete, r2 } => {
            let max_size_bytes = config.storage.max_size_gb * 1024 * 1024 * 1024;
            let store =
                HashtreeStore::with_options(&data_dir, config.storage.s3.as_ref(), max_size_bytes)?;
            println!("Verifying blob integrity...");
            if !delete {
                println!("(dry-run mode - use --delete to actually remove corrupted entries)");
            }
            println!();

            // Verify LMDB
            let lmdb_result = store.verify_lmdb_integrity(delete)?;
            println!("LMDB verification:");
            println!("  Total blobs:     {}", lmdb_result.total);
            println!("  Valid:           {}", lmdb_result.valid);
            println!("  Corrupted:       {}", lmdb_result.corrupted);
            if delete {
                println!("  Deleted:         {}", lmdb_result.deleted);
            }
            println!();

            // Verify R2 if requested
            if r2 {
                println!("Verifying R2 storage (this may take a while)...");
                match store.verify_r2_integrity(delete).await {
                    Ok(r2_result) => {
                        println!("R2 verification:");
                        println!("  Total objects:   {}", r2_result.total);
                        println!("  Valid:           {}", r2_result.valid);
                        println!("  Corrupted:       {}", r2_result.corrupted);
                        if delete {
                            println!("  Deleted:         {}", r2_result.deleted);
                        }
                    }
                    Err(e) => {
                        println!("R2 verification failed: {}", e);
                    }
                }
            }

            let total_corrupted = lmdb_result.corrupted;
            if total_corrupted > 0 {
                println!();
                if delete {
                    println!(
                        "Cleanup complete. Removed {} corrupted entries.",
                        total_corrupted
                    );
                } else {
                    println!(
                        "Found {} corrupted entries. Run with --delete to remove them.",
                        total_corrupted
                    );
                }
            } else {
                println!("All blobs verified successfully!");
            }
        }
        StorageCommands::ImportR2 {
            concurrency,
            check_only,
            resume,
            fast_list,
            stream_merge,
            keys,
            keys_file,
            start_after,
            scan_prefix,
            state_file,
            max_objects,
            progress_every,
            scan_delay_ms,
        } => {
            let max_size_bytes = config.storage.max_size_gb * 1024 * 1024 * 1024;
            let store =
                HashtreeStore::with_options(&data_dir, config.storage.s3.as_ref(), max_size_bytes)?;
            #[cfg(feature = "s3")]
            {
                let result = store
                    .import_r2_to_local(hashtree_cli::storage::R2ImportOptions {
                        concurrency,
                        check_only,
                        resume,
                        fast_list,
                        stream_merge,
                        keys,
                        keys_file,
                        start_after,
                        scan_prefix,
                        state_file,
                        max_objects,
                        progress_every,
                        scan_delay_ms,
                    })
                    .await?;
                println!(
                    "R2 import complete: {} listed, {} skipped, {} missing, {} imported, {} corrupted, {} failed, {:.2} GB imported",
                    result.listed,
                    result.skipped,
                    result.missing,
                    result.imported,
                    result.corrupted,
                    result.failed,
                    result.bytes_imported as f64 / 1024.0 / 1024.0 / 1024.0,
                );
            }
            #[cfg(not(feature = "s3"))]
            {
                let _ = (
                    concurrency,
                    check_only,
                    resume,
                    fast_list,
                    stream_merge,
                    keys,
                    keys_file,
                    start_after,
                    scan_prefix,
                    state_file,
                    max_objects,
                    progress_every,
                    scan_delay_ms,
                    store,
                );
                anyhow::bail!("R2 import requires building htree with the s3 feature");
            }
        }
        StorageCommands::Pool { command } => {
            run_pool_command(&data_dir, command)?;
        }
        StorageCommands::Cache { command } => match command {
            CacheCommands::WarmTree {
                root,
                state_file,
                cache_dir,
                cache_gib,
                max_depth,
                wave_size,
                max_item_kib,
            } => {
                super::cache_warm::run_warm_tree(
                    &data_dir,
                    super::cache_warm::WarmTreeOptions {
                        root,
                        state_file,
                        cache_dir,
                        cache_gib,
                        max_depth,
                        wave_size,
                        max_item_kib,
                    },
                )
                .await?;
            }
        },
        StorageCommands::Buckets { json } => {
            let buckets =
                hashtree_cli::storage_buckets::open_bucket_manager(&data_dir, &config.storage)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &hashtree_cli::storage_buckets::buckets_status_json(&buckets)
                    )?
                );
            } else {
                println!("Physical stores:");
                for store in buckets.list_stores() {
                    let avail = store
                        .available_sellable_bytes
                        .map(format_bytes)
                        .unwrap_or_else(|| "unbounded".to_string());
                    println!(
                        "  - {}  cap={}  allocated={}  quoted={}  available={}",
                        store.store_id,
                        if store.capacity_bytes == 0 {
                            "unbounded".to_string()
                        } else {
                            format_bytes(store.capacity_bytes)
                        },
                        format_bytes(store.allocated_grant_bytes),
                        format_bytes(store.quoted_reserved_bytes),
                        avail,
                    );
                }
                println!("Buckets:");
                for bucket in buckets.list_buckets() {
                    println!(
                        "  - {}  store={}  role={:?}  audience={:?}  encrypted={}  used={}  allocated={}  active_grants={}",
                        bucket.name,
                        bucket.store_id,
                        bucket.role,
                        bucket.read_audience,
                        bucket.require_encrypted,
                        format_bytes(bucket.logical_used_bytes),
                        format_bytes(bucket.allocated_quota_bytes),
                        bucket.active_grants,
                    );
                }
            }
        }
        StorageCommands::Grant { command } => {
            let buckets =
                hashtree_cli::storage_buckets::open_bucket_manager(&data_dir, &config.storage)?;
            match command {
                GrantCommands::Issue {
                    npub,
                    quota_bytes,
                    bucket,
                    grant_id,
                    term_secs,
                    grace_secs,
                    note,
                } => {
                    let owner = hashtree_cli::storage_buckets::parse_pubkey_32(&npub)?;
                    let now = buckets.now_unix_secs();
                    let expires_at = term_secs.map(|secs| now.saturating_add(secs));
                    let terms = hashtree_buckets::RestoreTerms {
                        grace_secs,
                        ..hashtree_buckets::RestoreTerms::default()
                    };
                    let grant = buckets.issue_operator_grant(
                        grant_id,
                        &bucket,
                        owner,
                        quota_bytes,
                        expires_at,
                        terms,
                        note,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&grant)?);
                }
                GrantCommands::List { npub, json } => {
                    let owner = npub
                        .as_deref()
                        .map(hashtree_cli::storage_buckets::parse_pubkey_32)
                        .transpose()?;
                    let grants = buckets.list_grants(owner);
                    if json {
                        println!("{}", serde_json::to_string_pretty(&grants)?);
                    } else if grants.is_empty() {
                        println!("No storage grants.");
                    } else {
                        for grant in grants {
                            println!(
                                "{}  bucket={}  owner={}  state={:?}  used={}/{}  claims={}  expires={:?}",
                                grant.grant_id,
                                grant.bucket,
                                &grant.owner_pubkey[..16],
                                grant.state,
                                format_bytes(grant.used_bytes),
                                format_bytes(grant.quota_bytes),
                                grant.claim_count,
                                grant.expires_at,
                            );
                        }
                    }
                }
                GrantCommands::Revoke { grant_id } => {
                    let grant = buckets.revoke_grant(&grant_id)?;
                    println!("Revoked grant {}", grant.grant_id);
                }
                GrantCommands::Sweep => {
                    let max_size_bytes = config.storage.max_size_gb * 1024 * 1024 * 1024;
                    let store = HashtreeStore::with_options(
                        &data_dir,
                        config.storage.s3.as_ref(),
                        max_size_bytes,
                    )?;
                    let report =
                        hashtree_cli::storage_buckets::run_bucket_expiry_sweep(&buckets, &store)?;
                    println!(
                        "Swept {} expired grant(s), released {} owner claim(s), {} unclaimed hash(es)",
                        report.expired_grant_ids.len(),
                        report.released_owner_hashes.len(),
                        report.unclaimed_hashes.len(),
                    );
                }
            }
        }
        StorageCommands::Lease { command } => {
            let lease_client =
                hashtree_cli::storage_lease_client::StorageLeaseClient::new(&data_dir);
            match command {
                LeaseCommands::Terms { server, json } => {
                    let terms = lease_client.fetch_terms(&server).await?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&terms)?);
                    } else {
                        println!("Provider: {}", terms.provider_id);
                        println!("Accepted mints: {}", terms.accepted_mints.join(", "));
                        println!("Quote TTL: {}s", terms.quote_ttl_secs);
                        for plan in &terms.plans {
                            println!(
                                "  {} ({}) bucket={} quota={}B term={}s price={} sat grace={}s avail={}B",
                                plan.plan_id,
                                plan.label,
                                plan.bucket,
                                plan.quota_bytes,
                                plan.term_secs,
                                plan.price_sat,
                                plan.restore_terms.grace_secs,
                                plan.available_bytes,
                            );
                        }
                    }
                }
                LeaseCommands::Buy {
                    server,
                    plan,
                    mint,
                    max_fee_sat,
                    purchase_id,
                } => {
                    let (keys, _) = ensure_keys()?;
                    let cashu =
                        hashtree_cli::cashu_helper::DurableCashuHelperClient::discover(&data_dir)?;
                    let receipt = lease_client
                        .buy_or_renew(
                            &server,
                            &keys,
                            &cashu,
                            &plan,
                            None,
                            mint.as_deref(),
                            max_fee_sat,
                            purchase_id,
                        )
                        .await?;
                    println!("{}", serde_json::to_string_pretty(&receipt)?);
                }
                LeaseCommands::Renew {
                    server,
                    grant_id,
                    plan,
                    mint,
                    max_fee_sat,
                    purchase_id,
                } => {
                    let (keys, _) = ensure_keys()?;
                    let cashu =
                        hashtree_cli::cashu_helper::DurableCashuHelperClient::discover(&data_dir)?;
                    let receipt = lease_client
                        .buy_or_renew(
                            &server,
                            &keys,
                            &cashu,
                            &plan,
                            Some(grant_id),
                            mint.as_deref(),
                            max_fee_sat,
                            purchase_id,
                        )
                        .await?;
                    println!("{}", serde_json::to_string_pretty(&receipt)?);
                }
                LeaseCommands::Status { server, json } => {
                    let local =
                        hashtree_cli::storage_lease_client::load_local_purchases(&data_dir)?;
                    let remote = if let Some(ref srv) = server {
                        let (keys, _) = ensure_keys()?;
                        Some(lease_client.fetch_grants(srv, &keys).await?)
                    } else {
                        None
                    };
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "local_purchases": local.values().collect::<Vec<_>>(),
                                "remote_grants": remote,
                            }))?
                        );
                    } else {
                        println!("Local lease purchases: {}", local.len());
                        for rec in local.values() {
                            println!(
                                "  {} plan={} status={:?} price={} sat grant={:?} expires={:?}",
                                rec.purchase_id,
                                rec.plan_id,
                                rec.status,
                                rec.price_sat,
                                rec.grant_id,
                                rec.expires_at,
                            );
                        }
                        if let Some(grants) = remote {
                            println!("Remote grants: {}", grants.len());
                            for g in grants {
                                println!(
                                    "  {} bucket={} state={:?} used={}/{}B expires={:?} grace_until={:?}",
                                    g.grant_id,
                                    g.bucket,
                                    g.state,
                                    g.used_bytes,
                                    g.quota_bytes,
                                    g.expires_at,
                                    g.grace_until,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
