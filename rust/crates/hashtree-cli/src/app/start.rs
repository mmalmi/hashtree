use anyhow::{Context, Result};
use hashtree_cli::config::{
    ensure_auth_cookie, ensure_keys, get_auth_cookie_path, parse_npub, pubkey_bytes,
};
use hashtree_cli::{
    Config, HashtreeServer, HashtreeStore, NostrToBech32, BACKGROUND_EVICTION_INTERVAL,
};
use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use super::args::StartMode;
use super::daemonize::spawn_daemon;
use super::run::web_ui_line;

pub(super) struct StartOptions {
    pub(super) cli_data_dir: Option<PathBuf>,
    pub(super) addr: Option<String>,
    pub(super) relays_override: Option<String>,
    pub(super) mode_override: Option<StartMode>,
    pub(super) daemon: bool,
    pub(super) log_file: Option<PathBuf>,
    pub(super) pid_file: Option<PathBuf>,
}

pub(super) async fn run(options: StartOptions) -> Result<()> {
    let StartOptions {
        cli_data_dir,
        addr,
        relays_override,
        mode_override,
        daemon,
        log_file,
        pid_file,
    } = options;
    if daemon && std::env::var_os("HTREE_DAEMONIZED").is_none() {
        spawn_daemon(
            addr.as_deref(),
            relays_override.as_deref(),
            mode_override.map(Into::into),
            cli_data_dir.clone(),
            log_file.as_ref(),
            pid_file.as_ref(),
        )?;
        return Ok(());
    }
    // Load or create config
    let mut config = Config::load()?;

    // Override relays if specified on command line
    if let Some(relays_str) = relays_override.as_deref() {
        config.nostr.relays = relays_str
            .split(',')
            .map(|s| s.trim().to_string())
            .collect();
        println!("Using relays from CLI: {:?}", config.nostr.relays);
    }
    if let Some(mode) = mode_override {
        config.server.mode = mode.into();
        println!("Using mode from CLI: {}", config.server.mode.as_str());
    }
    if let Some(addr) = addr.as_deref() {
        config.server.bind_address = addr.to_string();
        println!(
            "Using bind address from CLI: {}",
            config.server.bind_address
        );
    }
    let bind_address = config.server.bind_address.clone();

    // Use CLI data_dir if provided, otherwise use config's data_dir
    let data_dir = cli_data_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(&config.storage.data_dir));

    // Convert max_size_gb to bytes
    let max_size_bytes = config.storage.max_size_gb * 1024 * 1024 * 1024;
    let nostr_db_max_bytes = config
        .nostr
        .db_max_size_gb
        .saturating_mul(1024 * 1024 * 1024);
    let spambox_db_max_bytes = config
        .nostr
        .spambox_max_size_gb
        .saturating_mul(1024 * 1024 * 1024);
    let store = Arc::new(HashtreeStore::with_options(
        &data_dir,
        config.storage.s3.as_ref(),
        max_size_bytes,
    )?);

    // Ensure nsec exists (generate if needed)
    let (keys, was_generated) = ensure_keys()?;
    let pk_bytes = pubkey_bytes(&keys);
    let npub = keys
        .public_key()
        .to_bech32()
        .context("Failed to encode npub")?;

    // Convert allowed_npubs to hex pubkeys for blossom access control
    let mut allowed_pubkeys: HashSet<String> = HashSet::new();
    // Always allow own pubkey
    allowed_pubkeys.insert(hex::encode(pk_bytes));
    // Add configured allowed npubs
    for npub_str in &config.nostr.allowed_npubs {
        if let Ok(pk) = parse_npub(npub_str) {
            allowed_pubkeys.insert(hex::encode(pk));
        } else {
            tracing::warn!("Invalid npub in allowed_npubs: {}", npub_str);
        }
    }

    // Set social graph root (configured npub or own key)
    let social_graph_root_bytes = if let Some(ref root_npub) = config.nostr.socialgraph_root {
        parse_npub(root_npub).unwrap_or(pk_bytes)
    } else {
        pk_bytes
    };
    let nostr_relay_config = hashtree_cli::nostr_relay::NostrRelayConfig {
        spambox_db_max_bytes,
        ..Default::default()
    };
    let pool_audit_read_only = store.is_pool_audit_read_only();
    let graph_store;
    let social_graph_store;
    let social_graph;
    let fips_peer_ids;
    let nostr_relay;
    let crawler_spambox_backend;
    if pool_audit_read_only {
        tracing::warn!(
            "Pool audit-serving read-only mode: social graph and durable Nostr relay writers remain unopened"
        );
        graph_store = None;
        social_graph_store = None;
        social_graph = None;
        fips_peer_ids = Vec::new();
        nostr_relay = config.nostr.enabled.then(|| {
            Arc::new(hashtree_cli::nostr_relay::NostrRelay::new_read_only(
                data_dir.clone(),
                nostr_relay_config,
            ))
        });
        crawler_spambox_backend = None;
    } else {
        // Initialize the local social graph store.
        let opened_graph_store = hashtree_cli::socialgraph::open_social_graph_store_with_storage(
            &data_dir,
            store.store_arc(),
            Some(nostr_db_max_bytes),
        )
        .context("Failed to initialize social graph store")?;
        opened_graph_store.set_profile_index_overmute_threshold(config.nostr.overmute_threshold);
        hashtree_cli::socialgraph::set_social_graph_root(
            &opened_graph_store,
            &social_graph_root_bytes,
        );
        hashtree_cli::socialgraph::sync_local_list_files_force(
            opened_graph_store.as_ref(),
            &data_dir,
            &keys,
        )
        .context("Failed to sync local social graph lists")?;
        fips_peer_ids = hashtree_cli::fips_transport::fips_peer_ids_from_pubkeys(
            hashtree_cli::socialgraph::get_follows(opened_graph_store.as_ref(), &pk_bytes),
        );
        let opened_social_graph_store: Arc<dyn hashtree_cli::socialgraph::SocialGraphBackend> =
            opened_graph_store.clone();
        let opened_social_graph = Arc::new(
            hashtree_cli::socialgraph::SocialGraphAccessControl::new(
                Arc::clone(&opened_social_graph_store),
                config.nostr.max_write_distance,
                allowed_pubkeys.clone(),
            )
            .with_overmute_threshold(config.nostr.overmute_threshold),
        );
        nostr_relay = if config.nostr.enabled {
            let mut public_event_pubkeys = HashSet::new();
            public_event_pubkeys.insert(hex::encode(pk_bytes));
            Some(Arc::new(
                hashtree_cli::nostr_relay::NostrRelay::new(
                    Arc::clone(&opened_social_graph_store),
                    data_dir.clone(),
                    public_event_pubkeys,
                    Some(opened_social_graph.clone()),
                    nostr_relay_config,
                )
                .map(|relay| relay.with_historical_nostr_index(store.store_arc(), data_dir.clone()))
                .context("Failed to initialize Nostr relay")?,
            ))
        } else {
            None
        };
        let crawler_spambox = if config.nostr.enabled && spambox_db_max_bytes != 0 {
            let spam_dir = data_dir.join("socialgraph_spambox");
            match hashtree_cli::socialgraph::open_social_graph_store_at_path(
                &spam_dir,
                Some(spambox_db_max_bytes),
            ) {
                Ok(store) => Some(store),
                Err(err) => {
                    tracing::warn!("Failed to open social graph spambox for crawler: {}", err);
                    None
                }
            }
        } else {
            None
        };
        crawler_spambox_backend = crawler_spambox
            .map(|store| store as Arc<dyn hashtree_cli::socialgraph::SocialGraphBackend>);
        graph_store = Some(opened_graph_store);
        social_graph_store = Some(opened_social_graph_store);
        social_graph = Some(opened_social_graph);
    }

    // Keep client-visible Blossom endpoints available to the daemon,
    // except for its own listener, which would recurse on a miss.
    let upstream_blossom = config.blossom.upstream_read_servers(&bind_address);
    let blossom_replica_queue_bytes = hashtree_cli::server::bounded_upload_queue_bytes(
        config
            .blossom
            .replicate_queue_mb
            .saturating_mul(1024 * 1024),
    );
    let active_nostr_relays = config.nostr.active_relays();
    let active_nostr_relay_count = active_nostr_relays.len();
    let fips_handle = hashtree_cli::fips_transport::start_daemon_fips_transport(
        &config,
        &keys,
        Arc::clone(&store),
        fips_peer_ids,
    )
    .await?
    .map(Arc::new);
    let buckets = if pool_audit_read_only {
        None
    } else {
        let manager = Arc::new(hashtree_cli::storage_buckets::open_bucket_manager(
            &data_dir,
            &config.storage,
        )?);
        let _ = hashtree_cli::storage_buckets::run_bucket_expiry_sweep(
            manager.as_ref(),
            store.as_ref(),
        )?;
        Some(manager)
    };
    let paid_retrieval = match hashtree_cli::paid_retrieval::start_daemon_with_keys_and_buckets(
        &config,
        &data_dir,
        &bind_address,
        fips_handle.as_deref(),
        &store,
        Some(&keys),
        buckets.clone(),
    )
    .await
    {
        Ok(paid) => paid,
        Err(error) => {
            if let Some(handle) = &fips_handle {
                handle.shutdown().await;
            }
            return Err(error);
        }
    };
    let nostr_cache = hashtree_cli::fips_transport::new_daemon_nostr_cache(store.store_arc());
    let retained_nostr_cache = if pool_audit_read_only {
        None
    } else {
        Some(hashtree_cli::fips_transport::open_daemon_nostr_cache(
            &store,
        )?)
    };
    let nostr_provider = hashtree_cli::fips_transport::start_daemon_nostr_provider(
        &config,
        fips_handle.as_deref(),
        Some(Arc::clone(&nostr_cache)),
        retained_nostr_cache,
    )
    .await?;
    #[cfg(feature = "experimental-decentralized-pubsub")]
    let nostr_pubsub_handle = hashtree_cli::fips_transport::start_daemon_nostr_pubsub(
        &config,
        fips_handle.as_deref(),
        nostr_relay.clone(),
        nostr_cache,
    )
    .await?;

    // Set up server with allowed pubkeys for blossom write access
    let mut server = HashtreeServer::new(Arc::clone(&store), bind_address.clone())
        .with_server_mode(config.server.mode)
        .with_hash_get_enabled(config.server.mode.hash_get_enabled())
        .with_fetch_from_fips_peers(config.server.fetch_from_fips_peers)
        .with_allowed_pubkeys(allowed_pubkeys.clone())
        .with_max_upload_bytes((config.blossom.max_upload_mb as usize) * 1024 * 1024)
        .with_public_writes(config.server.public_writes)
        .with_public_plaintext_reads(config.server.public_plaintext_reads)
        .with_require_random_untrusted_ingest(config.blossom.require_random_untrusted_ingest)
        .with_optimistic_blossom_uploads(config.blossom.optimistic_uploads)
        .with_upstream_blossom(upstream_blossom)
        .with_blossom_upload_replicas(
            config.blossom.replicate_servers.clone(),
            blossom_replica_queue_bytes,
            keys.clone(),
        )
        .with_nostr_relay_urls(active_nostr_relays)
        .with_public_root_read_relays(&config.nostr.public_root_read_relays);

    let social_plaintext_bucket =
        if config.blossom.social_plaintext.enabled && !pool_audit_read_only {
            Some(Arc::new(
                hashtree_cli::social_plaintext_bucket::SocialPlaintextBucket::open_from_config(
                    &data_dir,
                    &config.blossom.social_plaintext,
                    social_graph.clone(),
                )
                .context("Failed to initialize social plaintext bucket")?,
            ))
        } else {
            None
        };

    // Add social graph to server when its durable stores are writable.
    if let Some(social_graph) = social_graph {
        server = server.with_social_graph(social_graph);
    }
    if let Some(ref sp_bucket) = social_plaintext_bucket {
        server = server.with_social_plaintext_bucket(Arc::clone(sp_bucket));
    }
    if let Some(social_graph_store) = social_graph_store.as_ref() {
        server = server.with_socialgraph_snapshot(
            Arc::clone(social_graph_store),
            social_graph_root_bytes,
            config.server.socialgraph_snapshot_public,
        );
    }
    if let Some(nostr_relay) = nostr_relay.clone() {
        server = server.with_nostr_relay(nostr_relay);
    }
    if let Some(provider) = &nostr_provider {
        server = server
            .with_nostr_provider(provider.clone())
            .with_nostr_event_transport(config.nostr.event_transport);
    }

    if let Some(ref fips_handle) = fips_handle {
        server = server
            .with_fips_endpoint(fips_handle.endpoint.clone())
            .with_fips_blob_resolver(fips_handle.blob_resolver.clone());
    }
    if let Some(paid) = &paid_retrieval {
        server = server.with_paid_retrieval(paid.clone());
    }
    let forwarding_enabled = config
        .paid_retrieval
        .provider
        .as_ref()
        .is_some_and(|p| p.forward)
        || config
            .paid_retrieval
            .credit
            .as_ref()
            .is_some_and(|c| c.forward);
    let torrent_seeder = if !pool_audit_read_only {
        match hashtree_cli::torrent_seeder::DaemonTorrentSeeder::open(
            &data_dir,
            &config.torrent_seeder,
            Arc::clone(&store),
            fips_handle.clone(),
            paid_retrieval.clone(),
            forwarding_enabled,
            config.paid_retrieval.paying_only(),
        ) {
            Ok(seeder) => {
                if seeder.should_run_background() {
                    seeder
                        .start_background(config.torrent_seeder.scan_interval_secs)
                        .await;
                }
                server = server.with_torrent_seeder(Arc::clone(&seeder));
                Some(seeder)
            }
            Err(err) => {
                tracing::warn!("Torrent seeder initialization skipped: {err}");
                None
            }
        }
    } else {
        None
    };
    let _ = &torrent_seeder;
    if let Some(buckets) = &buckets {
        server = server.with_buckets(Arc::clone(buckets));
        if let Some(offer) = config.storage.leases.clone() {
            let helper = hashtree_cli::cashu_helper::DurableCashuHelperClient::discover(&data_dir)
                .context("Storage lease sales require the htree-cashu wallet helper")?;
            let receiver: Arc<dyn hashtree_buckets::LeasePaymentReceiver> =
                Arc::new(hashtree_cli::cashu_helper::CashuLeaseReceiver::new(helper));
            server = server.with_lease_sales(Arc::new(offer), receiver);
        }
    }

    let background_services_controller = match (graph_store, social_graph_store.as_ref()) {
        (Some(graph_store), Some(social_graph_store)) => Some(Arc::new(
            hashtree_cli::daemon::EmbeddedBackgroundServicesController::new(
                keys.clone(),
                data_dir.clone(),
                Arc::clone(&store),
                graph_store,
                Arc::clone(social_graph_store),
                crawler_spambox_backend,
            ),
        )),
        _ => None,
    };

    // Print startup info
    println!("Starting hashtree daemon on {}", bind_address);
    println!("Data directory: {}", data_dir.display());
    if was_generated {
        println!("Identity: {} (new)", npub);
    } else {
        println!("Identity: {}", npub);
    }
    println!("Mode: {}", config.server.mode.as_str());
    println!(
        "Hash Get: {}",
        if config.server.mode.hash_get_enabled() {
            "enabled"
        } else {
            "disabled"
        }
    );
    if !config.nostr.allowed_npubs.is_empty() {
        println!(
            "Allowed writers: {} npubs",
            config.nostr.allowed_npubs.len()
        );
    }
    if config.server.public_writes {
        println!("Public writes: enabled");
    }
    if !config.server.public_plaintext_reads {
        println!("Public plaintext reads: allowlist only");
    }
    println!("Relays: {} configured", active_nostr_relay_count);
    if let Some(ref fips_handle) = fips_handle {
        println!(
            "FIPS: enabled (scope {}, endpoint {}, UDP {}, WebRTC {})",
            fips_handle.discovery_scope,
            fips_handle.endpoint_npub,
            if config.server.enable_fips_udp {
                "enabled"
            } else {
                "disabled"
            },
            if config.server.enable_fips_webrtc {
                "enabled"
            } else {
                "disabled"
            }
        );
    } else if config.server.enable_fips {
        println!("FIPS: disabled in this server mode");
    }
    #[cfg(feature = "experimental-decentralized-pubsub")]
    if nostr_pubsub_handle.is_some() {
        println!("Nostr decentralized pubsub: enabled (authenticated FIPS pubsub)");
    } else if config.nostr.decentralized_pubsub {
        println!("Nostr decentralized pubsub: disabled (requires local Nostr relay and FIPS)");
    }
    println!("Git remote: http://{}/git/<pubkey>/<repo>", bind_address);
    if pool_audit_read_only {
        println!("Social graph: read-only maintenance projection");
    } else {
        println!(
            "Social graph: enabled (social_graph_crawl_depth={}, max_write_distance={})",
            config.nostr.social_graph_crawl_depth, config.nostr.max_write_distance
        );
    }
    println!("Storage limit: {} GB", config.storage.max_size_gb);
    if let Some(ref sp_bucket) = social_plaintext_bucket {
        let sp_cfg = &config.blossom.social_plaintext;
        let source = sp_cfg
            .allowlist_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("local social graph");
        println!(
            "Social plaintext bucket: enabled (max={} GB, used={} B, soft_cap={} MB, hard_cap={} MB, source={})",
            sp_cfg.max_size_gb,
            sp_bucket.total_bytes(),
            sp_cfg.per_author_soft_cap_mb,
            sp_cfg.per_author_hard_cap_mb,
            source
        );
    }
    if !config.cashu.accepted_mints.is_empty() {
        println!(
            "Cashu accepted mints: {}",
            config.cashu.accepted_mints.len()
        );
        if let Some(default_mint) = &config.cashu.default_mint {
            println!("Cashu default mint: {}", default_mint);
        }
    }
    if config.sync.enabled {
        let mut sync_features = Vec::new();
        if config.sync.sync_own {
            sync_features.push("own trees");
        }
        if config.sync.sync_followed {
            sync_features.push("followed trees");
        }
        if sync_features.is_empty() {
            println!("Background sync: enabled");
        } else {
            println!("Background sync: enabled ({})", sync_features.join(", "));
        }
    }

    if config.server.enable_auth {
        let (username, password) = ensure_auth_cookie()?;
        println!();
        println!(
            "{}",
            web_ui_line(
                &bind_address,
                &username,
                &password,
                &get_auth_cookie_path(),
                std::io::stdout().is_terminal(),
            )
        );
        server = server.with_auth(username, password);
    } else {
        println!("Web UI: http://{}", bind_address);
        println!("Auth: disabled");
    }

    let background_shutdown = Arc::new(tokio::sync::Notify::new());
    let social_plaintext_handles =
        server.spawn_social_plaintext_background_tasks(Arc::clone(&background_shutdown));
    let listener = tokio::net::TcpListener::bind(&bind_address)
        .await
        .with_context(|| format!("Failed to bind daemon listener {}", bind_address))?;
    let server_handle = tokio::spawn(async move { server.run_with_listener(listener).await });

    if let Some(controller) = background_services_controller.as_ref() {
        controller
            .apply_config(&config)
            .await
            .context("Failed to start background services")?;
    }

    // Start background eviction task (runs every 5 minutes), except
    // while the Pool catalog and member files are being audited.
    let eviction_handle = if store.is_pool_audit_read_only() {
        tracing::warn!(
            "Pool audit-serving read-only mode: daemon background eviction remains stopped"
        );
        None
    } else {
        Some(hashtree_cli::eviction::spawn_background_eviction_task_full(
            Arc::clone(&store),
            buckets.clone(),
            social_plaintext_bucket.clone(),
            BACKGROUND_EVICTION_INTERVAL,
            "daemon",
            Arc::clone(&background_shutdown),
        ))
    };

    match server_handle.await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => return Err(err),
        Err(err) => anyhow::bail!("Daemon server task failed: {}", err),
    }

    // Shutdown social graph crawler and background maintenance tasks.
    background_shutdown.notify_waiters();
    for handle in social_plaintext_handles {
        handle.abort();
    }
    if let Some(eviction_handle) = eviction_handle {
        eviction_handle.abort();
    }

    #[cfg(feature = "experimental-decentralized-pubsub")]
    if let Some(ref handle) = nostr_pubsub_handle {
        handle.shutdown().await;
    }

    // The paid service runs on the FIPS endpoint: stop it first.
    if let Some(paid) = &paid_retrieval {
        paid.shutdown().await;
    }

    if let Some(ref fips_handle) = fips_handle {
        fips_handle.shutdown().await;
    }

    // Replay workers must stop before the provider drains owned cache
    // reads, including reads whose requesting worker was canceled.
    if let Some(provider) = &nostr_provider {
        provider.shutdown().await;
    }

    if let Some(controller) = background_services_controller {
        controller.shutdown().await;
    }
    Ok(())
}
