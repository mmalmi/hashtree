use super::add::{
    build_drive_iris_to_url_for_add_route, build_drive_iris_to_url_for_published_ref,
    build_drive_iris_to_url_for_published_target, build_sites_iris_to_url_for_add_route,
    build_sites_iris_to_url_for_published_ref, detect_site_entry_for_path, render_add_output,
    PublishedAddSummary,
};
use super::args::{BlossomCommands, CacheCommands};
use super::blossom::select_publish_server_inputs;
use super::daemonize::{
    build_daemon_args, format_daemon_status, parse_pid, read_pid_file, write_pid_file,
};
#[cfg(unix)]
use super::daemonize::{
    daemon_state_file_path, read_daemon_launch_state, write_daemon_launch_state, DaemonLaunchState,
};
use super::deferred_subcommand::DeferredSubcommand;
use super::lists::{
    build_mute_list_event, load_mute_entries, update_hex_list_file,
    update_mute_list_file_with_status, MuteEntry, MuteUpdate,
};
#[cfg(all(feature = "ops", unix))]
use super::pool_migration_run::write_pool_migration_cursor;
use super::resolve::{
    parse_published_target, resolve_cid_input, resolve_cid_input_with_opts, ResolveOptions,
    ResolvedCid,
};
#[cfg(feature = "fuse")]
use super::run::{
    find_existing_active_mount, is_stale_mount_io_error, should_warn_for_temporary_mountpoint,
};
use super::run::{
    format_cid_for_display, pin_input_target, resolve_cat_target_cid, resolve_info_target,
    resolve_load_target_cid, root_daemon_override_enabled, runtime_tier_for_command,
    should_spawn_background_update, stored_published_pin_hash, web_ui_line, RuntimeTier,
};
use super::storage_stats::{
    classify_storage_bucket, render_storage_inventory, AuthorSummary, PinnedDetail, StorageBucket,
    StorageBucketSummary, StorageInventory, TreeDetail,
};
use super::util::format_bytes;
use crate::app::args::{
    CashuCommands, CashuMintCommands, MirrorCommands, NostrIndexCommands, ReleaseCommands,
    SocialGraphCommands, SocialGraphIndexArgs, StorageCommands,
};
use crate::app::args::{Cli, Commands, PoolCommands};
#[cfg(feature = "fuse")]
use crate::app::mount_registry::ActiveMount;
use clap::{CommandFactory, Parser};
use hashtree_cli::config::ServerMode;
use hashtree_cli::{FetchConfig, Fetcher, HashtreeStore, NostrToBech32};
use hashtree_core::{nhash_decode, Cid};
use hashtree_updater::UpdateRef;
use nostr::{Keys, Kind};
#[cfg(feature = "fuse")]
use std::io;
use std::path::PathBuf;

fn args_to_strings(args: Vec<std::ffi::OsString>) -> Vec<String> {
    args.into_iter()
        .map(|arg| arg.to_string_lossy().to_string())
        .collect()
}

#[test]
fn ops_workflows_are_strictly_feature_gated() {
    use clap::Subcommand;

    let pool = PoolCommands::augment_subcommands(clap::Command::new("pool"));
    for sub in ["migrate-lmdb", "launch-migrate-lmdb-v3"] {
        assert_eq!(
            pool.find_subcommand(sub).is_some(),
            cfg!(feature = "ops"),
            "storage pool {sub} should be gated behind --features ops"
        );
    }
    let nostr_index = NostrIndexCommands::augment_subcommands(clap::Command::new("nostr-index"));
    for sub in [
        "audit-bulk-projection",
        "repair-bulk-projection-profiles",
        "repair-bulk-projection-event-blobs",
        "prepare-bulk-tranche",
        "append-bulk-tranche",
        "freeze-bulk-tranche",
        "build-bulk-tranche",
    ] {
        assert_eq!(
            nostr_index.find_subcommand(sub).is_some(),
            cfg!(feature = "ops"),
            "nostr-index {sub} should be gated behind --features ops"
        );
    }
    let socialgraph = SocialGraphCommands::augment_subcommands(clap::Command::new("socialgraph"));
    for sub in ["sync-post-search", "prune-post-search"] {
        assert_eq!(
            socialgraph.find_subcommand(sub).is_some(),
            cfg!(feature = "ops"),
            "socialgraph {sub} should be gated behind --features ops"
        );
    }
}

#[test]
fn runtime_tier_avoids_multithread_pool_for_sync_and_lightweight_commands() {
    let tier =
        |argv: &[&str]| runtime_tier_for_command(&Cli::try_parse_from(argv).unwrap().command);

    for sync_argv in [
        &["htree", "user"][..],
        &["htree", "user", "list", "--json"][..],
        &["htree", "add", "--only-hash", "file.bin"][..],
        &["htree", "stop"][..],
        &["htree", "pins"][..],
        &["htree", "gc"][..],
        &["htree", "mounts"][..],
    ] {
        assert_eq!(
            tier(sync_argv),
            RuntimeTier::Sync,
            "expected Sync for {sync_argv:?}"
        );
    }

    for ct_argv in [
        &["htree", "user", "signer-socket"][..],
        &["htree", "status"][..],
        &["htree", "peer"][..],
    ] {
        assert_eq!(
            tier(ct_argv),
            RuntimeTier::CurrentThread,
            "expected CurrentThread for {ct_argv:?}"
        );
    }

    assert_eq!(
        tier(&["htree", "start"]),
        RuntimeTier::MultiThread {
            max_default_workers: None
        }
    );
    assert_eq!(
        tier(&["htree", "pr", "list"]),
        RuntimeTier::MultiThread {
            max_default_workers: Some(4)
        }
    );
}

#[test]
fn torrent_command_is_strictly_feature_gated() {
    // Pure-Rust nvpn-exit + BitTorrent commands ship in default `htree`;
    // only the C++ libtorrent `seed` subcommand remains gated behind `--features bittorrent`.
    let cmd = Cli::command();
    let torrent = cmd
        .find_subcommand("torrent")
        .expect("torrent subcommand should be available by default");
    for sub in [
        "exits", "reclaim", "inspect", "export", "get", "import", "share",
    ] {
        assert!(
            torrent.find_subcommand(sub).is_some(),
            "missing default torrent subcommand: {sub}"
        );
    }
    assert_eq!(
        torrent.find_subcommand("seed").is_some(),
        cfg!(feature = "bittorrent")
    );
}

#[test]
fn torrent_nvpn_and_paid_share_cli_args_parse_cleanly() {
    use super::torrent_args::TorrentCommand;

    let cli = Cli::try_parse_from([
        "htree",
        "torrent",
        "import",
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        "--via-nvpn",
        "--exits",
        "2",
        "--exit-capacity-sat",
        "8",
        "--share-paid",
        "--paying-only",
        "--share-mint",
        "https://mint.example",
    ])
    .unwrap();
    assert!(!should_spawn_background_update(&cli));
    let Commands::Torrent {
        command:
            TorrentCommand::Import {
                file,
                nvpn,
                share_paid,
                share,
                ..
            },
    } = cli.command
    else {
        panic!("expected torrent import");
    };
    assert!(file.is_none());
    assert!(nvpn.enabled());
    assert_eq!(nvpn.exits, Some(2));
    assert_eq!(nvpn.exit_capacity_sat, Some(8));
    assert!(share_paid);
    assert!(share.paying_only);
    assert_eq!(share.share_mint, vec!["https://mint.example"]);

    let share_cli = Cli::try_parse_from([
        "htree",
        "torrent",
        "share",
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        "--via-nvpn",
        "--publish",
        "my-release",
    ])
    .unwrap();
    assert!(matches!(
        share_cli.command,
        Commands::Torrent {
            command: TorrentCommand::Share {
                publish: Some(_),
                ..
            }
        }
    ));

    let paid_serve = Cli::try_parse_from([
        "htree",
        "paid",
        "serve",
        "--paying-only",
        "--mint",
        "https://mint.example",
        "--price-msat",
        "1",
        "--price-per-bytes",
        "100000",
    ])
    .unwrap();
    assert!(matches!(
        paid_serve.command,
        Commands::Paid {
            command: super::args::PaidCommands::Serve {
                paying_only: true,
                ..
            }
        }
    ));
}

#[cfg(feature = "bittorrent")]
#[test]
fn torrent_cli_requires_explicit_discovery_and_plaintext_export() {
    use super::torrent_args::TorrentCommand;
    let cli = Cli::try_parse_from(["htree", "torrent", "seed", "abc", "--name", "public"]).unwrap();
    assert!(!should_spawn_background_update(&cli));
    let Commands::Torrent {
        command: TorrentCommand::Seed {
            snapshot, network, ..
        },
    } = cli.command
    else {
        panic!("expected torrent seed");
    };
    assert!(!snapshot.allow_plaintext);
    assert!(!network.dht);
    assert!(!network.trackers);
    assert!(network.peer.is_empty());
    assert!(Cli::try_parse_from([
        "htree",
        "torrent",
        "get",
        "data.torrent",
        "0",
        "--bootstrap",
        "127.0.0.1:1234"
    ])
    .is_err());
}

#[cfg(feature = "bittorrent")]
#[test]
fn torrent_paid_cli_args_are_opt_in_and_validated() {
    use super::torrent_args::TorrentCommand;
    // Free defaults leave paid flags off.
    let cli = Cli::try_parse_from(["htree", "torrent", "get", "data.torrent", "0"]).unwrap();
    let Commands::Torrent {
        command: TorrentCommand::Get { paid, .. },
    } = cli.command
    else {
        panic!("expected torrent get");
    };
    assert!(!paid.pay);
    assert!(!paid.prefer_v2_blocks);

    // Secondary paid flags require --paid / --pay.
    assert!(Cli::try_parse_from([
        "htree",
        "torrent",
        "seed",
        "abc",
        "--name",
        "public",
        "--allow-free-peers"
    ])
    .is_err());
    assert!(Cli::try_parse_from([
        "htree",
        "torrent",
        "get",
        "data.torrent",
        "0",
        "--prefer-v2-blocks"
    ])
    .is_err());
    assert!(Cli::try_parse_from([
        "htree",
        "torrent",
        "import",
        "data.torrent",
        "0",
        "--spending-limit-sat",
        "10"
    ])
    .is_err());

    // Opt-in paid seed & import parse cleanly with explicit mints, caps, and pinned seller key.
    let seed_cli = Cli::try_parse_from([
        "htree",
        "torrent",
        "seed",
        "abc",
        "--name",
        "public",
        "--paid",
        "--allow-free-peers",
        "--mint",
        "https://mint.example",
        "--price-msat",
        "2",
        "--price-per-bytes",
        "16384",
        "--min-price-msat",
        "10",
    ])
    .unwrap();
    let Commands::Torrent {
        command: TorrentCommand::Seed { paid, .. },
    } = seed_cli.command
    else {
        panic!("expected torrent seed");
    };
    assert!(paid.paid);
    assert!(paid.allow_free_peers);
    assert_eq!(paid.mint, vec!["https://mint.example"]);
    assert_eq!(paid.price_msat, Some(2));
    assert_eq!(paid.price_per_bytes, Some(16384));
    assert_eq!(paid.min_price_msat, Some(10));

    let seller_hex = "11".repeat(32);
    let import_cli = Cli::try_parse_from([
        "htree",
        "torrent",
        "import",
        "data.torrent",
        "0",
        "--pay",
        "--seller-key",
        &seller_hex,
        "--mint",
        "https://mint.example",
        "--topup-sat",
        "5",
        "--spending-limit-sat",
        "100",
        "--prefer-v2-blocks",
    ])
    .unwrap();
    let Commands::Torrent {
        command: TorrentCommand::Import { paid, .. },
    } = import_cli.command
    else {
        panic!("expected torrent import");
    };
    assert!(paid.pay);
    assert_eq!(paid.seller_key.as_deref(), Some(seller_hex.as_str()));
    assert_eq!(paid.topup_sat, Some(5));
    assert_eq!(paid.spending_limit_sat, Some(100));
    assert!(paid.prefer_v2_blocks);
}

#[cfg(all(feature = "ops", unix))]
#[test]
fn pool_migration_cursor_replacement_is_synced_and_atomic() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("canonical tempdir");
    let parent = root.join("durable-state");
    std::fs::create_dir(&parent).expect("create cursor parent");
    let cursor = parent.join("legacy.cursor");
    let victim = root.join("must-not-be-truncated");
    std::fs::write(&victim, b"unchanged\n").expect("write symlink victim");
    std::os::unix::fs::symlink(&victim, &cursor).expect("preplant cursor symlink");
    let first = "1111111111111111111111111111111111111111111111111111111111111111";
    let second = "2222222222222222222222222222222222222222222222222222222222222222";

    write_pool_migration_cursor(&cursor, first).expect("write first durable cursor");
    assert_eq!(
        std::fs::read_to_string(&cursor).expect("read first cursor"),
        format!("{first}\n")
    );
    assert_eq!(
        std::fs::read(&victim).expect("read symlink victim"),
        b"unchanged\n",
        "atomic cursor replacement must replace a symlink, never follow it"
    );
    assert!(
        std::fs::symlink_metadata(&cursor)
            .expect("cursor metadata")
            .file_type()
            .is_file(),
        "cursor replacement must leave a regular file"
    );
    assert_no_cursor_temporary(&parent);

    write_pool_migration_cursor(&cursor, second).expect("replace durable cursor");
    assert_eq!(
        std::fs::read_to_string(&cursor).expect("read replacement cursor"),
        format!("{second}\n")
    );
    assert_no_cursor_temporary(&parent);
}

#[cfg(all(feature = "ops", unix))]
fn assert_no_cursor_temporary(parent: &std::path::Path) {
    let names = std::fs::read_dir(parent)
        .expect("read cursor parent")
        .map(|entry| {
            entry
                .expect("cursor directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["legacy.cursor"]);
}

#[test]
fn test_root_daemon_override_enabled_parses_false_values() {
    assert!(!root_daemon_override_enabled(None));
    assert!(!root_daemon_override_enabled(Some("")));
    assert!(!root_daemon_override_enabled(Some("0")));
    assert!(!root_daemon_override_enabled(Some("false")));
    assert!(!root_daemon_override_enabled(Some("NO")));
    assert!(!root_daemon_override_enabled(Some(" off ")));
}

#[test]
fn test_root_daemon_override_enabled_parses_true_values() {
    assert!(root_daemon_override_enabled(Some("1")));
    assert!(root_daemon_override_enabled(Some("true")));
    assert!(root_daemon_override_enabled(Some("yes")));
    assert!(root_daemon_override_enabled(Some("dev-container")));
}

#[test]
fn test_build_daemon_args_with_overrides() {
    let data_dir = PathBuf::from("data-dir");
    let args = args_to_strings(build_daemon_args(
        Some("127.0.0.1:8080"),
        Some("wss://relay.example"),
        Some(ServerMode::Assist),
        Some(&data_dir),
    ));

    assert_eq!(
        args,
        vec![
            "--addr",
            "127.0.0.1:8080",
            "--relays",
            "wss://relay.example",
            "--mode",
            "assist",
            "--data-dir",
            "data-dir",
        ]
    );
}

#[test]
fn test_build_daemon_args_minimal() {
    let args = args_to_strings(build_daemon_args(None, None, None, None));
    assert!(args.is_empty());
}

#[test]
fn test_nostr_index_query_args() {
    let cli = Cli::try_parse_from([
        "htree",
        "nostr-index",
        "query",
        "--filter",
        r##"{"kinds":[7368],"#i":["fips.peer"]}"##,
        "--limit",
        "25",
    ])
    .unwrap();

    let Commands::NostrIndex { command } = cli.command else {
        panic!("expected nostr-index command");
    };
    let command = *command.0;
    let NostrIndexCommands::Query {
        root,
        filter,
        filter_file,
        limit,
        out,
    } = command
    else {
        panic!("expected nostr-index query command");
    };
    assert!(root.is_none());
    assert_eq!(
        filter.as_deref(),
        Some(r##"{"kinds":[7368],"#i":["fips.peer"]}"##)
    );
    assert!(filter_file.is_none());
    assert_eq!(limit, 25);
    assert!(out.is_none());
}

#[test]
fn test_nostr_index_import_args() {
    let cli = Cli::try_parse_from([
        "htree",
        "nostr-index",
        "import",
        "--events",
        "ratings.json",
        "--out",
        "report.json",
    ])
    .unwrap();

    let Commands::NostrIndex { command } = cli.command else {
        panic!("expected nostr-index command");
    };
    let command = *command.0;
    let NostrIndexCommands::Import {
        root,
        events_file,
        out,
    } = command
    else {
        panic!("expected nostr-index import command");
    };
    assert!(root.is_none());
    assert_eq!(events_file, PathBuf::from("ratings.json"));
    assert_eq!(out, Some(PathBuf::from("report.json")));
}

#[cfg(feature = "ops")]
#[test]
fn test_nostr_bulk_projection_audit_requires_all_trust_pins_and_output() {
    assert!(Cli::try_parse_from([
        "htree",
        "nostr-index",
        "audit-bulk-projection",
        "--staging-data-dir",
        "/stage",
    ])
    .is_err());
    assert!(Cli::try_parse_from([
        "htree",
        "nostr-index",
        "audit-bulk-projection",
        "--staging-data-dir",
        "/stage",
        "--expected-state-sha256",
        &"a".repeat(64),
        "--expected-stage-state-sha256",
        &"b".repeat(64),
        "--expected-policy-sha256",
        &"c".repeat(64),
        "--expected-full-author-count",
        "101267",
        "--out",
        "/evidence/audit.json",
    ])
    .is_err());
    assert!(Cli::try_parse_from([
        "htree",
        "nostr-index",
        "audit-bulk-projection",
        "--staging-data-dir",
        "/stage",
        "--expected-state-sha256",
        &"a".repeat(64),
        "--expected-stage-state-sha256",
        &"b".repeat(64),
        "--expected-policy-sha256",
        &"c".repeat(64),
        "--profile-rank-decisions-file",
        "/evidence/ranks.jsonl",
        "--expected-profile-rank-decisions-file-sha256",
        &"d".repeat(64),
        "--profile-rank-decisions-report",
        "/evidence/ranks-report.json",
        "--expected-profile-rank-decisions-report-sha256",
        &"e".repeat(64),
        "--expected-full-author-count",
        "101267",
        "--out",
        "/evidence/audit.json",
    ])
    .is_ok());

    let cli = Cli::try_parse_from([
        "htree",
        "nostr-index",
        "audit-bulk-projection",
        "--staging-data-dir",
        "/stage",
        "--expected-state-sha256",
        &"a".repeat(64),
        "--expected-stage-state-sha256",
        &"b".repeat(64),
        "--expected-policy-sha256",
        &"c".repeat(64),
        "--expected-full-author-count",
        "101267",
        "--allow-recovery-tranche",
        "--out",
        "/evidence/audit.json",
    ])
    .unwrap();
    let Commands::NostrIndex { command } = cli.command else {
        panic!("expected nostr-index command");
    };
    let command = *command.0;
    let NostrIndexCommands::AuditBulkProjection {
        staging_data_dir,
        expected_state_sha256,
        v3_candidate,
        expected_stage_state_sha256,
        expected_policy_sha256,
        expected_profile_distance_seal_sha256,
        profile_rank_decisions_file,
        expected_profile_rank_decisions_file_sha256,
        profile_rank_decisions_report,
        expected_profile_rank_decisions_report_sha256,
        expected_full_author_count,
        allow_recovery_tranche,
        out,
        ..
    } = command
    else {
        panic!("expected audit-bulk-projection command");
    };
    assert_eq!(staging_data_dir, PathBuf::from("/stage"));
    assert_eq!(expected_state_sha256, "a".repeat(64));
    assert!(!v3_candidate);
    assert_eq!(expected_stage_state_sha256, Some("b".repeat(64)));
    assert_eq!(expected_policy_sha256, Some("c".repeat(64)));
    assert!(expected_profile_distance_seal_sha256.is_none());
    assert!(profile_rank_decisions_file.is_none());
    assert!(expected_profile_rank_decisions_file_sha256.is_none());
    assert!(profile_rank_decisions_report.is_none());
    assert!(expected_profile_rank_decisions_report_sha256.is_none());
    assert_eq!(expected_full_author_count, Some(101_267));
    assert!(allow_recovery_tranche);
    assert_eq!(out, PathBuf::from("/evidence/audit.json"));

    assert!(Cli::try_parse_from([
        "htree",
        "nostr-index",
        "audit-bulk-projection",
        "--v3-candidate",
        "--staging-data-dir",
        "/stage",
        "--expected-state-sha256",
        &"a".repeat(64),
        "--out",
        "/evidence/v3-audit.json",
    ])
    .is_ok());
    assert!(Cli::try_parse_from([
        "htree",
        "nostr-index",
        "audit-bulk-projection",
        "--v3-candidate",
        "--staging-data-dir",
        "/stage",
        "--expected-state-sha256",
        &"a".repeat(64),
        "--expected-policy-sha256",
        &"b".repeat(64),
        "--out",
        "/evidence/v3-audit.json",
    ])
    .is_err());
    assert!(Cli::try_parse_from([
        "htree",
        "nostr-index",
        "audit-bulk-projection",
        "--v3-candidate",
        "--staging-data-dir",
        "/stage",
        "--expected-state-sha256",
        &"a".repeat(64),
        "--btree-order",
        "32",
        "--out",
        "/evidence/v3-audit.json",
    ])
    .is_err());
}

#[cfg(feature = "ops")]
#[test]
fn test_nostr_bulk_tranche_build_requires_state_pin_and_parses_bound() {
    assert!(Cli::try_parse_from([
        "htree",
        "nostr-index",
        "build-bulk-tranche",
        "--staging-data-dir",
        "/stage",
    ])
    .is_err());

    let cli = Cli::try_parse_from([
        "htree",
        "nostr-index",
        "build-bulk-tranche",
        "--staging-data-dir",
        "/stage",
        "--expected-state-sha256",
        &"a".repeat(64),
        "--max-indexes",
        "1",
        "--out",
        "/evidence/build.json",
    ])
    .unwrap();
    let Commands::NostrIndex { command } = cli.command else {
        panic!("expected nostr-index command");
    };
    let NostrIndexCommands::BuildBulkTranche {
        staging_data_dir,
        expected_state_sha256,
        max_indexes,
        out,
    } = *command.0
    else {
        panic!("expected build-bulk-tranche command");
    };
    assert_eq!(staging_data_dir, PathBuf::from("/stage"));
    assert_eq!(expected_state_sha256, "a".repeat(64));
    assert_eq!(max_indexes, 1);
    assert_eq!(out, Some(PathBuf::from("/evidence/build.json")));
}

#[cfg(feature = "ops")]
#[test]
fn test_nostr_bulk_profile_repair_requires_all_authority_pins() {
    let complete = [
        "htree",
        "nostr-index",
        "repair-bulk-projection-profiles",
        "--staging-data-dir",
        "/stage",
        "--expected-state-sha256",
        &"a".repeat(64),
        "--expected-stage-state-sha256",
        &"b".repeat(64),
        "--expected-policy-sha256",
        &"c".repeat(64),
        "--expected-spool-data-sha256",
        &"d".repeat(64),
        "--event-blob-repair-receipt",
        "/evidence/event-repair.json",
        "--expected-event-blob-repair-receipt-sha256",
        &"0".repeat(64),
        "--profile-rank-decisions-file",
        "/evidence/ranks.jsonl",
        "--expected-profile-rank-decisions-file-sha256",
        &"e".repeat(64),
        "--profile-rank-decisions-report",
        "/evidence/ranks-report.json",
        "--expected-profile-rank-decisions-report-sha256",
        &"f".repeat(64),
        "--expected-replayed-author-count",
        "17177",
        "--expected-full-author-count",
        "101267",
        "--expected-profiles-by-pubkey-root-file-sha256",
        &"1".repeat(64),
        "--expected-profile-search-root-file-sha256",
        &"2".repeat(64),
        "--required-profile-pubkey",
        &"3".repeat(64),
        "--required-profile-pubkey",
        &"4".repeat(64),
        "--btree-order",
        "73",
        "--out",
        "/evidence/profile-repair.json",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>();
    for required_flag in [
        "--staging-data-dir",
        "--expected-state-sha256",
        "--expected-stage-state-sha256",
        "--expected-policy-sha256",
        "--expected-spool-data-sha256",
        "--event-blob-repair-receipt",
        "--expected-event-blob-repair-receipt-sha256",
        "--profile-rank-decisions-file",
        "--expected-profile-rank-decisions-file-sha256",
        "--profile-rank-decisions-report",
        "--expected-profile-rank-decisions-report-sha256",
        "--expected-replayed-author-count",
        "--expected-full-author-count",
        "--expected-profiles-by-pubkey-root-file-sha256",
        "--expected-profile-search-root-file-sha256",
        "--required-profile-pubkey",
    ] {
        let mut missing = complete.clone();
        let mut removed = false;
        while let Some(flag_index) = missing
            .iter()
            .position(|argument| argument == required_flag)
        {
            missing.drain(flag_index..=flag_index + 1);
            removed = true;
        }
        assert!(removed, "test argument list omitted {required_flag}");
        assert!(
            Cli::try_parse_from(missing).is_err(),
            "{required_flag} must be required"
        );
    }

    let cli = Cli::try_parse_from(complete).unwrap();
    assert!(
        !should_spawn_background_update(&cli),
        "pinned profile repair must not launch the generic background updater"
    );
    let Commands::NostrIndex { command } = cli.command else {
        panic!("expected nostr-index command");
    };
    let NostrIndexCommands::RepairBulkProjectionProfiles {
        staging_data_dir,
        expected_state_sha256,
        expected_stage_state_sha256,
        expected_policy_sha256,
        expected_spool_data_sha256,
        event_blob_repair_receipt,
        expected_event_blob_repair_receipt_sha256,
        profile_rank_decisions_file,
        expected_profile_rank_decisions_file_sha256,
        profile_rank_decisions_report,
        expected_profile_rank_decisions_report_sha256,
        expected_replayed_author_count,
        expected_full_author_count,
        expected_profiles_by_pubkey_root_file_sha256,
        expected_profile_search_root_file_sha256,
        required_profile_pubkeys,
        btree_order,
        out,
    } = *command.0
    else {
        panic!("expected repair-bulk-projection-profiles command");
    };
    assert_eq!(staging_data_dir, PathBuf::from("/stage"));
    assert_eq!(expected_state_sha256, "a".repeat(64));
    assert_eq!(expected_stage_state_sha256, "b".repeat(64));
    assert_eq!(expected_policy_sha256, "c".repeat(64));
    assert_eq!(expected_spool_data_sha256, "d".repeat(64));
    assert_eq!(
        event_blob_repair_receipt,
        PathBuf::from("/evidence/event-repair.json")
    );
    assert_eq!(expected_event_blob_repair_receipt_sha256, "0".repeat(64));
    assert_eq!(
        profile_rank_decisions_file,
        PathBuf::from("/evidence/ranks.jsonl")
    );
    assert_eq!(expected_profile_rank_decisions_file_sha256, "e".repeat(64));
    assert_eq!(
        profile_rank_decisions_report,
        PathBuf::from("/evidence/ranks-report.json")
    );
    assert_eq!(
        expected_profile_rank_decisions_report_sha256,
        "f".repeat(64)
    );
    assert_eq!(expected_replayed_author_count, 17_177);
    assert_eq!(expected_full_author_count, 101_267);
    assert_eq!(expected_profiles_by_pubkey_root_file_sha256, "1".repeat(64));
    assert_eq!(expected_profile_search_root_file_sha256, "2".repeat(64));
    assert_eq!(
        required_profile_pubkeys,
        vec!["3".repeat(64), "4".repeat(64)]
    );
    assert_eq!(btree_order, 73);
    assert_eq!(out, Some(PathBuf::from("/evidence/profile-repair.json")));
}

#[cfg(feature = "ops")]
#[test]
fn test_nostr_bulk_event_blob_repair_requires_all_authority_pins() {
    let complete = [
        "htree",
        "nostr-index",
        "repair-bulk-projection-event-blobs",
        "--staging-data-dir",
        "/stage",
        "--expected-state-sha256",
        &"a".repeat(64),
        "--expected-stage-state-sha256",
        &"b".repeat(64),
        "--expected-policy-sha256",
        &"c".repeat(64),
        "--expected-spool-data-sha256",
        &"d".repeat(64),
        "--expected-profile-repair-retention-lease-sha256",
        &"e".repeat(64),
        "--expected-replayed-author-count",
        "17177",
        "--expected-full-author-count",
        "101267",
        "--btree-order",
        "73",
        "--page-size",
        "257",
        "--apply",
        "--out",
        "/evidence/event-blob-repair.json",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>();
    for required_flag in [
        "--staging-data-dir",
        "--expected-state-sha256",
        "--expected-stage-state-sha256",
        "--expected-policy-sha256",
        "--expected-spool-data-sha256",
        "--expected-profile-repair-retention-lease-sha256",
        "--expected-replayed-author-count",
        "--expected-full-author-count",
    ] {
        let mut missing = complete.clone();
        let flag_index = missing
            .iter()
            .position(|argument| argument == required_flag)
            .unwrap_or_else(|| panic!("test argument list omitted {required_flag}"));
        missing.drain(flag_index..=flag_index + 1);
        assert!(
            Cli::try_parse_from(missing).is_err(),
            "{required_flag} must be required"
        );
    }

    let cli = Cli::try_parse_from(complete).unwrap();
    assert!(
        !should_spawn_background_update(&cli),
        "pinned event-blob repair must not launch the generic background updater"
    );
    let Commands::NostrIndex { command } = cli.command else {
        panic!("expected nostr-index command");
    };
    let NostrIndexCommands::RepairBulkProjectionEventBlobs {
        staging_data_dir,
        expected_state_sha256,
        expected_stage_state_sha256,
        expected_policy_sha256,
        expected_spool_data_sha256,
        expected_profile_repair_retention_lease_sha256,
        expected_replayed_author_count,
        expected_full_author_count,
        btree_order,
        page_size,
        apply,
        out,
    } = *command.0
    else {
        panic!("expected repair-bulk-projection-event-blobs command");
    };
    assert_eq!(staging_data_dir, PathBuf::from("/stage"));
    assert_eq!(expected_state_sha256, "a".repeat(64));
    assert_eq!(expected_stage_state_sha256, "b".repeat(64));
    assert_eq!(expected_policy_sha256, "c".repeat(64));
    assert_eq!(expected_spool_data_sha256, "d".repeat(64));
    assert_eq!(
        expected_profile_repair_retention_lease_sha256,
        "e".repeat(64)
    );
    assert_eq!(expected_replayed_author_count, 17_177);
    assert_eq!(expected_full_author_count, 101_267);
    assert_eq!(btree_order, 73);
    assert_eq!(page_size, 257);
    assert!(apply);
    assert_eq!(out, Some(PathBuf::from("/evidence/event-blob-repair.json")));
}

#[test]
fn test_storage_pool_add_and_migration_args() {
    let cli = Cli::try_parse_from([
        "htree",
        "storage",
        "pool",
        "add",
        "/pool/member",
        "--capacity-gb",
        "24",
        "--map-size-gb",
        "4",
        "--external-dir",
        "/pool/packs",
        "--max-reads",
        "12",
        "--max-writes",
        "3",
        "--temperature-low-percent",
        "60",
        "--temperature-high-percent",
        "80",
    ])
    .unwrap();
    let Commands::Storage {
        command: DeferredSubcommand(StorageCommands::Pool { command }),
    } = cli.command
    else {
        panic!("expected storage pool command");
    };
    let PoolCommands::Add {
        capacity_gb,
        map_size_gb,
        max_reads,
        max_writes,
        temperature_low_percent,
        temperature_high_percent,
        ..
    } = command
    else {
        panic!("expected storage pool add command");
    };
    assert_eq!(capacity_gb, 24);
    assert_eq!(map_size_gb, Some(4));
    assert_eq!(max_reads, 12);
    assert_eq!(max_writes, 3);
    assert_eq!(temperature_low_percent, 60);
    assert_eq!(temperature_high_percent, 80);

    let cli = Cli::try_parse_from([
        "htree",
        "storage",
        "pool",
        "balance-temperature",
        "--max-moves",
        "7",
        "--max-bytes-gb",
        "2",
        "--max-concurrency",
        "3",
    ])
    .unwrap();
    let Commands::Storage {
        command: DeferredSubcommand(StorageCommands::Pool { command }),
    } = cli.command
    else {
        panic!("expected storage pool command");
    };
    assert!(matches!(
        command,
        PoolCommands::BalanceTemperature {
            max_moves: Some(7),
            max_bytes_gb: Some(2),
            max_concurrency: Some(3),
        }
    ));

    #[cfg(feature = "ops")]
    {
        let cli = Cli::try_parse_from([
            "htree",
            "storage",
            "pool",
            "migrate-lmdb",
            "--launch-request",
            "/rollout/attempts-v3/nonce/launch-request.json",
            "--launch-request-wait-seconds",
            "30",
            "--source",
            "/old/blobs",
            "--state-file",
            "/state/legacy.cursor",
            "--resume",
        ])
        .unwrap();
        assert!(
            !should_spawn_background_update(&cli),
            "controlled Pool migration must not launch the generic background updater"
        );
        let Commands::Storage {
            command: DeferredSubcommand(StorageCommands::Pool { command }),
        } = cli.command
        else {
            panic!("expected storage pool command");
        };
        assert!(matches!(
            command,
            PoolCommands::MigrateLmdb {
                launch_request,
                launch_request_wait_seconds: 30,
                batch_size: 256,
                max_buffer_mib: 64,
                reopen_batches: 256,
                max_items: None,
                resume: true,
                ..
            } if launch_request == std::path::Path::new(
                "/rollout/attempts-v3/nonce/launch-request.json"
            )
        ));

        let missing_launch_request = Cli::try_parse_from([
            "htree",
            "storage",
            "pool",
            "migrate-lmdb",
            "--source",
            "/old/blobs",
            "--launch-request-wait-seconds",
            "30",
            "--state-file",
            "/state/legacy.cursor",
            "--resume",
        ]);
        assert!(
            missing_launch_request.is_err(),
            "Pool migration must require a v3 launch request"
        );

        let missing_launch_wait = Cli::try_parse_from([
            "htree",
            "storage",
            "pool",
            "migrate-lmdb",
            "--launch-request",
            "/rollout/attempts-v3/nonce/launch-request.json",
            "--source",
            "/old/blobs",
            "--state-file",
            "/state/legacy.cursor",
            "--resume",
        ]);
        assert!(
            missing_launch_wait.is_err(),
            "Pool migration must require a bounded v3 launch rendezvous"
        );

        let zero_launch_wait = Cli::try_parse_from([
            "htree",
            "storage",
            "pool",
            "migrate-lmdb",
            "--launch-request",
            "/rollout/attempts-v3/nonce/launch-request.json",
            "--launch-request-wait-seconds",
            "0",
            "--source",
            "/old/blobs",
            "--state-file",
            "/state/legacy.cursor",
            "--resume",
        ]);
        assert!(
            zero_launch_wait.is_err(),
            "Pool migration must reject an unbounded zero-second rendezvous"
        );

        let controller = Cli::try_parse_from([
            "htree",
            "storage",
            "pool",
            "launch-migrate-lmdb-v3",
            "--preflight",
            "--rollout-dir",
            "/authority/rollout-v3",
            "--rollout-id",
            "rollout-v3",
            "--phase",
            "online-bounded",
            "--controller-executable",
            "/authority/htree-controller",
            "--controller-systemd-unit",
            "hashtree-pool-migration-controller@rollout-v3.service",
            "--controller-systemd-fragment",
            "/etc/systemd/system/hashtree-pool-migration-controller@.service",
            "--controller-systemd-environment-file",
            "/etc/hashtree/pool-migration-controller-rollout-v3.env",
            "--controller-state-input",
            "/authority/controller-state-input.json",
            "--source-baseline-input",
            "/authority/source-baseline-input.manifest",
            "--pool-topology-input",
            "/authority/pool-topology-input.json",
            "--cas",
            "safety=/authority/safety.cas",
            "--systemd-unit",
            "hashtree-pool-migration-worker@rollout-v3.service",
            "--systemctl",
            "/usr/bin/systemctl",
            "--systemd-fragment",
            "/etc/systemd/system/hashtree-pool-migration-worker@.service",
            "--systemd-environment-file",
            "/etc/hashtree/pool-migration-worker-rollout-v3.env",
            "--service-gid",
            "123",
            "--migration-binary",
            "/usr/local/bin/htree-pool-migration",
            "--target-data-dir",
            "/var/lib/hashtree",
            "--pool",
            "/var/lib/hashtree/blob-pool-v1",
            "--source",
            "/mnt/legacy/blobs",
            "--source-external-dir",
            "/mnt/legacy/blob-files-v1",
            "--state-file",
            "/var/lib/hashtree/cursors/legacy.cursor",
            "--batch-size",
            "256",
            "--max-buffer-mib",
            "64",
            "--source-read-concurrency",
            "4",
            "--reopen-batches",
            "256",
            "--max-items",
            "100000",
            "--launch-request-wait-seconds",
            "120",
            "--acknowledgement-wait-seconds",
            "30",
        ])
        .expect("parse explicit Pool migration v3 controller");
        assert!(
            !should_spawn_background_update(&controller),
            "root Pool migration controller must not launch the generic background updater"
        );
        let Commands::Storage {
            command: DeferredSubcommand(StorageCommands::Pool { command }),
        } = controller.command
        else {
            panic!("expected storage pool controller command");
        };
        let PoolCommands::LaunchMigrateLmdbV3(arguments) = command else {
            panic!("expected Pool migration v3 controller");
        };
        assert!(arguments.preflight);
        assert_eq!(arguments.service_gid, 123);
        assert_eq!(arguments.batch_size, 256);
        assert_eq!(arguments.max_items, Some(100000));
    }
}

#[test]
fn test_storage_pool_delete_protection_args_require_exact_identities() {
    let lease_id = "11".repeat(32);
    let cli = Cli::try_parse_from([
        "htree",
        "storage",
        "pool",
        "protect-deletes",
        "--lease-id",
        &lease_id,
        "--reason",
        "legacy-source-retirement",
    ])
    .expect("parse delete protection acquisition");
    let Commands::Storage {
        command: DeferredSubcommand(StorageCommands::Pool { command }),
    } = cli.command
    else {
        panic!("expected storage pool command");
    };
    assert!(matches!(
        command,
        PoolCommands::ProtectDeletes {
            lease_id: parsed_lease,
            reason,
        } if parsed_lease == lease_id && reason == "legacy-source-retirement"
    ));

    let record_sha256 = "22".repeat(32);
    let cli = Cli::try_parse_from([
        "htree",
        "storage",
        "pool",
        "release-delete-protection",
        "--lease-id",
        &lease_id,
        "--record-sha256",
        &record_sha256,
    ])
    .expect("parse exact delete protection release");
    let Commands::Storage {
        command: DeferredSubcommand(StorageCommands::Pool { command }),
    } = cli.command
    else {
        panic!("expected storage pool command");
    };
    assert!(matches!(
        command,
        PoolCommands::ReleaseDeleteProtection {
            lease_id: parsed_lease,
            record_sha256: parsed_record,
        } if parsed_lease == lease_id && parsed_record == record_sha256
    ));
}

#[test]
fn test_parse_storage_cache_warm_tree_command() {
    let cli = Cli::try_parse_from([
        "htree",
        "storage",
        "cache",
        "warm-tree",
        "--state-file",
        "/tmp/catchup-state.json",
        "--cache-dir",
        "/tmp/nvme-cache",
        "--cache-gib",
        "128",
        "--max-depth",
        "7",
        "--wave-size",
        "16384",
    ])
    .expect("parse storage cache warm-tree");
    let Commands::Storage {
        command: DeferredSubcommand(StorageCommands::Cache { command }),
    } = cli.command
    else {
        panic!("expected storage cache command");
    };
    assert!(matches!(
        command,
        CacheCommands::WarmTree {
            root: None,
            state_file: Some(state_file),
            cache_dir,
            cache_gib: 128,
            max_depth: Some(7),
            wave_size: 16384,
            max_item_kib: 64,
        } if state_file == PathBuf::from("/tmp/catchup-state.json")
            && cache_dir == PathBuf::from("/tmp/nvme-cache")
    ));
}

#[test]
fn test_parse_storage_pool_mirror_recovery_commands() {
    let member_id = "11111111-2222-3333-4444-555555555555";
    let cli = Cli::try_parse_from([
        "htree",
        "storage",
        "pool",
        "export-mirror-recovery",
        "--out",
        "/tmp/recovery-snap",
        "--member",
        member_id,
    ])
    .expect("parse export-mirror-recovery");
    assert!(!should_spawn_background_update(&cli));
    let Commands::Storage {
        command: DeferredSubcommand(StorageCommands::Pool { command }),
    } = cli.command
    else {
        panic!("expected storage pool command");
    };
    assert!(matches!(
        command,
        PoolCommands::ExportMirrorRecovery {
            out,
            catalog_path: None,
            members,
            member_paths,
        } if out == PathBuf::from("/tmp/recovery-snap")
            && members == vec![member_id.to_string()]
            && member_paths.is_empty()
    ));

    let cli = Cli::try_parse_from([
        "htree",
        "storage",
        "pool",
        "rebuild-from-mirror",
        "--recovery-dir",
        "/tmp/recovery-snap",
        "--catalog-path",
        "/tmp/nvme-catalog",
        "--member-path",
        &format!("{member_id}=/tmp/nvme-member"),
        "--update-manifest-paths",
        "--verify-new-payloads",
    ])
    .expect("parse rebuild-from-mirror");
    assert!(!should_spawn_background_update(&cli));
    let Commands::Storage {
        command: DeferredSubcommand(StorageCommands::Pool { command }),
    } = cli.command
    else {
        panic!("expected storage pool command");
    };
    assert!(matches!(
        command,
        PoolCommands::RebuildFromMirror {
            recovery_dir,
            catalog_path,
            member_paths,
            member_external_dirs,
            update_manifest_paths: true,
            verify_new_payloads: true,
            skip_validation: false,
        } if recovery_dir == PathBuf::from("/tmp/recovery-snap")
            && catalog_path == Some(PathBuf::from("/tmp/nvme-catalog"))
            && member_paths == vec![format!("{member_id}=/tmp/nvme-member")]
            && member_external_dirs.is_empty()
    ));
}

#[test]
fn test_build_daemon_args_with_addr_override() {
    let args = args_to_strings(build_daemon_args(Some("0.0.0.0:8080"), None, None, None));
    assert_eq!(args, vec!["--addr", "0.0.0.0:8080"]);
}

#[test]
fn test_parse_pid() {
    assert_eq!(parse_pid("123\n").unwrap(), 123);
    assert!(parse_pid("").is_err());
    assert!(parse_pid("abc").is_err());
}

#[test]
fn test_pid_file_roundtrip() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("htree.pid");
    write_pid_file(&path, 42).unwrap();
    let pid = read_pid_file(&path).unwrap();
    assert_eq!(pid, 42);
}

#[cfg(unix)]
#[test]
fn test_daemon_launch_state_roundtrip() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("htree.pid");
    let state_path = daemon_state_file_path(&path);
    let state = DaemonLaunchState {
        addr: Some("127.0.0.1:18080".to_string()),
        relays: Some("wss://relay.example,wss://relay.two".to_string()),
        mode: Some(ServerMode::Assist),
        data_dir: Some(PathBuf::from("/tmp/htree-data")),
        log_file: PathBuf::from("/tmp/htree.log"),
    };

    write_daemon_launch_state(&state_path, &state).unwrap();
    let reloaded = read_daemon_launch_state(&state_path).unwrap();
    assert_eq!(reloaded, state);
}

#[test]
fn test_format_bytes_uses_reasonable_binary_units() {
    assert_eq!(format_bytes(0), "0 B");
    assert_eq!(format_bytes(1023), "1023 B");
    assert_eq!(format_bytes(1024), "1.0 KiB");
    assert_eq!(format_bytes(222_944_845_229), "207.6 GiB");
}

#[test]
fn test_storage_bucket_classification_prefers_social_graph_distance() {
    assert_eq!(classify_storage_bucket(255, None), StorageBucket::Mine);
    assert_eq!(classify_storage_bucket(128, None), StorageBucket::Followed);
    assert_eq!(classify_storage_bucket(64, None), StorageBucket::Other);
    assert_eq!(
        classify_storage_bucket(255, Some(1)),
        StorageBucket::Followed
    );
    assert_eq!(
        classify_storage_bucket(64, Some(2)),
        StorageBucket::SocialGraph
    );
}

#[test]
fn test_storage_inventory_render_shows_bucket_details() {
    let mut inventory = StorageInventory {
        buckets: vec![
            empty_storage_bucket(StorageBucket::Mine),
            empty_storage_bucket(StorageBucket::Followed),
            empty_storage_bucket(StorageBucket::SocialGraph),
            empty_storage_bucket(StorageBucket::Other),
        ],
    };
    inventory.buckets[1].indexed_tree_count = 1;
    inventory.buckets[1].indexed_tree_bytes = 4096;
    inventory.buckets[1].owned_blob_count = 2;
    inventory.buckets[1].owned_blob_bytes = 2048;
    inventory.buckets[1].pinned_items.push(PinnedDetail {
        name: "alice/photos".to_string(),
        cid: "aa".repeat(32),
        is_directory: true,
        size_bytes: 4096,
    });
    inventory.buckets[1].trees.push(TreeDetail {
        name: "alice/photos".to_string(),
        owner: "npub1alice...".to_string(),
        root: "aa".repeat(32),
        size_bytes: 4096,
        pinned: true,
    });
    inventory.buckets[1].authors.push(AuthorSummary {
        key: "alice".to_string(),
        label: "Alice (npub1alice...)".to_string(),
        indexed_tree_count: 1,
        indexed_tree_bytes: 4096,
        pinned_tree_count: 1,
        owned_blob_count: 2,
        owned_blob_bytes: 2048,
    });

    let rendered = render_storage_inventory(&inventory);

    assert!(rendered.contains("Known content:"));
    assert!(rendered.contains("Followed users' stuff: 6.0 KiB"));
    assert!(rendered.contains("Indexed trees: 1 tree (4.0 KiB)"));
    assert!(rendered.contains("Owned Blossom blobs: 2 blobs (2.0 KiB)"));
    assert!(rendered.contains("Authors:"));
    assert!(rendered
        .contains("Alice (npub1alice...) - 1 tree (4.0 KiB), 1 tree pinned; 2 blobs (2.0 KiB)"));
    assert!(rendered.contains("Pinned items:"));
    assert!(rendered.contains("[dir] alice/photos - 4.0 KiB - aaaaaaaaaaaa..."));
    assert!(rendered.contains("alice/photos - 4.0 KiB - npub1alice... (pinned)"));
    assert!(rendered.contains("Social graph people's stuff: 0 B"));
    assert!(rendered.contains("Known indexed payloads: 4.0 KiB across 1 tree"));
}

fn empty_storage_bucket(bucket: StorageBucket) -> StorageBucketSummary {
    StorageBucketSummary {
        bucket,
        indexed_tree_count: 0,
        indexed_tree_bytes: 0,
        owned_blob_count: 0,
        owned_blob_bytes: 0,
        pinned_unindexed_count: 0,
        pinned_unindexed_bytes: 0,
        pinned_items: Vec::new(),
        trees: Vec::new(),
        authors: Vec::new(),
    }
}

#[test]
fn test_daemon_status_uses_human_storage_labels() {
    let status = serde_json::json!({
        "status": "running",
        "uptime_seconds": 125,
        "storage": {
            "total_dags": 12,
            "pinned_dags": 3,
            "total_bytes": 222_944_845_229u64
        }
    });

    let rendered = format_daemon_status(&status, true);

    assert!(rendered.contains("Uptime: 2m05s"));
    assert!(rendered.contains("Stored objects: 12"));
    assert!(rendered.contains("Pinned items: 3"));
    assert!(rendered.contains("Total size: 207.6 GiB"));
    assert!(!rendered.contains("DAGs"));
}

#[test]
fn test_daemon_status_formats_queue_and_http_counters() {
    let status = serde_json::json!({
        "status": "running",
        "queues": {
            "blob_reads": {
                "limit": 16,
                "in_use": 2,
                "available": 14,
                "queue_timeout_ms": 2000,
                "task_timeout_ms": 5000
            },
            "blob_writes": {
                "limit": 4,
                "in_use": 1,
                "available": 3
            },
            "optimistic_uploads": {
                "enabled": true,
                "max_bytes": 512 * 1024 * 1024u64,
                "reserved_bytes": 256 * 1024u64,
                "in_flight": 3,
                "queue_timeout_ms": 15000
            },
            "upload_replication": {
                "enabled": true,
                "targets": 1,
                "max_bytes": 512 * 1024 * 1024u64,
                "reserved_bytes": 1024 * 1024u64,
                "coalesce_queued_jobs": 2,
                "in_flight_batches": 1,
                "accepted_batches": 3,
                "accepted_blobs": 96,
                "replicated_bytes": 24 * 1024 * 1024u64,
                "failed_batches": 1,
                "skipped_jobs": 2
            }
        },
        "upstream": {
            "blossom_servers": 2,
            "nostr_relays": 3,
            "blossom_fetch": {
                "lookup_attempts": 11,
                "hits": 4,
                "hit_bytes": 2 * 1024 * 1024u64,
                "explicit_misses": 5,
                "indeterminate_misses": 2,
                "miss_cache_hits": 9
            }
        },
        "http": {
            "status_classes": {
                "window_seconds": 60,
                "recent": {
                    "total": 42,
                    "1xx": 1,
                    "2xx": 30,
                    "3xx": 2,
                    "4xx": 8,
                    "5xx": 1,
                    "other": 1
                }
            }
        }
    });

    let rendered = format_daemon_status(&status, true);

    assert!(rendered.contains("Queues:"));
    assert!(rendered.contains("Blob reads: 2/16 in use, 14 available, queue 2000ms, task 5000ms"));
    assert!(rendered.contains("Blob writes: 1/4 in use, 3 available"));
    assert!(rendered.contains(
        "Optimistic uploads: enabled, 256.0 KiB/512.0 MiB reserved, 3 in flight, queue 15000ms"
    ));
    assert!(rendered.contains(
        "Upload replication: enabled, 1 target(s), 1.0 MiB/512.0 MiB reserved, 2 queued, 1 in flight, accepted 3 batch(es)/96 blob(s) (24.0 MiB), failed 1, skipped 2"
    ));
    assert!(rendered.contains("Blossom servers: 2, Nostr relays: 3"));
    assert!(rendered.contains(
        "Blossom fetch: 11 lookup(s), 4 hit(s) (2.0 MiB), 5 explicit miss(es), 2 indeterminate miss(es), 9 cache hit(s)"
    ));
    assert!(rendered.contains("Last 60s: 42 total, 1 1xx, 30 2xx, 2 3xx, 8 4xx, 1 5xx, 1 other"));
}

#[test]
fn test_update_hex_list_file_add_remove() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("mutes.json");
    let pk1 = "aa".repeat(32);
    let pk2 = "bb".repeat(32);

    let list = update_hex_list_file(&path, &pk1, true).unwrap();
    assert_eq!(list, vec![pk1.clone()]);

    let list = update_hex_list_file(&path, &pk1, true).unwrap();
    assert_eq!(list, vec![pk1.clone()]);

    let list = update_hex_list_file(&path, &pk2, true).unwrap();
    assert_eq!(list, vec![pk1.clone(), pk2.clone()]);

    let list = update_hex_list_file(&path, &pk1, false).unwrap();
    assert_eq!(list, vec![pk2.clone()]);
}

#[test]
fn test_build_mute_list_event_tags() {
    let keys = nostr::Keys::generate();
    let pk1 = nostr::Keys::generate().public_key().to_hex();
    let pk2 = nostr::Keys::generate().public_key().to_hex();
    let list = vec![
        MuteEntry {
            pubkey: pk1.clone(),
            reason: Some("spam".to_string()),
        },
        MuteEntry {
            pubkey: pk2.clone(),
            reason: None,
        },
    ];
    let event = build_mute_list_event(&list, &keys).unwrap();

    assert_eq!(event.kind, Kind::Custom(10000));

    let tags: Vec<String> = event
        .tags
        .iter()
        .filter_map(|tag| {
            let slice = tag.as_slice();
            if slice.first().map(|v| v.as_str()) == Some("p") {
                slice.get(1).cloned()
            } else {
                None
            }
        })
        .collect();

    assert_eq!(tags.len(), 2);
    assert!(tags.contains(&pk1));
    assert!(tags.contains(&pk2));

    let reason_tag = event
        .tags
        .iter()
        .find(|tag| tag.as_slice().get(1).map(|v| v.as_str()) == Some(pk1.as_str()))
        .expect("reason tag missing");
    assert_eq!(
        reason_tag.as_slice().get(2).map(|v| v.as_str()),
        Some("spam")
    );
}

#[test]
fn test_update_mute_list_with_reason() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("mutes.json");
    let pk1 = "aa".repeat(32);
    let pk2 = "bb".repeat(32);

    let (list, update) =
        update_mute_list_file_with_status(&path, &pk1, Some("spam"), true).unwrap();
    assert_eq!(update, MuteUpdate::Added);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].reason.as_deref(), Some("spam"));

    let (list, update) =
        update_mute_list_file_with_status(&path, &pk1, Some("abuse"), true).unwrap();
    assert_eq!(update, MuteUpdate::Updated);
    assert_eq!(list[0].reason.as_deref(), Some("abuse"));

    let (_list, update) = update_mute_list_file_with_status(&path, &pk2, None, true).unwrap();
    assert_eq!(update, MuteUpdate::Added);

    let (list, update) = update_mute_list_file_with_status(&path, &pk1, None, false).unwrap();
    assert_eq!(update, MuteUpdate::Removed);
    assert_eq!(list.len(), 1);
}

#[test]
fn test_load_mute_entries_legacy_format() {
    let temp_dir = tempfile::tempdir().unwrap();
    let path = temp_dir.path().join("mutes.json");
    let pk1 = "aa".repeat(32);
    let pk2 = "bb".repeat(32);
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&vec![pk1.clone(), pk2.clone()]).unwrap(),
    )
    .unwrap();

    let entries = load_mute_entries(&path).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].pubkey, pk1);
    assert_eq!(entries[0].reason, None);
}

#[test]
fn test_format_cid_for_display_preserves_decrypt_key() {
    let cid = Cid {
        hash: [0x11; 32],
        key: Some([0x22; 32].into()),
    };

    let rendered = format_cid_for_display(&cid);
    let decoded = nhash_decode(&rendered).expect("decode rendered nhash");

    assert_eq!(decoded.hash, cid.hash);
    assert_eq!(decoded.decrypt_key, cid.key);
}

#[test]
fn test_build_drive_iris_to_url_for_add_route_encodes_path_segments() {
    assert_eq!(
        build_drive_iris_to_url_for_add_route("nhash1example/My notes/index.html"),
        "https://drive.iris.to/#/nhash1example/My%20notes/index.html"
    );
}

#[test]
fn test_build_drive_iris_to_url_for_published_ref_encodes_tree_name_as_single_segment() {
    assert_eq!(
        build_drive_iris_to_url_for_published_ref("npub1owner", "apps/iris ui",),
        "https://drive.iris.to/#/npub1owner/apps%2Firis%20ui"
    );
}

#[test]
fn test_build_drive_iris_to_url_for_published_target_includes_path_and_link_key() {
    assert_eq!(
        build_drive_iris_to_url_for_published_target(
            "npub1owner",
            "apps/iris ui",
            Some("docs/Read me.md"),
            Some("001122"),
        ),
        "https://drive.iris.to/#/npub1owner/apps%2Firis%20ui/docs/Read%20me.md?k=001122"
    );
}

#[test]
fn test_build_sites_iris_to_url_for_add_route_encodes_path_segments() {
    assert_eq!(
        build_sites_iris_to_url_for_add_route("nhash1example/My notes/index.html"),
        "https://sites.iris.to/#/nhash1example/My%20notes/index.html"
    );
}

#[test]
fn test_build_sites_iris_to_url_for_published_ref_enables_auto_reload() {
    assert_eq!(
        build_sites_iris_to_url_for_published_ref("npub1owner", "apps/iris ui", "index.html"),
        "https://sites.iris.to/#/npub1owner/apps%2Firis%20ui/index.html?reload=1"
    );
}

#[test]
fn test_render_add_output_for_published_site_uses_single_mutable_link_block() {
    let rendered = render_add_output(
        "dist",
        "nhash1immutable",
        "nhash1immutable",
        "abc123",
        Some("def456"),
        Some("index.html"),
        Some(PublishedAddSummary {
            nostr_key: "npub1owner/otus",
            npub: "npub1owner",
            ref_name: "otus",
            identity_was_generated: false,
        }),
    );

    assert_eq!(rendered.matches("  drive:").count(), 1, "{rendered}");
    assert_eq!(rendered.matches("  site:").count(), 1, "{rendered}");
    assert!(
        !rendered.contains("  drive: https://drive.iris.to/#/nhash1immutable"),
        "{rendered}"
    );
    assert!(rendered.contains("  url:   nhash1immutable\n"));
    assert!(rendered.contains("  published: npub1owner/otus\n"));
    assert!(rendered.contains("  drive: https://drive.iris.to/#/npub1owner/otus\n"));
    assert!(
        rendered.contains("  site:  https://sites.iris.to/#/npub1owner/otus/index.html?reload=1\n")
    );
    assert!(rendered.contains("  permalink: https://sites.iris.to/#/nhash1immutable/index.html\n"));
}

#[test]
fn test_parse_published_target_decodes_slash_containing_tree_names() {
    assert_eq!(
        parse_published_target(
            "htree://npub1owner/releases%2Fnostr-vpn/v0.3.0/assets/nostr-vpn-v0.3.0-macos-arm64.zip",
        ),
        Some(UpdateRef {
            npub: "npub1owner".to_string(),
            tree_name: "releases/nostr-vpn".to_string(),
            path: Some("v0.3.0/assets/nostr-vpn-v0.3.0-macos-arm64.zip".to_string()),
        })
    );
}

#[test]
fn test_detect_site_entry_for_path_finds_html_file() {
    let temp_dir = tempfile::tempdir().unwrap();
    let html_path = temp_dir.path().join("Landing.HTM");
    std::fs::write(&html_path, "<!doctype html>").unwrap();

    assert_eq!(
        detect_site_entry_for_path(&html_path, false),
        Some("Landing.HTM".to_string())
    );
}

#[test]
fn test_detect_site_entry_for_path_finds_directory_index_file() {
    let temp_dir = tempfile::tempdir().unwrap();
    std::fs::write(temp_dir.path().join("INDEX.HTML"), "<!doctype html>").unwrap();
    std::fs::write(temp_dir.path().join("notes.txt"), "not a site").unwrap();

    assert_eq!(
        detect_site_entry_for_path(temp_dir.path(), true),
        Some("INDEX.HTML".to_string())
    );
}

#[test]
fn test_detect_site_entry_for_path_skips_non_site_targets() {
    let temp_dir = tempfile::tempdir().unwrap();
    let text_path = temp_dir.path().join("notes.txt");
    std::fs::write(&text_path, "hello").unwrap();

    assert_eq!(detect_site_entry_for_path(&text_path, false), None);
    assert_eq!(detect_site_entry_for_path(temp_dir.path(), true), None);
}

#[test]
fn test_cli_parses_cashu_topup_and_mint_commands() {
    let cli = Cli::parse_from([
        "htree",
        "cashu",
        "topup",
        "123",
        "--mint",
        "https://mint.example",
    ]);
    match cli.command {
        Commands::Cashu {
            command: CashuCommands::Topup { amount_sat, mint },
        } => {
            assert_eq!(amount_sat, 123);
            assert_eq!(mint.as_deref(), Some("https://mint.example"));
        }
        _ => panic!("expected cashu topup command"),
    }

    let cli = Cli::parse_from([
        "htree",
        "cashu",
        "mint",
        "add",
        "https://mint.example",
        "--default",
    ]);
    match cli.command {
        Commands::Cashu {
            command:
                CashuCommands::Mint {
                    command: CashuMintCommands::Add { url, make_default },
                },
        } => {
            assert_eq!(url, "https://mint.example");
            assert!(make_default);
        }
        _ => panic!("expected cashu mint add command"),
    }
}

#[test]
fn test_cli_parses_release_publish_command() {
    let cli = Cli::parse_from([
        "htree",
        "release",
        "publish",
        "releases/hashtree",
        "releases/v0.2.3",
        "nhash1qqsq9qxpq9qcrsszg2pvxq6rs0zqg3yyc5fc5z0knh0wlh",
        "--local",
    ]);

    match cli.command {
        Commands::Release {
            command:
                ReleaseCommands::Publish {
                    tree_name,
                    version_path,
                    cid,
                    expected_root,
                    draft,
                    local,
                    legacy_keys,
                },
        } => {
            assert!(!legacy_keys);
            assert_eq!(tree_name, "releases/hashtree");
            assert_eq!(version_path, "releases/v0.2.3");
            assert_eq!(cid, "nhash1qqsq9qxpq9qcrsszg2pvxq6rs0zqg3yyc5fc5z0knh0wlh");
            assert!(!draft);
            assert!(expected_root.is_none());
            assert!(local);
        }
        _ => panic!("expected release publish command"),
    }
}

#[test]
fn test_cli_parses_release_publish_draft_flag() {
    let cli = Cli::parse_from([
        "htree",
        "release",
        "publish",
        "releases/hashtree",
        "releases/v0.2.4-rc.1",
        "nhash1qqsq9qxpq9qcrsszg2pvxq6rs0zqg3yyc5fc5z0knh0wlh",
        "--draft",
    ]);

    match cli.command {
        Commands::Release {
            command:
                ReleaseCommands::Publish {
                    tree_name,
                    version_path,
                    cid,
                    expected_root,
                    draft,
                    local,
                    legacy_keys,
                },
        } => {
            assert!(!legacy_keys);
            assert_eq!(tree_name, "releases/hashtree");
            assert_eq!(version_path, "releases/v0.2.4-rc.1");
            assert_eq!(cid, "nhash1qqsq9qxpq9qcrsszg2pvxq6rs0zqg3yyc5fc5z0knh0wlh");
            assert!(draft);
            assert!(expected_root.is_none());
            assert!(!local);
        }
        _ => panic!("expected release publish command"),
    }
}

#[test]
fn test_cli_parses_release_publish_expected_root() {
    let expected = "11".repeat(32);
    let cli = Cli::parse_from([
        "htree",
        "release",
        "publish",
        "releases/test",
        "v2",
        &expected,
        "--expected-root",
        &expected,
    ]);
    match cli.command {
        Commands::Release {
            command: ReleaseCommands::Publish { expected_root, .. },
        } => {
            assert_eq!(expected_root, Some(hashtree_core::Cid::public([0x11; 32])));
        }
        _ => panic!("expected release publish command"),
    }
    for invalid in ["not-a-cid", "htree://npub1test/releases/test"] {
        assert!(Cli::try_parse_from([
            "htree",
            "release",
            "publish",
            "releases/test",
            "v2",
            &expected,
            "--expected-root",
            invalid,
        ])
        .is_err());
    }
}

#[test]
fn test_cli_parses_push_force_flag() {
    let cli = Cli::parse_from([
        "htree",
        "push",
        "nhash1qqsq9qxpq9qcrsszg2pvxq6rs0zqg3yyc5fc5z0knh0wlh",
        "--server",
        "https://upload.example",
        "--force",
    ]);

    match cli.command {
        Commands::Push {
            cid,
            server,
            force,
            shallow,
            previous_root,
        } => {
            assert_eq!(cid, "nhash1qqsq9qxpq9qcrsszg2pvxq6rs0zqg3yyc5fc5z0knh0wlh");
            assert_eq!(server.as_deref(), Some("https://upload.example"));
            assert!(force);
            assert!(!shallow);
            assert!(previous_root.is_none());
        }
        _ => panic!("expected push command"),
    }
}

#[test]
fn test_cli_parses_push_shallow_flag() {
    let cli = Cli::parse_from(["htree", "push", "abc123", "--shallow"]);

    match cli.command {
        Commands::Push {
            cid,
            server,
            force,
            shallow,
            previous_root,
        } => {
            assert_eq!(cid, "abc123");
            assert_eq!(server, None);
            assert!(!force);
            assert!(shallow);
            assert!(previous_root.is_none());
        }
        _ => panic!("expected push command"),
    }
}

#[test]
fn test_cli_parses_retained_root_delta_push_and_rejects_shallow() {
    let cli = Cli::parse_from([
        "htree",
        "push",
        "new-root",
        "--previous-root",
        "retained-root",
        "--force",
    ]);
    match cli.command {
        Commands::Push {
            previous_root,
            force,
            shallow,
            ..
        } => {
            assert_eq!(previous_root.as_deref(), Some("retained-root"));
            assert!(force);
            assert!(!shallow);
        }
        _ => panic!("expected push command"),
    }
    assert!(Cli::try_parse_from([
        "htree",
        "push",
        "new-root",
        "--previous-root",
        "retained-root",
        "--shallow",
    ])
    .is_err());
}

#[test]
fn test_cli_parses_nostr_index_catchup_with_optional_until() {
    let cli = Cli::parse_from([
        "htree",
        "nostr-index",
        "catch-up",
        "--root",
        "exact-root",
        "--authors-file",
        "authors.txt",
        "--since",
        "100",
        "--relay",
        "wss://relay.example",
        "--kind",
        "1",
        "--kind",
        "5",
        "--max-authors-per-run",
        "16",
    ]);
    match cli.command {
        Commands::NostrIndex { command } => {
            assert!(matches!(
                *command.0,
                super::args::NostrIndexCommands::CatchUp { .. }
            ));
        }
        _ => panic!("expected nostr-index catch-up"),
    }
}

#[test]
fn test_cli_parses_mirror_commands() {
    let cli = Cli::parse_from([
        "htree",
        "mirror",
        "add",
        "npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm",
    ]);
    match cli.command {
        Commands::Mirror {
            command: MirrorCommands::Add { npub },
        } => {
            assert_eq!(
                npub,
                "npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm"
            );
        }
        _ => panic!("expected mirror add command"),
    }

    let cli = Cli::parse_from(["htree", "mirror", "ls"]);
    match cli.command {
        Commands::Mirror {
            command: MirrorCommands::Ls,
        } => {}
        _ => panic!("expected mirror ls command"),
    }
}

#[test]
fn test_cli_parses_load_command() {
    let cli = Cli::parse_from(["htree", "load", "htree://self/releases%2Fapp/index.html"]);

    match cli.command {
        Commands::Load { cid } => {
            assert_eq!(cid, "htree://self/releases%2Fapp/index.html");
        }
        _ => panic!("expected load command"),
    }
}

#[cfg(feature = "fuse")]
#[test]
fn test_cli_parses_mount_command_without_explicit_mountpoint() {
    let cli = Cli::parse_from(["htree", "mount", "htree://self/mydir"]);

    match cli.command {
        Commands::Mount {
            target, mountpoint, ..
        } => {
            assert_eq!(target, "htree://self/mydir");
            assert_eq!(mountpoint, None);
        }
        _ => panic!("expected mount command"),
    }
}

#[cfg(feature = "fuse")]
#[test]
fn test_is_stale_mount_io_error_matches_device_not_configured() {
    let stale = io::Error::from_raw_os_error(6);
    let other = io::Error::from_raw_os_error(2);

    assert!(is_stale_mount_io_error(&stale));
    assert!(!is_stale_mount_io_error(&other));
}

#[cfg(feature = "fuse")]
#[test]
fn test_find_existing_active_mount_matches_mountpoint() {
    let mounts = vec![
        ActiveMount {
            target: "npub1example/other".to_string(),
            mountpoint: PathBuf::from("/tmp/other"),
            mounted_cid: "nhash1other".to_string(),
            visibility: "public".to_string(),
            published_key: None,
            allow_other: false,
            pid: 1,
            registered_at: 1,
        },
        ActiveMount {
            target: "npub1example/mount-test".to_string(),
            mountpoint: PathBuf::from("/tmp/mount-test"),
            mounted_cid: "nhash1match".to_string(),
            visibility: "public".to_string(),
            published_key: Some("npub1example/mount-test".to_string()),
            allow_other: false,
            pid: 2,
            registered_at: 2,
        },
    ];

    let found = find_existing_active_mount(&mounts, &PathBuf::from("/tmp/mount-test"))
        .expect("matching mount");
    assert_eq!(found.target, "npub1example/mount-test");
    assert_eq!(found.mounted_cid, "nhash1match");
}

#[cfg(feature = "fuse")]
#[test]
fn test_should_warn_for_temporary_mountpoint_matches_temp_locations() {
    assert!(should_warn_for_temporary_mountpoint(&PathBuf::from(
        "/tmp/mount-test"
    )));
    assert!(should_warn_for_temporary_mountpoint(&PathBuf::from(
        "/private/tmp/mount-test"
    )));
    assert!(!should_warn_for_temporary_mountpoint(&PathBuf::from(
        "/Users/martti/mount-test"
    )));
}

#[test]
fn test_cli_parses_mounts_command() {
    let cli = Cli::parse_from(["htree", "mounts"]);

    match cli.command {
        Commands::Mounts { json } => {
            assert!(!json);
        }
        _ => panic!("expected mounts command"),
    }
}

#[test]
fn test_cli_parses_mounts_command_with_json_output() {
    let cli = Cli::parse_from(["htree", "mounts", "--json"]);

    match cli.command {
        Commands::Mounts { json } => {
            assert!(json);
        }
        _ => panic!("expected mounts command"),
    }
}

#[test]
fn test_cli_help_groups_commands_by_purpose() {
    let mut cmd = Cli::command();
    let help = cmd.render_long_help().to_string();

    assert!(help.contains("Daemon Commands:"));
    assert!(help.contains("reload       Reload daemon config by restarting with saved launch args"));
    assert!(help.contains("Content Commands:"));
    assert!(
        help.contains("blossom      Inspect or publish BUD-03 (kind 10063) Blossom server lists")
    );
    assert!(help.contains("Storage Commands:"));
    assert!(help.contains("mounts       List active hashtree mounts"));
    assert!(help.contains("Publishing & Git Commands:"));
    assert!(help.contains("pr           Pull request management"));
    assert!(help.contains("issue        Issue management"));
    assert!(help.contains("Identity & Social Commands:"));
    assert!(help.contains("Wallet Commands:"));
    assert!(help.contains("General Commands:"));
    assert!(!help.contains("\nCommands:\n"));
}

#[test]
fn test_cli_parses_reload_command() {
    let cli = Cli::parse_from(["htree", "reload"]);

    match cli.command {
        Commands::Reload { pid_file } => {
            assert_eq!(pid_file, None);
        }
        _ => panic!("expected reload command"),
    }
}

#[test]
fn test_cli_parses_repos_command_default_owner() {
    let cli = Cli::parse_from(["htree", "repos"]);

    match cli.command {
        Commands::Repos { owner } => {
            assert_eq!(owner, None);
        }
        _ => panic!("expected repos command"),
    }
}

#[test]
fn test_cli_parses_repos_command_with_owner() {
    let cli = Cli::parse_from(["htree", "repos", "coworker"]);

    match cli.command {
        Commands::Repos { owner } => {
            assert_eq!(owner.as_deref(), Some("coworker"));
        }
        _ => panic!("expected repos command"),
    }
}

#[test]
fn test_cli_parses_socialgraph_index_command() {
    let cli = Cli::parse_from([
        "htree",
        "socialgraph",
        "index",
        "--warm-secs",
        "15",
        "--crawl-depth",
        "2",
        "--full-graph-recrawl",
        "--max-follow-distance",
        "2",
        "--max-authors",
        "48",
        "--max-authors-per-run",
        "1024",
        "--max-live-mb",
        "128",
        "--per-author-event-limit",
        "64",
        "--per-author-kind-event-limit",
        "1",
        "--per-author-live-bytes",
        "65536",
        "--author-batch-size",
        "32",
        "--checkpoint-authors",
        "12",
        "--index-commit-batch-size",
        "32768",
        "--stage-only",
        "--staging-data-dir",
        "/srv/staging",
        "--projection-authors",
        "96",
        "--projection-event-limit",
        "131072",
        "--projection-follow",
        "--btree-order",
        "256",
        "--btree-update-concurrency",
        "1",
        "--concurrent-batches",
        "6",
        "--fetch-timeout-secs",
        "7",
        "--relay-event-max-bytes",
        "262144",
        "--global-relay-scan",
        "--author-allowlist-url",
        "https://graph-api.iris.to/allowlist?maxDistance=6",
        "--negentropy-only",
        "--relay-page-size",
        "2000",
        "--max-relay-pages",
        "6",
        "--max-events-seen",
        "1000000",
        "--kind",
        "1",
        "--kind",
        "6",
        "--relay",
        "wss://relay.example",
        "--relay",
        "wss://relay.two",
    ]);

    match cli.command {
        Commands::Socialgraph {
            command: DeferredSubcommand(SocialGraphCommands::Index { options }),
        } => {
            let SocialGraphIndexArgs {
                warm_secs,
                crawl_depth,
                full_graph_recrawl,
                max_follow_distance,
                max_authors,
                max_authors_per_run,
                max_live_mb,
                per_author_event_limit,
                per_author_kind_event_limit,
                per_author_live_bytes,
                author_batch_size,
                checkpoint_authors,
                index_commit_batch_size,
                stage_only,
                project_staged,
                bulk_project_staged,
                staging_data_dir,
                projection_authors,
                projection_event_limit,
                projection_follow,
                btree_order,
                btree_update_concurrency,
                concurrent_batches,
                fetch_timeout_secs,
                relay_event_max_bytes,
                global_relay_scan,
                author_allowlist_url,
                negentropy_only,
                full_author_history,
                relay_page_size,
                max_relay_pages,
                max_events_seen,
                kinds,
                relays,
            } = *options;
            assert_eq!(warm_secs, 15);
            assert_eq!(crawl_depth, Some(2));
            assert!(full_graph_recrawl);
            assert_eq!(max_follow_distance, Some(2));
            assert_eq!(max_authors, 48);
            assert_eq!(max_authors_per_run, Some(1_024));
            assert_eq!(max_live_mb, 128);
            assert_eq!(per_author_event_limit, 64);
            assert_eq!(per_author_kind_event_limit, Some(1));
            assert_eq!(per_author_live_bytes, Some(65_536));
            assert_eq!(author_batch_size, 32);
            assert_eq!(checkpoint_authors, 12);
            assert_eq!(index_commit_batch_size, 32_768);
            assert!(stage_only);
            assert!(!project_staged);
            assert!(!bulk_project_staged);
            assert_eq!(staging_data_dir, Some(PathBuf::from("/srv/staging")));
            assert_eq!(projection_authors, 96);
            assert_eq!(projection_event_limit, 131_072);
            assert!(projection_follow);
            assert_eq!(btree_order, 256);
            assert_eq!(btree_update_concurrency, 1);
            assert_eq!(concurrent_batches, 6);
            assert_eq!(fetch_timeout_secs, 7);
            assert_eq!(relay_event_max_bytes, Some(262_144));
            assert!(global_relay_scan);
            assert_eq!(
                author_allowlist_url.as_deref(),
                Some("https://graph-api.iris.to/allowlist?maxDistance=6")
            );
            assert!(negentropy_only);
            assert!(!full_author_history);
            assert_eq!(relay_page_size, 2_000);
            assert_eq!(max_relay_pages, 6);
            assert_eq!(max_events_seen, Some(1_000_000));
            assert_eq!(kinds, vec![1, 6]);
            assert_eq!(
                relays,
                vec![
                    "wss://relay.example".to_string(),
                    "wss://relay.two".to_string()
                ]
            );
        }
        _ => panic!("expected socialgraph index command"),
    }
}

#[test]
fn test_cli_parses_bulk_staged_projection() {
    let cli = Cli::parse_from([
        "htree",
        "socialgraph",
        "index",
        "--project-staged",
        "--bulk-project-staged",
    ]);

    match cli.command {
        Commands::Socialgraph {
            command: DeferredSubcommand(SocialGraphCommands::Index { options }),
        } => {
            assert!(options.project_staged);
            assert!(options.bulk_project_staged);
            assert!(!options.projection_follow);
        }
        _ => panic!("expected socialgraph index command"),
    }

    assert!(
        Cli::try_parse_from(["htree", "socialgraph", "index", "--bulk-project-staged",]).is_err()
    );

    let following = Cli::parse_from([
        "htree",
        "socialgraph",
        "index",
        "--project-staged",
        "--bulk-project-staged",
        "--projection-follow",
    ]);
    match following.command {
        Commands::Socialgraph {
            command: DeferredSubcommand(SocialGraphCommands::Index { options }),
        } => {
            assert!(options.bulk_project_staged);
            assert!(options.projection_follow);
        }
        _ => panic!("expected socialgraph index command"),
    }
}

#[test]
fn test_cli_add_uses_unencrypted_flag_with_public_alias() {
    let cli = Cli::parse_from(["htree", "add", "site", "--unencrypted"]);
    match cli.command {
        Commands::Add { unencrypted, .. } => assert!(unencrypted),
        _ => panic!("expected add command"),
    }

    let cli = Cli::parse_from(["htree", "add", "site", "--public"]);
    match cli.command {
        Commands::Add { unencrypted, .. } => assert!(unencrypted),
        _ => panic!("expected add command"),
    }
}

#[test]
fn test_cli_legacy_keys_applies_to_encrypted_add_and_release_publish() {
    let cli = Cli::parse_from(["htree", "add", "site", "--legacy-keys"]);
    match cli.command {
        Commands::Add { legacy_keys, .. } => assert!(legacy_keys),
        _ => panic!("expected add command"),
    }
    // Plaintext has no keys, and the add cache does not record the key form.
    for conflicting in [vec!["--unencrypted"], vec!["--cache", "cache-dir"]] {
        let mut args = vec!["htree", "add", "site", "--legacy-keys"];
        args.extend(conflicting);
        assert!(Cli::try_parse_from(args).is_err());
    }

    let cli = Cli::parse_from(["htree", "add", "site", "--compress", "--cache", "cache-dir"]);
    match cli.command {
        Commands::Add {
            compress, cache, ..
        } => {
            assert!(compress);
            assert_eq!(cache, Some(PathBuf::from("cache-dir")));
        }
        _ => panic!("expected add command"),
    }
    for conflicting in [vec!["--unencrypted"], vec!["--legacy-keys"]] {
        let mut args = vec!["htree", "add", "site", "--compress"];
        args.extend(conflicting);
        assert!(Cli::try_parse_from(args).is_err());
    }

    let cli = Cli::parse_from([
        "htree",
        "release",
        "publish",
        "releases/test",
        "v2",
        "nhash1qqsq9qxpq9qcrsszg2pvxq6rs0zqg3yyc5fc5z0knh0wlh",
        "--legacy-keys",
    ]);
    match cli.command {
        Commands::Release {
            command: ReleaseCommands::Publish { legacy_keys, .. },
        } => assert!(legacy_keys),
        _ => panic!("expected release publish command"),
    }
}

#[test]
fn web_ui_credential_is_printed_only_to_a_terminal() {
    let cookie = std::path::Path::new("/config/auth.cookie");
    assert_eq!(
        web_ui_line("127.0.0.1:8080", "htree_1", "secret", cookie, true),
        "Web UI: http://127.0.0.1:8080/#htree_1:secret"
    );
    let captured = web_ui_line("127.0.0.1:8080", "htree_1", "secret", cookie, false);
    assert_eq!(
        captured,
        "Web UI: http://127.0.0.1:8080 (credentials in /config/auth.cookie)"
    );
    assert!(!captured.contains("secret") && !captured.contains("htree_1"));
}

#[test]
fn test_cli_add_parses_chunk_size_override() {
    let cli = Cli::parse_from(["htree", "add", "site", "--chunk-size", "33554432"]);
    match cli.command {
        Commands::Add { chunk_size, .. } => assert_eq!(chunk_size, Some(33_554_432)),
        _ => panic!("expected add command"),
    }
}

#[test]
fn test_cli_add_no_blossom_push_alias_sets_local() {
    let cli = Cli::parse_from(["htree", "add", "site", "--no-blossom-push"]);
    match cli.command {
        Commands::Add { local, .. } => assert!(local),
        _ => panic!("expected add command"),
    }
}

#[test]
fn test_cli_parses_socialgraph_rebuild_profile_index_command() {
    let cli = Cli::parse_from(["htree", "socialgraph", "rebuild-profile-index"]);

    match cli.command {
        Commands::Socialgraph {
            command: DeferredSubcommand(SocialGraphCommands::RebuildProfileIndex),
        } => {}
        _ => panic!("expected socialgraph rebuild-profile-index command"),
    }
}

#[test]
fn test_cli_parses_socialgraph_publish_profile_indexes_command() {
    let cli = Cli::parse_from(["htree", "socialgraph", "publish-profile-indexes"]);

    match cli.command {
        Commands::Socialgraph {
            command: DeferredSubcommand(SocialGraphCommands::PublishProfileIndexes),
        } => {}
        _ => panic!("expected socialgraph publish-profile-indexes command"),
    }
}

#[test]
fn test_cli_parses_socialgraph_warm_command() {
    let cli = Cli::parse_from([
        "htree",
        "socialgraph",
        "warm",
        "--secs",
        "90",
        "--crawl-depth",
        "4",
        "--full-graph-recrawl",
        "--relay",
        "wss://relay.example",
        "--author-batch-size",
        "128",
        "--concurrent-batches",
        "5",
    ]);

    match cli.command {
        Commands::Socialgraph {
            command:
                DeferredSubcommand(SocialGraphCommands::Warm {
                    secs,
                    crawl_depth,
                    full_graph_recrawl,
                    relays,
                    author_batch_size,
                    concurrent_batches,
                }),
        } => {
            assert_eq!(secs, 90);
            assert_eq!(crawl_depth, Some(4));
            assert!(full_graph_recrawl);
            assert_eq!(relays, vec!["wss://relay.example".to_string()]);
            assert_eq!(author_batch_size, 128);
            assert_eq!(concurrent_batches, 5);
        }
        _ => panic!("expected socialgraph warm command"),
    }
}

#[test]
fn test_cli_parses_socialgraph_stats_command() {
    let cli = Cli::parse_from(["htree", "socialgraph", "stats"]);

    match cli.command {
        Commands::Socialgraph {
            command: DeferredSubcommand(SocialGraphCommands::Stats),
        } => {}
        _ => panic!("expected socialgraph stats command"),
    }
}

#[tokio::test]
async fn test_resolve_nhash_with_path_suffix() {
    // nhash for hash [0xaa; 32]
    let nhash = hashtree_core::nhash_encode(&[0xaa; 32]).unwrap();

    // Test nhash without path
    let resolved = resolve_cid_input(&nhash).await.unwrap();
    assert_eq!(resolved.cid.hash, [0xaa; 32]);
    assert!(resolved.path.is_none());

    // Test nhash with single file path suffix
    let with_path = format!("{}/bitcoin.pdf", nhash);
    let resolved = resolve_cid_input(&with_path).await.unwrap();
    assert_eq!(resolved.cid.hash, [0xaa; 32]);
    assert_eq!(resolved.path, Some("bitcoin.pdf".to_string()));

    // Test nhash with nested path suffix
    let with_nested = format!("{}/docs/papers/bitcoin.pdf", nhash);
    let resolved = resolve_cid_input(&with_nested).await.unwrap();
    assert_eq!(resolved.cid.hash, [0xaa; 32]);
    assert_eq!(resolved.path, Some("docs/papers/bitcoin.pdf".to_string()));
}

#[tokio::test]
async fn test_resolve_nhash_with_htree_prefix() {
    let nhash = hashtree_core::nhash_encode(&[0xbb; 32]).unwrap();

    // Test htree:// prefix with path
    let htree_url = format!("htree://{}/file.txt", nhash);
    let resolved = resolve_cid_input(&htree_url).await.unwrap();
    assert_eq!(resolved.cid.hash, [0xbb; 32]);
    assert_eq!(resolved.path, Some("file.txt".to_string()));
}

#[tokio::test]
async fn test_resolve_hex_cid_with_key_and_path() {
    let hash = [0x11; 32];
    let key = [0x22; 32];
    let hash_hex = hashtree_core::to_hex(&hash);
    let key_hex = hashtree_core::to_hex(&key);
    let cid = format!("{}:{}", hash_hex, key_hex);

    let resolved = resolve_cid_input(&cid).await.unwrap();
    assert_eq!(resolved.cid.hash, hash);
    assert_eq!(resolved.cid.key, Some(key.into()));
    assert!(resolved.path.is_none());

    let with_path = format!("{}/dir/file.txt", cid);
    let resolved = resolve_cid_input(&with_path).await.unwrap();
    assert_eq!(resolved.cid.hash, hash);
    assert_eq!(resolved.cid.key, Some(key.into()));
    assert_eq!(resolved.path, Some("dir/file.txt".to_string()));
}

#[tokio::test]
async fn test_resolve_hex_cid_without_key() {
    let hash = [0x33; 32];
    let hash_hex = hashtree_core::to_hex(&hash);
    let resolved = resolve_cid_input(&hash_hex).await.unwrap();
    assert_eq!(resolved.cid.hash, hash);
    assert!(resolved.cid.key.is_none());
}

#[tokio::test]
async fn test_resolve_cat_target_cid_resolves_tree_paths_with_decryption_key() {
    let tmp = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(HashtreeStore::new(tmp.path().join("store")).unwrap());

    let site_dir = tmp.path().join("site");
    std::fs::create_dir_all(&site_dir).unwrap();
    let expected = br#"{"songs":9529}"#;
    std::fs::write(site_dir.join("root.json"), expected).unwrap();

    let root = store
        .upload_dir_encrypted_with_options(&site_dir, true)
        .expect("upload encrypted dir");
    let resolved = ResolvedCid {
        cid: Cid::parse(&root).expect("parse encrypted root cid"),
        path: Some("root.json".to_string()),
        author_blossom_servers: Vec::new(),
    };

    let fetcher = Fetcher::new(FetchConfig::default());
    let target = resolve_cat_target_cid(&fetcher, &store, &resolved)
        .await
        .expect("resolve cat target");

    assert!(
        target.key.is_some(),
        "resolved file cid should preserve decrypt key"
    );

    let mut output = Vec::new();
    store
        .write_file_by_cid_to_writer(&target, &mut output)
        .expect("stream decrypted file");
    assert_eq!(output, expected);
}

#[tokio::test]
async fn test_resolve_load_target_cid_resolves_tree_paths_with_decryption_key() {
    let tmp = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(HashtreeStore::new(tmp.path().join("store")).unwrap());

    let site_dir = tmp.path().join("site");
    std::fs::create_dir_all(&site_dir).unwrap();
    let expected = br#"{"songs":9529}"#;
    std::fs::write(site_dir.join("root.json"), expected).unwrap();

    let root = store
        .upload_dir_encrypted_with_options(&site_dir, true)
        .expect("upload encrypted dir");
    let resolved = ResolvedCid {
        cid: Cid::parse(&root).expect("parse encrypted root cid"),
        path: Some("root.json".to_string()),
        author_blossom_servers: Vec::new(),
    };

    let fetcher = Fetcher::new(FetchConfig::default());
    let target = resolve_load_target_cid(&fetcher, &store, &resolved, None)
        .await
        .expect("resolve load target");

    assert!(
        target.key.is_some(),
        "resolved file cid should preserve decrypt key"
    );

    let mut output = Vec::new();
    store
        .write_file_by_cid_to_writer(&target, &mut output)
        .expect("stream decrypted file");
    assert_eq!(output, expected);
}

#[tokio::test]
async fn test_resolve_load_target_cid_keeps_file_root_when_input_has_display_path() {
    let tmp = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(HashtreeStore::new(tmp.path().join("store")).unwrap());

    let source = tmp.path().join("notes.txt");
    std::fs::write(&source, "hello from load").unwrap();

    let cid = store
        .upload_file_encrypted(&source)
        .expect("upload encrypted file");
    let parsed = Cid::parse(&cid).expect("parse encrypted file cid");
    let resolved = ResolvedCid {
        cid: parsed.clone(),
        path: Some("notes.txt".to_string()),
        author_blossom_servers: Vec::new(),
    };

    let fetcher = Fetcher::new(FetchConfig::default());
    let target = resolve_load_target_cid(&fetcher, &store, &resolved, None)
        .await
        .expect("resolve file-root load target");

    assert_eq!(target, parsed);
}

#[tokio::test]
async fn test_resolve_info_target_resolves_tree_paths_with_decryption_key() {
    let tmp = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(HashtreeStore::new(tmp.path().join("store")).unwrap());

    let site_dir = tmp.path().join("site");
    std::fs::create_dir_all(&site_dir).unwrap();
    let expected = br#"{"songs":9529}"#;
    std::fs::write(site_dir.join("root.json"), expected).unwrap();

    let root = store
        .upload_dir_encrypted_with_options(&site_dir, true)
        .expect("upload encrypted dir");
    let root_cid = Cid::parse(&root).expect("parse encrypted root cid");

    let fetcher = Fetcher::new(FetchConfig::default());
    let target = resolve_info_target(&store, &fetcher, &root_cid, Some("root.json"))
        .await
        .expect("resolve info target");

    assert!(
        target.key.is_some(),
        "resolved file cid should preserve decrypt key"
    );

    let mut output = Vec::new();
    store
        .write_file_by_cid_to_writer(&target, &mut output)
        .expect("stream decrypted file");
    assert_eq!(output, expected);
}

#[tokio::test]
async fn test_resolve_cat_target_cid_rejects_directories_without_path() {
    let tmp = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(HashtreeStore::new(tmp.path().join("store")).unwrap());

    let site_dir = tmp.path().join("site");
    std::fs::create_dir_all(&site_dir).unwrap();
    std::fs::write(site_dir.join("index.html"), "<html></html>").unwrap();

    let root = store
        .upload_dir_encrypted_with_options(&site_dir, true)
        .expect("upload encrypted dir");
    let resolved = ResolvedCid {
        cid: Cid::parse(&root).expect("parse encrypted root cid"),
        path: None,
        author_blossom_servers: Vec::new(),
    };

    let fetcher = Fetcher::new(FetchConfig::default());
    let err = resolve_cat_target_cid(&fetcher, &store, &resolved)
        .await
        .expect_err("catting a directory should fail");
    assert!(err.to_string().contains("Cannot cat a directory"));
}

#[tokio::test]
async fn test_pin_published_repo_indexes_named_ref_and_unpins_stored_root() {
    let tmp = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(HashtreeStore::new(tmp.path().join("store")).unwrap());

    let first_dir = tmp.path().join("repo-v1");
    std::fs::create_dir_all(&first_dir).unwrap();
    std::fs::write(first_dir.join("README.md"), "version one\n").unwrap();
    let first_root = store
        .upload_dir_with_options(&first_dir, true)
        .expect("upload first repo root");
    let first_cid = Cid::parse(&first_root).expect("parse first root cid");
    store.unpin(&first_cid.hash).expect("clear upload auto-pin");

    let second_dir = tmp.path().join("repo-v2");
    std::fs::create_dir_all(&second_dir).unwrap();
    std::fs::write(second_dir.join("README.md"), "version two\n").unwrap();
    let second_root = store
        .upload_dir_with_options(&second_dir, true)
        .expect("upload second repo root");
    let second_cid = Cid::parse(&second_root).expect("parse second root cid");
    store
        .unpin(&second_cid.hash)
        .expect("clear upload auto-pin");

    let keys = Keys::generate();
    let npub = NostrToBech32::to_bech32(&keys.public_key()).expect("encode npub");
    let pubkey_hex = hex::encode(keys.public_key().to_bytes());
    let repo_target = format!("{npub}/repo");

    store
        .set_cached_root(
            &pubkey_hex,
            "repo",
            &hex::encode(first_cid.hash),
            None,
            "public",
            1,
        )
        .expect("cache first root");

    let resolved = resolve_cid_input_with_opts(
        &repo_target,
        &ResolveOptions {
            data_dir: Some(tmp.path().join("store")),
            relays: Some(Vec::new()),
            ..ResolveOptions::default()
        },
    )
    .await
    .expect("resolve cached repo target");

    let fetcher = Fetcher::new(FetchConfig::default());
    let pinned = pin_input_target(&store, &fetcher, &repo_target, &resolved)
        .await
        .expect("pin published repo");

    assert_eq!(pinned.hash, first_cid.hash);
    assert!(store.is_pinned(&first_cid.hash).expect("first root pinned"));
    assert_eq!(
        store
            .get_tree_ref(&repo_target)
            .expect("stored tree ref lookup"),
        Some(first_cid.hash)
    );
    assert_eq!(
        store.list_pinned_refs().expect("list pinned refs"),
        vec![repo_target.clone()]
    );
    assert_eq!(
        store.list_pins_with_names().expect("list pins")[0].name,
        repo_target
    );

    store
        .set_cached_root(
            &pubkey_hex,
            "repo",
            &hex::encode(second_cid.hash),
            None,
            "public",
            2,
        )
        .expect("cache newer root");

    let stored_hash = stored_published_pin_hash(store.as_ref(), &repo_target)
        .expect("stored published pin lookup")
        .expect("stored published root");
    assert_eq!(stored_hash, first_cid.hash);

    store
        .unpin(&stored_hash)
        .expect("unpin stored published root");
    store
        .remove_pinned_ref(&repo_target)
        .expect("remove pinned ref");
    assert!(
        !store
            .is_pinned(&first_cid.hash)
            .expect("first root pin status"),
        "unpin should remove the originally pinned root even after the cached mutable ref changes"
    );
    assert!(
        !store
            .is_pinned(&second_cid.hash)
            .expect("second root pin status"),
        "newer cached root should not be touched by unpinning the stored ref"
    );
    assert!(
        store
            .list_pinned_refs()
            .expect("list pinned refs")
            .is_empty(),
        "unpinned published refs should be removed from the live pinned-ref set"
    );
}

#[test]
fn test_cli_parses_paid_commands() {
    use super::args::PaidCommands;
    let paid = |args: &[&str]| match Cli::parse_from(args.iter().copied()).command {
        Commands::Paid { command } => command,
        _ => panic!("expected a paid command"),
    };
    assert!(matches!(
        paid(&["htree", "paid", "status"]),
        PaidCommands::Status { addr: None }
    ));
    match paid(&["htree", "paid", "status", "--addr", "127.0.0.1:9090"]) {
        PaidCommands::Status { addr } => assert_eq!(addr.as_deref(), Some("127.0.0.1:9090")),
        _ => panic!("expected paid status"),
    }
    match paid(&["htree", "paid", "clear-block", "archive"]) {
        PaidCommands::ClearBlock { provider } => assert_eq!(provider, "archive"),
        _ => panic!("expected paid clear-block"),
    }
    assert!(matches!(
        paid(&["htree", "paid", "settle"]),
        PaidCommands::Settle
    ));
    assert!(Cli::try_parse_from(["htree", "paid", "clear-block"]).is_err());
}

#[test]
fn test_cli_parses_issue_and_pr_commands() {
    use super::args::{IssueCommands, IssueListState, PrCommands, PrListState};

    match Cli::parse_from([
        "htree",
        "issue",
        "list",
        "origin",
        "--state",
        "all",
        "--label",
        "bug",
        "--relay",
        "wss://temp.iris.to",
        "--json",
    ])
    .command
    {
        Commands::Issue {
            command:
                IssueCommands::List {
                    repo,
                    state,
                    label,
                    relays,
                    max_distance,
                    all,
                    json,
                },
        } => {
            assert_eq!(repo.as_deref(), Some("origin"));
            assert_eq!(state, IssueListState::All);
            assert_eq!(label.as_deref(), Some("bug"));
            assert_eq!(relays, vec!["wss://temp.iris.to"]);
            assert_eq!(max_distance, None);
            assert!(!all);
            assert!(json);
        }
        _ => panic!("expected issue list"),
    }

    match Cli::parse_from(["htree", "issue", "view", "3da81b56ad8b", "--json"]).command {
        Commands::Issue {
            command:
                IssueCommands::View {
                    id,
                    repo,
                    relays,
                    max_distance,
                    all,
                    json,
                },
        } => {
            assert_eq!(id, "3da81b56ad8b");
            assert_eq!(repo, None);
            assert!(relays.is_empty());
            assert_eq!(max_distance, None);
            assert!(!all);
            assert!(json);
        }
        _ => panic!("expected issue view"),
    }

    match Cli::parse_from([
        "htree",
        "issue",
        "create",
        "--title",
        "Bug",
        "--description",
        "Body",
        "--label",
        "bug",
        "--label",
        "git",
        "--json",
    ])
    .command
    {
        Commands::Issue {
            command:
                IssueCommands::Create {
                    repo,
                    title,
                    description,
                    labels,
                    json,
                    ..
                },
        } => {
            assert_eq!(repo, None);
            assert_eq!(title, "Bug");
            assert_eq!(description.as_deref(), Some("Body"));
            assert_eq!(labels, vec!["bug", "git"]);
            assert!(json);
        }
        _ => panic!("expected issue create"),
    }

    match Cli::parse_from([
        "htree",
        "issue",
        "comment",
        "3da81b56ad8b",
        "--body",
        "Fixed",
    ])
    .command
    {
        Commands::Issue {
            command: IssueCommands::Comment { id, body, .. },
        } => {
            assert_eq!(id, "3da81b56ad8b");
            assert_eq!(body, "Fixed");
        }
        _ => panic!("expected issue comment"),
    }

    assert!(matches!(
        Cli::parse_from([
            "htree",
            "issue",
            "resolve",
            "3da81b56ad8b",
            "--reason",
            "Fixed"
        ])
        .command,
        Commands::Issue {
            command: IssueCommands::Resolve { .. }
        }
    ));
    assert!(matches!(
        Cli::parse_from(["htree", "issue", "close", "3da81b56ad8b"]).command,
        Commands::Issue {
            command: IssueCommands::Close { .. }
        }
    ));
    assert!(matches!(
        Cli::parse_from(["htree", "issue", "reopen", "3da81b56ad8b"]).command,
        Commands::Issue {
            command: IssueCommands::Reopen { .. }
        }
    ));

    match Cli::parse_from([
        "htree",
        "pr",
        "list",
        "--state",
        "all",
        "--relay",
        "wss://temp.iris.to",
        "--json",
    ])
    .command
    {
        Commands::Pr {
            command:
                PrCommands::List {
                    state,
                    relays,
                    json,
                    ..
                },
        } => {
            assert_eq!(state, PrListState::All);
            assert_eq!(relays, vec!["wss://temp.iris.to"]);
            assert!(json);
        }
        _ => panic!("expected pr list"),
    }

    match Cli::parse_from(["htree", "pr", "view", "abcdef123456", "--json"]).command {
        Commands::Pr {
            command: PrCommands::View { id, json, .. },
        } => {
            assert_eq!(id, "abcdef123456");
            assert!(json);
        }
        _ => panic!("expected pr view"),
    }

    match Cli::parse_from(["htree", "pr", "comment", "abcdef123456", "-b", "LGTM"]).command {
        Commands::Pr {
            command: PrCommands::Comment { id, body, .. },
        } => {
            assert_eq!(id, "abcdef123456");
            assert_eq!(body, "LGTM");
        }
        _ => panic!("expected pr comment"),
    }

    match Cli::parse_from([
        "htree",
        "pr",
        "merge",
        "abcdef123456",
        "--merge-commit",
        "0123456789abcdef0123456789abcdef01234567",
        "--reason",
        "Applied on master",
        "--json",
    ])
    .command
    {
        Commands::Pr {
            command:
                PrCommands::Merge {
                    id,
                    merge_commit,
                    reason,
                    json,
                    ..
                },
        } => {
            assert_eq!(id, "abcdef123456");
            assert_eq!(
                merge_commit.as_deref(),
                Some("0123456789abcdef0123456789abcdef01234567")
            );
            assert_eq!(reason.as_deref(), Some("Applied on master"));
            assert!(json);
        }
        _ => panic!("expected pr merge"),
    }
    assert!(matches!(
        Cli::parse_from(["htree", "pr", "apply", "abcdef123456"]).command,
        Commands::Pr {
            command: PrCommands::Merge { .. }
        }
    ));
    assert!(matches!(
        Cli::parse_from([
            "htree",
            "pr",
            "close",
            "abcdef123456",
            "--reason",
            "Superseded"
        ])
        .command,
        Commands::Pr {
            command: PrCommands::Close { .. }
        }
    ));
    assert!(matches!(
        Cli::parse_from(["htree", "pr", "reopen", "abcdef123456"]).command,
        Commands::Pr {
            command: PrCommands::Reopen { .. }
        }
    ));
    assert!(matches!(
        Cli::parse_from(["htree", "pr", "draft", "abcdef123456"]).command,
        Commands::Pr {
            command: PrCommands::Draft { .. }
        }
    ));

    match Cli::parse_from(["htree", "pr", "list", "--max-distance", "2"]).command {
        Commands::Pr {
            command: PrCommands::List {
                max_distance, all, ..
            },
        } => {
            assert_eq!(max_distance, Some(2));
            assert!(!all);
        }
        _ => panic!("expected pr list --max-distance"),
    }

    match Cli::parse_from(["htree", "issue", "view", "3da81b56ad8b", "--all"]).command {
        Commands::Issue {
            command: IssueCommands::View {
                max_distance, all, ..
            },
        } => {
            assert_eq!(max_distance, None);
            assert!(all);
        }
        _ => panic!("expected issue view --all"),
    }

    assert!(Cli::try_parse_from(["htree", "pr", "list", "--max-distance", "2", "--all"]).is_err());
    assert!(
        Cli::try_parse_from(["htree", "issue", "list", "--max-distance", "1", "--all"]).is_err()
    );
}

#[test]
fn test_cli_parses_storage_buckets_grants_and_leases() {
    use super::args::{GrantCommands, LeaseCommands, StorageCommands};
    let storage = |args: &[&str]| match Cli::parse_from(args.iter().copied()).command {
        Commands::Storage { command } => command.0,
        _ => panic!("expected a storage command"),
    };
    assert!(matches!(
        storage(&["htree", "storage", "buckets", "--json"]),
        StorageCommands::Buckets { json: true }
    ));
    match storage(&[
        "htree",
        "storage",
        "grant",
        "issue",
        "--npub",
        "0000000000000000000000000000000000000000000000000000000000000001",
        "--quota-bytes",
        "1048576",
        "--bucket",
        "hosted",
        "--term-secs",
        "3600",
    ]) {
        StorageCommands::Grant {
            command:
                GrantCommands::Issue {
                    quota_bytes,
                    bucket,
                    term_secs,
                    ..
                },
        } => {
            assert_eq!(quota_bytes, 1_048_576);
            assert_eq!(bucket, "hosted");
            assert_eq!(term_secs, Some(3_600));
        }
        _ => panic!("expected storage grant issue"),
    }
    assert!(matches!(
        storage(&["htree", "storage", "grant", "sweep"]),
        StorageCommands::Grant {
            command: GrantCommands::Sweep
        }
    ));
    match storage(&[
        "htree",
        "storage",
        "lease",
        "buy",
        "http://127.0.0.1:8080",
        "--plan",
        "starter",
        "--max-fee-sat",
        "2",
    ]) {
        StorageCommands::Lease {
            command:
                LeaseCommands::Buy {
                    server,
                    plan,
                    max_fee_sat,
                    ..
                },
        } => {
            assert_eq!(server, "http://127.0.0.1:8080");
            assert_eq!(plan, "starter");
            assert_eq!(max_fee_sat, 2);
        }
        _ => panic!("expected storage lease buy"),
    }
    match storage(&[
        "htree",
        "storage",
        "lease",
        "renew",
        "http://127.0.0.1:8080",
        "--grant-id",
        "grant-1",
        "--plan",
        "starter",
    ]) {
        StorageCommands::Lease {
            command: LeaseCommands::Renew { grant_id, plan, .. },
        } => {
            assert_eq!(grant_id, "grant-1");
            assert_eq!(plan, "starter");
        }
        _ => panic!("expected storage lease renew"),
    }
}

#[test]
fn test_format_daemon_status_includes_buckets_and_leases() {
    let status = serde_json::json!({
        "status": "running",
        "storage": {
            "total_dags": 4,
            "pinned_dags": 1,
            "total_bytes": 4096,
            "buckets": {
                "buckets": [{"name": "cache"}, {"name": "hosted"}],
                "grants": [{"grant_id": "g1"}],
                "stores": [{
                    "store_id": "primary",
                    "allocated_grant_bytes": 1048576,
                    "available_sellable_bytes": 2097152
                }]
            },
            "leases": {
                "enabled": true,
                "provider_id": "node-1",
                "plans": [{"plan_id": "starter"}]
            }
        }
    });
    let rendered = format_daemon_status(&status, true);
    assert!(rendered.contains("Buckets: 2 (1 grants)"));
    assert!(rendered.contains("Store primary:"));
    assert!(rendered.contains("Storage leases: enabled (provider node-1, 1 plans)"));
}

#[test]
fn test_cli_parses_blossom_list_and_publish_commands() {
    let cli = Cli::parse_from([
        "htree",
        "blossom",
        "list",
        "npub1example",
        "--relays",
        "wss://relay.example.com",
        "--timeout-secs",
        "8",
    ]);
    match cli.command {
        Commands::Blossom {
            command:
                BlossomCommands::List {
                    author,
                    relays,
                    timeout_secs,
                },
        } => {
            assert_eq!(author.as_deref(), Some("npub1example"));
            assert_eq!(relays.as_deref(), Some("wss://relay.example.com"));
            assert_eq!(timeout_secs, 8);
        }
        _ => panic!("expected blossom list command"),
    }

    let cli = Cli::parse_from([
        "htree",
        "blossom",
        "publish",
        "https://img.sprovoost.nl",
        "https://cdn.iris.to",
        "--replace",
        "--dry-run",
    ]);
    match cli.command {
        Commands::Blossom {
            command:
                BlossomCommands::Publish {
                    servers,
                    replace,
                    dry_run,
                    relays,
                    timeout_secs,
                },
        } => {
            assert_eq!(
                servers,
                vec![
                    "https://img.sprovoost.nl".to_string(),
                    "https://cdn.iris.to".to_string()
                ]
            );
            assert!(replace);
            assert!(dry_run);
            assert_eq!(relays, None);
            assert_eq!(timeout_secs, 3);
        }
        _ => panic!("expected blossom publish command"),
    }
}

#[test]
fn test_select_publish_server_inputs_prefers_explicit_otherwise_write_servers() {
    let mut config = hashtree_cli::Config::default();
    config.blossom.write_servers = vec!["https://img.sprovoost.nl".to_string()];
    config.blossom.read_servers = vec!["https://blossom.primal.net".to_string()];

    assert_eq!(
        select_publish_server_inputs(&[], &config),
        vec!["https://img.sprovoost.nl".to_string()]
    );
    assert_eq!(
        select_publish_server_inputs(&["https://custom.example.com".to_string()], &config),
        vec!["https://custom.example.com".to_string()]
    );
}

#[test]
fn test_cli_parses_ci_and_pr_merge_ci_gate() {
    use super::args::{CiCommands, CiTrustFloorArg, PrCommands};

    match Cli::parse_from([
        "htree",
        "ci",
        "status",
        "deadbeef",
        "--relay",
        "wss://relay.ngit.dev",
        "--require-ci-trust",
        "maintainer-directed",
        "--json",
    ])
    .command
    {
        Commands::Ci {
            command:
                CiCommands::Status {
                    target,
                    relays,
                    require_ci_trust,
                    json,
                    ..
                },
        } => {
            assert_eq!(target.as_deref(), Some("deadbeef"));
            assert_eq!(relays, vec!["wss://relay.ngit.dev".to_string()]);
            assert_eq!(require_ci_trust, Some(CiTrustFloorArg::MaintainerDirected));
            assert!(json);
        }
        _ => panic!("expected ci status"),
    }

    match Cli::parse_from(["htree", "ci", "inspect", "nevent1example", "--json"]).command {
        Commands::Ci {
            command: CiCommands::Inspect { target, json, .. },
        } => {
            assert_eq!(target, "nevent1example");
            assert!(json);
        }
        _ => panic!("expected ci inspect"),
    }

    match Cli::parse_from([
        "htree",
        "ci",
        "trigger",
        ".ngit/act/workflows/ci.yml",
        "--commit",
        "0123456789abcdef0123456789abcdef01234567",
        "--ref",
        "refs/heads/master",
        "--coordinator",
        "npub1coord",
        "--json",
    ])
    .command
    {
        Commands::Ci {
            command:
                CiCommands::Trigger {
                    workflow,
                    commit,
                    git_ref,
                    coordinator,
                    json,
                    ..
                },
        } => {
            assert_eq!(workflow, ".ngit/act/workflows/ci.yml");
            assert_eq!(
                commit.as_deref(),
                Some("0123456789abcdef0123456789abcdef01234567")
            );
            assert_eq!(git_ref.as_deref(), Some("refs/heads/master"));
            assert_eq!(coordinator.as_deref(), Some("npub1coord"));
            assert!(json);
        }
        _ => panic!("expected ci trigger"),
    }

    match Cli::parse_from([
        "htree",
        "pr",
        "merge",
        "abcdef123456",
        "--require-ci",
        "--require-ci-trust",
        "seen-in-your-network",
    ])
    .command
    {
        Commands::Pr {
            command:
                PrCommands::Merge {
                    id,
                    require_ci,
                    require_ci_trust,
                    ..
                },
        } => {
            assert_eq!(id, "abcdef123456");
            assert!(require_ci);
            assert_eq!(require_ci_trust, Some(CiTrustFloorArg::Network));
        }
        _ => panic!("expected pr merge with CI gate"),
    }
}
