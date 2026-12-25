use anyhow::{bail, Context, Result};
use clap::Parser;
use hashtree_cli::config::{ensure_keys_string, parse_npub};
use hashtree_cli::{
    Config, FetchConfig, FetchProgress, Fetcher, HashtreeStore, NostrKeys, NostrResolverConfig,
    NostrRootResolver, NostrToBech32, RootResolver, PRIORITY_OTHER,
};
use hashtree_core::{from_hex, Cid, HashTree, HashTreeConfig, HashTreeError, NHashData};
use std::collections::HashSet;
use std::future::Future;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::add::{run_add, AddOptions};
use super::args::{
    BlossomCommands, Cli, Commands, MirrorCommands, NostrIndexCommands, PoolCommands, PwaCommands,
    ReleaseCommands, StorageCommands, UserCommands,
};
use super::blossom::{list_blossom_servers, publish_blossom_servers, push_to_blossom};
use super::cashu_delegate::run_cashu_helper;
use super::daemonize::{format_daemon_status, reload_daemon, stop_daemon};
use super::deferred_subcommand::DeferredSubcommand;
use super::lists::{follow_user, list_following, list_muted, mute_user, update_profile};
#[cfg(feature = "fuse")]
use super::mount::{mount_fuse, MountFuseOptions};
#[cfg(feature = "fuse")]
use super::mount_registry::list_active_mounts;
#[cfg(feature = "fuse")]
use super::mount_target::{
    prepare_explicit_mountpoint, reject_local_mount_target, ExplicitMountpointDisposition,
};
use super::mounts::print_active_mounts;
use super::peers::list_peers;
use super::pwa::run_export;
use super::release::{publish_release_version, ReleasePublishOptions};
use super::resolve::{
    parse_published_target, resolve_cid_input, resolve_cid_input_with_opts, split_link_key,
    ResolveOptions, ResolvedCid,
};
use super::storage_stats::print_storage_inventory;
use super::user;
use super::util::format_bytes;
#[cfg(feature = "fuse")]
use std::io;
#[cfg(feature = "fuse")]
use std::process::Command;

pub(crate) const ALLOW_ROOT_DAEMON_ENV: &str = "HTREE_ALLOW_ROOT_DAEMON";

/// The startup line for the authenticated web UI. The login link carries the
/// credential, so it is shown only on a terminal; output captured by a service
/// manager or a file gets the address and where the credential is stored.
pub(crate) fn web_ui_line(
    bind_address: &str,
    username: &str,
    password: &str,
    cookie_path: &Path,
    interactive: bool,
) -> String {
    if interactive {
        format!("Web UI: http://{bind_address}/#{username}:{password}")
    } else {
        format!(
            "Web UI: http://{bind_address} (credentials in {})",
            cookie_path.display()
        )
    }
}

pub(crate) fn root_daemon_override_enabled(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return false;
    };
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    !matches!(
        value.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

#[cfg(unix)]
fn ensure_daemon_not_root() -> Result<()> {
    let allow_root = std::env::var(ALLOW_ROOT_DAEMON_ENV).ok();
    if unsafe { libc::geteuid() } == 0 && !root_daemon_override_enabled(allow_root.as_deref()) {
        bail!(
            "Refusing to run htree daemon as root. Run it under a dedicated user, \
             for example systemd User=hashtree, or set {ALLOW_ROOT_DAEMON_ENV}=1 \
             for an intentional test/container root daemon."
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_daemon_not_root() -> Result<()> {
    Ok(())
}

#[cfg(feature = "fuse")]
pub(crate) fn find_existing_active_mount<'a>(
    mounts: &'a [super::mount_registry::ActiveMount],
    mountpoint: &std::path::Path,
) -> Option<&'a super::mount_registry::ActiveMount> {
    mounts.iter().find(|mount| mount.mountpoint == mountpoint)
}

#[cfg(feature = "fuse")]
pub(crate) fn should_warn_for_temporary_mountpoint(path: &std::path::Path) -> bool {
    let temp_root = std::env::temp_dir();
    path.starts_with(&temp_root)
        || path.starts_with(std::path::Path::new("/tmp"))
        || path.starts_with(std::path::Path::new("/private/tmp"))
}

#[cfg(feature = "fuse")]
pub(crate) fn is_stale_mount_io_error(error: &io::Error) -> bool {
    error.raw_os_error() == Some(6)
}

#[cfg(feature = "fuse")]
fn probe_mountpoint(path: &std::path::Path) -> io::Result<()> {
    let mut entries = std::fs::read_dir(path)?;
    if let Some(entry) = entries.next() {
        entry?;
    }
    Ok(())
}

#[cfg(feature = "fuse")]
fn clear_stale_mountpoint(path: &std::path::Path) -> Result<bool> {
    let probe_error = match probe_mountpoint(path) {
        Ok(()) => return Ok(false),
        Err(error) if is_stale_mount_io_error(&error) => error,
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to access {}", path.display()))
        }
    };

    let umount = Command::new("umount").arg(path).status();
    let unmounted = matches!(umount, Ok(status) if status.success());

    let diskutil_unmounted = if unmounted {
        true
    } else {
        matches!(
            Command::new("diskutil")
                .args(["unmount", "force"])
                .arg(path)
                .status(),
            Ok(status) if status.success()
        )
    };

    if !diskutil_unmounted {
        return Err(probe_error).with_context(|| {
            format!(
                "Detected stale mountpoint at {} but automatic unmount failed",
                path.display()
            )
        });
    }

    match probe_mountpoint(path) {
        Ok(()) => Ok(true),
        Err(error) if is_stale_mount_io_error(&error) => Err(error).with_context(|| {
            format!(
                "Detected stale mountpoint at {} but it is still not accessible after unmount",
                path.display()
            )
        }),
        Err(error) => Err(error).with_context(|| {
            format!(
                "Failed to verify recovered mountpoint {} after unmount",
                path.display()
            )
        }),
    }
}

fn normalized_pin_label(input: &str) -> String {
    input
        .strip_prefix("htree://")
        .unwrap_or(input)
        .split('#')
        .next()
        .unwrap_or(input)
        .split('?')
        .next()
        .unwrap_or(input)
        .trim_matches('/')
        .to_string()
}

fn ensure_supported_pin_target(input: &str) -> Result<()> {
    let normalized = normalized_pin_label(input);
    if normalized.starts_with("npub1") && !normalized.contains('/') {
        anyhow::bail!("Author-wide mirroring is a mirror policy. Use `htree mirror add <npub>`.");
    }
    Ok(())
}

async fn resolve_cid_input_for_pin(input: &str, data_dir: &Path) -> Result<ResolvedCid> {
    let opts = ResolveOptions {
        data_dir: Some(data_dir.to_path_buf()),
        ..ResolveOptions::default()
    };
    resolve_cid_input_with_opts(input, &opts).await
}

fn pinned_ref_key_for_input(input: &str) -> Option<String> {
    let parsed_target = parse_published_target(input)?;
    if parsed_target.path.is_some() {
        return None;
    }
    Some(parsed_target.resolver_key())
}

pub(crate) fn stored_published_pin_hash(
    store: &HashtreeStore,
    input: &str,
) -> Result<Option<[u8; 32]>> {
    let Some(ref_key) = pinned_ref_key_for_input(input) else {
        return Ok(None);
    };
    store.get_tree_ref(&ref_key)
}

pub(crate) async fn pin_input_target(
    store: &Arc<HashtreeStore>,
    fetcher: &Fetcher,
    input: &str,
    resolved: &ResolvedCid,
) -> Result<Cid> {
    let target_cid = resolve_load_target_cid(fetcher, store, resolved, None).await?;
    let normalized_input = normalized_pin_label(input);
    let parsed_target = parse_published_target(input);

    let (owner, name, ref_key) = if let Some(parsed_target) = parsed_target.as_ref() {
        let name = parsed_target
            .path
            .as_deref()
            .map(|path| format!("{}/{}", parsed_target.tree_name, path))
            .unwrap_or_else(|| parsed_target.tree_name.clone());
        let ref_key = parsed_target
            .path
            .is_none()
            .then(|| parsed_target.resolver_key());
        (parsed_target.npub.clone(), Some(name), ref_key)
    } else {
        ("pinned".to_string(), Some(normalized_input), None)
    };

    store.pin(&target_cid.hash)?;
    store.index_tree(
        &target_cid.hash,
        &owner,
        name.as_deref(),
        PRIORITY_OTHER,
        ref_key.as_deref(),
    )?;
    if let Some(ref_key) = ref_key.as_deref() {
        store.add_pinned_ref(ref_key)?;
    }

    if let Some(parsed_target) = parsed_target.as_ref() {
        let pubkey_hex = hex::encode(parse_npub(&parsed_target.npub)?);
        let root_hash = hashtree_core::to_hex(&resolved.cid.hash);
        let root_key = resolved.cid.key.map(hex::encode);
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        store.set_cached_root(
            &pubkey_hex,
            &parsed_target.tree_name,
            &root_hash,
            root_key.as_deref(),
            "public",
            updated_at,
        )?;
    }

    if let Err(error) = store.evict_if_needed() {
        tracing::warn!("Post-pin eviction check failed: {}", error);
    }

    Ok(target_cid)
}

pub(crate) fn should_spawn_background_update(cli: &Cli) -> bool {
    if matches!(
        cli.command,
        Commands::Torrent { .. } | Commands::User { .. }
    ) {
        return false;
    }
    if matches!(&cli.command, Commands::Update { .. } | Commands::BgCheck) {
        return false;
    }
    let skip_nostr_index = match &cli.command {
        Commands::NostrIndex { command } => match command.0.as_ref() {
            #[cfg(feature = "ops")]
            NostrIndexCommands::RepairBulkProjectionProfiles { .. }
            | NostrIndexCommands::RepairBulkProjectionEventBlobs { .. } => true,
            NostrIndexCommands::RepairId { .. }
            | NostrIndexCommands::PruneAuthors { .. }
            | NostrIndexCommands::AppendForward { .. }
            | NostrIndexCommands::Sync { .. } => true,
            _ => false,
        },
        _ => false,
    };
    let skip_pool = match &cli.command {
        Commands::Storage {
            command: DeferredSubcommand(StorageCommands::Pool { command }),
        } => match command {
            #[cfg(feature = "ops")]
            PoolCommands::MigrateLmdb { .. } | PoolCommands::LaunchMigrateLmdbV3(_) => true,
            PoolCommands::ExportMirrorRecovery { .. } | PoolCommands::RebuildFromMirror { .. } => {
                true
            }
            _ => false,
        },
        _ => false,
    };
    !skip_nostr_index && !skip_pool
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RuntimeTier {
    Sync,
    CurrentThread,
    MultiThread { max_default_workers: Option<usize> },
}

pub(crate) enum CommandExecution {
    Sync(Box<dyn FnOnce() -> Result<()>>),
    CurrentThread(futures::future::LocalBoxFuture<'static, Result<()>>),
    MultiThread {
        max_default_workers: Option<usize>,
        future: futures::future::LocalBoxFuture<'static, Result<()>>,
    },
}

pub(crate) fn runtime_tier_for_command(command: &Commands) -> RuntimeTier {
    match command {
        Commands::User {
            command: None | Some(UserCommands::List { .. } | UserCommands::Add { .. }),
            ..
        }
        | Commands::Add {
            only_hash: true, ..
        }
        | Commands::Stop { .. }
        | Commands::Reload { .. }
        | Commands::Pins
        | Commands::Gc
        | Commands::Mounts { .. }
        | Commands::Mirror { .. }
        | Commands::Cashu { .. } => RuntimeTier::Sync,
        Commands::User {
            command: Some(UserCommands::SignerSocket { .. }),
            ..
        }
        | Commands::Status { .. }
        | Commands::Peer { .. }
        | Commands::Update { .. }
        | Commands::BgCheck
        | Commands::Install { .. }
        | Commands::Profile { .. }
        | Commands::Follow { .. }
        | Commands::Unfollow { .. }
        | Commands::Following
        | Commands::Mute { .. }
        | Commands::Unmute { .. }
        | Commands::Muted
        | Commands::Blossom { .. } => RuntimeTier::CurrentThread,
        Commands::Start { .. }
        | Commands::Torrent { .. }
        | Commands::NostrIndex { .. }
        | Commands::Socialgraph { .. }
        | Commands::Paid { .. } => RuntimeTier::MultiThread {
            max_default_workers: None,
        },
        #[cfg(feature = "fuse")]
        Commands::Mount { .. } => RuntimeTier::MultiThread {
            max_default_workers: None,
        },
        _ => RuntimeTier::MultiThread {
            max_default_workers: Some(4),
        },
    }
}

pub(crate) fn run() -> Result<CommandExecution> {
    // Initialize tracing (respects RUST_LOG env var)
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    // Clap can silently override a global option given again on a subcommand.
    if std::env::args_os()
        .skip(1)
        .take_while(|arg| arg != "--")
        .filter(|arg| arg == "--as" || arg.as_encoded_bytes().starts_with(b"--as="))
        .nth(1)
        .is_some()
    {
        bail!("Specify --as only once");
    }
    let mut cli = Cli::parse();
    user::select_signer(&mut cli)?;

    // Get data_dir early to avoid borrow issues in match arms
    let data_dir = cli.data_dir();

    if matches!(cli.command, Commands::Start { .. }) {
        ensure_daemon_not_root()?;
    }

    // Background self-update flow:
    //   1) Print any pending notification from the previous bg check.
    //   2) If interval elapsed, fork a detached child that writes a fresh
    //      result. Detached so it survives short commands like `htree user`.
    // Skipped for `htree update` (user already has it covered) and the
    // internal `__bg_check` subcommand itself (don't recursively fork). The
    // profile repair also skips it: its pinned, single-writer recovery
    // boundary must not create a concurrent process before locks and
    // authority checks are established.
    if should_spawn_background_update(&cli) {
        super::update::print_cached_update_notification(&data_dir);
        super::update::spawn_detached_bg_check(&data_dir);
    }

    // `add --local` tunes the store through environment variables. Set them
    // here, before the runtime starts any other thread.
    if let Commands::Add { local: true, .. } = &cli.command {
        super::add::apply_local_add_env(&data_dir);
    }

    let tier = runtime_tier_for_command(&cli.command);
    if tier == RuntimeTier::Sync {
        return Ok(CommandExecution::Sync(Box::new(move || {
            run_sync_command(cli, data_dir)
        })));
    }

    // Install rustls crypto provider (required for TLS connections)
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Parse before constructing the selected command future to keep those stack
    // frames separate.
    let future = run_command(cli, data_dir);
    Ok(match tier {
        RuntimeTier::Sync => unreachable!(),
        RuntimeTier::CurrentThread => CommandExecution::CurrentThread(future),
        RuntimeTier::MultiThread {
            max_default_workers,
        } => CommandExecution::MultiThread {
            max_default_workers,
            future,
        },
    })
}

fn run_sync_command(cli: Cli, data_dir: PathBuf) -> Result<()> {
    match cli.command {
        Commands::User { command, identity } => user::run_sync(command, identity),
        Commands::Add {
            path,
            only_hash,
            unencrypted,
            legacy_keys,
            compress,
            no_ignore,
            publish,
            chunk_size,
            local,
            cache,
        } => super::add::run_add_only_hash(
            path,
            AddOptions {
                only_hash,
                unencrypted,
                no_ignore,
                publish,
                chunk_size,
                local,
                cache,
                legacy_keys,
                compress,
            },
        ),
        Commands::Stop { pid_file } => stop_daemon(pid_file.as_ref()),
        Commands::Reload { pid_file } => reload_daemon(pid_file.as_ref()),
        Commands::Mounts { json } => print_active_mounts(&data_dir, json),
        Commands::Cashu { command } => run_cashu_helper(&data_dir, &command),
        Commands::Pins => {
            let store = HashtreeStore::new(&data_dir)?;
            let pins = store.list_pins_with_names()?;
            if pins.is_empty() {
                println!("No pinned CIDs");
            } else {
                println!("Pinned items ({}):", pins.len());
                for pin in pins {
                    let icon = if pin.is_directory { "dir" } else { "file" };
                    println!(
                        "  [{}] {} - {} ({})",
                        icon,
                        pin.name,
                        format_bytes(pin.size_bytes),
                        pin.cid
                    );
                }
            }
            Ok(())
        }
        Commands::Gc => {
            let store = HashtreeStore::new(&data_dir)?;
            println!("Running garbage collection...");
            let gc_stats = store.gc()?;
            println!("Deleted {} DAGs", gc_stats.deleted_dags);
            println!(
                "Freed {} bytes ({:.2} KB)",
                gc_stats.freed_bytes,
                gc_stats.freed_bytes as f64 / 1024.0
            );
            Ok(())
        }
        Commands::Mirror { command } => match command {
            MirrorCommands::Add { npub } => {
                parse_npub(&npub).context("Invalid npub")?;
                let store = HashtreeStore::new(&data_dir)?;
                if store.add_tracked_author(&npub)? {
                    println!("Mirroring author: {}", npub);
                } else {
                    println!("Already mirroring author: {}", npub);
                }
                Ok(())
            }
            MirrorCommands::Rm { npub } => {
                parse_npub(&npub).context("Invalid npub")?;
                let store = HashtreeStore::new(&data_dir)?;
                if store.remove_tracked_author(&npub)? {
                    println!("Stopped mirroring author: {}", npub);
                } else {
                    println!("Not mirroring author: {}", npub);
                }
                Ok(())
            }
            MirrorCommands::Ls => {
                let store = HashtreeStore::new(&data_dir)?;
                let authors = store.list_tracked_authors()?;
                if authors.is_empty() {
                    println!("No mirrored authors");
                } else {
                    println!("Mirrored authors ({}):", authors.len());
                    for npub in authors {
                        println!("  {}", npub);
                    }
                }
                Ok(())
            }
        },
        _ => unreachable!("non-sync command routed to run_sync_command"),
    }
}

// Give each selected command its own poll frame, so daemon startup does not
// reserve stack storage for every inactive command.
macro_rules! command_future {
    ($body:expr) => {
        Box::pin(async move {
            $body;
            Ok(())
        })
    };
}

fn run_command(
    cli: Cli,
    data_dir: PathBuf,
) -> futures::future::LocalBoxFuture<'static, Result<()>> {
    match cli.command {
        Commands::Torrent { command } => command_future!({
            super::torrent::run(data_dir, command).await?;
        }),
        Commands::Start {
            addr,
            relays: relays_override,
            mode: mode_override,
            daemon,
            log_file,
            pid_file,
        } => command_future!({
            super::start::run(super::start::StartOptions {
                cli_data_dir: cli.data_dir.clone(),
                addr,
                relays_override,
                mode_override,
                daemon,
                log_file,
                pid_file,
            })
            .await?;
        }),
        #[cfg(feature = "fuse")]
        Commands::Mount {
            target,
            mountpoint,
            visibility,
            link_key,
            private,
            relays,
            allow_other,
        } => command_future!({
            let current_dir = std::env::current_dir()?;
            reject_local_mount_target(&target, &current_dir)
                .context("Failed to validate mount target")?;

            let mountpoint = if let Some(path) = mountpoint {
                let path = if path.is_relative() {
                    current_dir.join(path)
                } else {
                    path
                };

                if should_warn_for_temporary_mountpoint(&path) {
                    eprintln!(
                        "warning: mounting under {} may be less reliable for long-lived published mounts; prefer a persistent path under your home directory",
                        std::env::temp_dir().display()
                    );
                }
                if path.exists() && clear_stale_mountpoint(&path)? {
                    eprintln!("Recovered stale mountpoint at {}", path.display());
                }
                let active_mounts = list_active_mounts(&data_dir)?;
                if let Some(existing) = find_existing_active_mount(&active_mounts, &path) {
                    println!("already mounted {}", path.display());
                    println!("  target: {}", existing.target);
                    println!("  cid: {}", existing.mounted_cid);
                    if let Some(published) = existing.published_key.as_deref() {
                        println!("  published: {}", published);
                    }
                    return Ok(());
                }

                match prepare_explicit_mountpoint(&path)? {
                    ExplicitMountpointDisposition::CreateDir => {
                        std::fs::create_dir(&path).with_context(|| {
                            format!("Failed to create mountpoint {}", path.display())
                        })?;
                    }
                    ExplicitMountpointDisposition::UseExistingEmptyDir => {}
                }

                Some(path)
            } else {
                None
            };

            mount_fuse(
                target,
                mountpoint,
                data_dir,
                MountFuseOptions {
                    visibility,
                    link_key,
                    private,
                    relays,
                    allow_other,
                },
            )
            .await?;
        }),
        Commands::Mounts { json } => command_future!({
            print_active_mounts(&data_dir, json)?;
        }),
        Commands::Add {
            path,
            only_hash,
            unencrypted,
            no_ignore,
            publish,
            chunk_size,
            local,
            cache,
            legacy_keys,
            compress,
        } => command_future!({
            run_add(
                data_dir.clone(),
                path,
                AddOptions {
                    only_hash,
                    unencrypted,
                    no_ignore,
                    publish,
                    chunk_size,
                    local,
                    cache,
                    legacy_keys,
                    compress,
                },
            )
            .await?
        }),
        Commands::Pwa { command } => command_future!(match command {
            PwaCommands::Export { url, json } => run_export(data_dir.clone(), url, json).await?,
        }),
        Commands::Load { cid: cid_input } => command_future!({
            let resolved = resolve_cid_input(&cid_input).await?;
            let store = Arc::new(HashtreeStore::new(&data_dir)?);
            let fetcher = Fetcher::new(FetchConfig::default())
                .with_additional_read_servers(&resolved.author_blossom_servers);
            let progress = Arc::new(FetchProgress::new());
            let target_cid = run_with_fetch_progress("Loading", Arc::clone(&progress), async {
                resolve_load_target_cid(&fetcher, &store, &resolved, Some(progress.as_ref())).await
            })
            .await?;
            ensure_loaded_target_present(&store, &target_cid)?;

            let fetched = progress.snapshot();
            if fetched.chunks_fetched > 0 {
                println!(
                    "Loaded {} into local storage ({})",
                    format_cid_for_display(&target_cid),
                    format_fetch_summary(fetched)
                );
            } else {
                println!(
                    "Already available locally: {}",
                    format_cid_for_display(&target_cid)
                );
            }
        }),
        Commands::Get {
            cid: cid_input,
            output,
            non_interactive,
            link_key,
        } => command_future!({
            use hashtree_core::{to_hex, Cid};

            // Resolve to Cid (raw bytes, no hex conversion needed for nhash)
            let (input, link_key) = split_link_key(&cid_input, link_key.as_deref())?;
            let target =
                super::discovery::target(&input, false, non_interactive, &data_dir).await?;
            let resolved = super::resolve::resolve_get_input(&target, link_key).await?;
            let cid = resolved.cid.clone();

            let store = Arc::new(HashtreeStore::new(&data_dir)?);
            let fetcher = Fetcher::new(FetchConfig::default())
                .with_additional_read_servers(&resolved.author_blossom_servers);
            let progress = Arc::new(FetchProgress::new());
            let target_cid = run_with_fetch_progress("Fetching", Arc::clone(&progress), async {
                resolve_load_target_cid(&fetcher, &store, &resolved, Some(progress.as_ref())).await
            })
            .await?;
            ensure_loaded_target_present(&store, &target_cid)?;

            // Check if it's a directory
            let listing = store.get_directory_listing_by_cid(&cid)?;

            fn validate_safe_entry_name(name: &str) -> Result<&str> {
                if name.is_empty()
                    || name == "."
                    || name == ".."
                    || name.contains(['/', '\\', '\0'])
                {
                    anyhow::bail!("Refusing unsafe path segment in tree entry: {:?}", name);
                }
                let mut components = std::path::Path::new(name).components();
                match (components.next(), components.next()) {
                    (Some(std::path::Component::Normal(_)), None) => Ok(name),
                    _ => anyhow::bail!("Refusing unsafe path segment in tree entry: {:?}", name),
                }
            }

            // Handle path: nhash/path/to/file.ext
            if let Some(path) = resolved.path.as_deref() {
                let out_path = match output {
                    Some(explicit) => explicit,
                    None => {
                        let filename = path.rsplit('/').next().unwrap_or(path);
                        PathBuf::from(validate_safe_entry_name(filename)?)
                    }
                };

                store.write_file_by_cid(&target_cid, &out_path)?;
                println!("{} -> {}", to_hex(&target_cid.hash), out_path.display());
            } else if listing.is_some() {
                // It's a directory - create it and download contents
                let hash_hex = to_hex(&cid.hash);
                let out_dir = output.unwrap_or_else(|| PathBuf::from(&hash_hex));
                std::fs::create_dir_all(&out_dir)?;

                async fn download_dir(
                    store: &Arc<HashtreeStore>,
                    cid: &Cid,
                    dir: &std::path::Path,
                ) -> Result<()> {
                    // Get listing
                    let listing = store.get_directory_listing_by_cid(cid)?;
                    if let Some(listing) = listing {
                        for entry in listing.entries {
                            let safe_name = validate_safe_entry_name(&entry.name)?;
                            let entry_path = dir.join(safe_name);
                            let entry_cid = Cid::parse(&entry.cid)
                                .map_err(|e| anyhow::anyhow!("Invalid CID: {}", e))?;
                            if entry.is_directory {
                                std::fs::create_dir_all(&entry_path)?;
                                Box::pin(download_dir(store, &entry_cid, &entry_path)).await?;
                            } else {
                                store.write_file_by_cid(&entry_cid, &entry_path)?;
                                println!("  {} -> {}", entry.cid, entry_path.display());
                            }
                        }
                    }
                    Ok(())
                }

                println!("Downloading directory to {}", out_dir.display());
                download_dir(&store, &cid, &out_dir).await?;
                println!("Done.");
            } else {
                // Try as a file - stream from store to output path with decryption support.
                let hash_hex = to_hex(&target_cid.hash);
                let out_path = output.unwrap_or_else(|| PathBuf::from(&hash_hex));
                store.write_file_by_cid(&target_cid, &out_path)?;
                println!("{} -> {}", hash_hex, out_path.display());
            }
        }),
        Commands::Search { query, git, wait } => command_future!({
            super::discovery::list(&query, git, wait, &data_dir).await?;
        }),
        Commands::Clone {
            repository,
            directory,
            non_interactive,
        } => command_future!({
            super::discovery::clone(&repository, directory, non_interactive, &data_dir).await?;
        }),
        Commands::Cat {
            cid: cid_input,
            link_key,
        } => command_future!({
            use std::io::Write;

            // Resolve npub/repo or htree:// URLs to CID
            let (input, link_key) = split_link_key(&cid_input, link_key.as_deref())?;
            let opts = ResolveOptions {
                link_key,
                relays: Config::load()
                    .ok()
                    .map(|config| config.nostr.active_relays()),
                ..ResolveOptions::default()
            };
            let resolved = resolve_cid_input_with_opts(&input, &opts).await?;

            let store = Arc::new(HashtreeStore::new(&data_dir)?);
            let fetcher = Fetcher::new(FetchConfig::default())
                .with_additional_read_servers(&resolved.author_blossom_servers);
            let target_cid = resolve_cat_target_cid(&fetcher, &store, &resolved).await?;
            let mut stdout = std::io::stdout().lock();
            store.write_file_by_cid_to_writer(&target_cid, &mut stdout)?;
            stdout.flush()?;
        }),
        Commands::Pins => command_future!({
            let store = HashtreeStore::new(&data_dir)?;
            let pins = store.list_pins_with_names()?;
            if pins.is_empty() {
                println!("No pinned CIDs");
            } else {
                println!("Pinned items ({}):", pins.len());
                for pin in pins {
                    let icon = if pin.is_directory { "dir" } else { "file" };
                    println!(
                        "  [{}] {} - {} ({})",
                        icon,
                        pin.name,
                        format_bytes(pin.size_bytes),
                        pin.cid
                    );
                }
            }
        }),
        Commands::Pin { cid: cid_input } => command_future!({
            ensure_supported_pin_target(&cid_input)?;
            let resolved = resolve_cid_input_for_pin(&cid_input, &data_dir).await?;
            let store = Arc::new(HashtreeStore::new(&data_dir)?);
            let fetcher = Fetcher::new(FetchConfig::default());
            let pinned = pin_input_target(&store, &fetcher, &cid_input, &resolved).await?;
            println!("Pinned: {}", format_cid_for_display(&pinned));
        }),
        Commands::Unpin { cid: cid_input } => command_future!({
            ensure_supported_pin_target(&cid_input)?;
            let store = HashtreeStore::new(&data_dir)?;
            if let Some(hash) = stored_published_pin_hash(&store, &cid_input)? {
                store.unpin(&hash)?;
                if let Some(ref_key) = pinned_ref_key_for_input(&cid_input) {
                    store.remove_pinned_ref(&ref_key)?;
                }
                println!("Unpinned: {}", hashtree_core::to_hex(&hash));
            } else {
                let resolved = resolve_cid_input_for_pin(&cid_input, &data_dir).await?;
                let store = Arc::new(store);
                let fetcher = Fetcher::new(FetchConfig::default());
                let target = resolve_load_target_cid(&fetcher, &store, &resolved, None).await?;
                store.unpin(&target.hash)?;
                if let Some(ref_key) = pinned_ref_key_for_input(&cid_input) {
                    store.remove_pinned_ref(&ref_key)?;
                }
                println!("Unpinned: {}", format_cid_for_display(&target));
            }
        }),
        Commands::Mirror { command } => command_future!(match command {
            MirrorCommands::Add { npub } => {
                parse_npub(&npub).context("Invalid npub")?;
                let store = HashtreeStore::new(&data_dir)?;
                if store.add_tracked_author(&npub)? {
                    println!("Mirroring author: {}", npub);
                } else {
                    println!("Already mirroring author: {}", npub);
                }
            }
            MirrorCommands::Rm { npub } => {
                parse_npub(&npub).context("Invalid npub")?;
                let store = HashtreeStore::new(&data_dir)?;
                if store.remove_tracked_author(&npub)? {
                    println!("Stopped mirroring author: {}", npub);
                } else {
                    println!("Not mirroring author: {}", npub);
                }
            }
            MirrorCommands::Ls => {
                let store = HashtreeStore::new(&data_dir)?;
                let authors = store.list_tracked_authors()?;
                if authors.is_empty() {
                    println!("No mirrored authors");
                } else {
                    println!("Mirrored authors ({}):", authors.len());
                    for npub in authors {
                        println!("  {}", npub);
                    }
                }
            }
        }),
        Commands::NostrIndex { command } => command_future!({
            super::nostr_index::run(data_dir, *command.0).await?;
        }),
        Commands::Info { cid: cid_input } => command_future!({
            // Resolve npub/repo or htree:// URLs to CID
            let resolved = resolve_cid_input(&cid_input).await?;
            let store = Arc::new(HashtreeStore::new(&data_dir)?);
            let fetcher = Fetcher::new(FetchConfig::default());
            let target_cid =
                resolve_info_target(&store, &fetcher, &resolved.cid, resolved.path.as_deref())
                    .await?;

            if !print_info_for_cid(&store, &target_cid).await? {
                println!("Hash not found: {}", format_cid_for_display(&target_cid));
            }
        }),
        Commands::Stats { addr } => command_future!({
            let store = HashtreeStore::new(&data_dir)?;
            let stats = store.get_storage_stats()?;
            println!("Storage Statistics:");
            println!("  Stored objects: {}", stats.total_dags);
            println!("  Pinned items: {}", stats.pinned_dags);
            println!("  Total size: {}", format_bytes(stats.total_bytes));
            print_storage_inventory(&store, &data_dir)?;
            if let Some(status) = fetch_daemon_status_quietly(&addr).await {
                print_network_stats(&status);
            }
        }),
        Commands::Status { addr } => command_future!({
            let url = format!("http://{}/api/status", addr);
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()
                .context("Failed to build HTTP client")?;
            match client.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let status: serde_json::Value = resp.json().await?;
                    println!("{}", format_daemon_status(&status, true));
                }
                Ok(resp) => {
                    eprintln!("Daemon returned error: {}", resp.status());
                }
                Err(err) if err.is_timeout() => {
                    eprintln!(
                        "Daemon at {} did not respond before the status timeout",
                        addr
                    );
                    eprintln!("Check daemon logs or try again after load subsides");
                }
                Err(_) => {
                    eprintln!("Daemon not running at {}", addr);
                    eprintln!("Start with: htree start");
                }
            }
        }),
        Commands::Stop { pid_file } => command_future!({
            stop_daemon(pid_file.as_ref())?;
        }),
        Commands::Reload { pid_file } => command_future!({
            reload_daemon(pid_file.as_ref())?;
        }),
        Commands::Gc => command_future!({
            let store = HashtreeStore::new(&data_dir)?;
            println!("Running garbage collection...");
            let gc_stats = store.gc()?;
            println!("Deleted {} DAGs", gc_stats.deleted_dags);
            println!(
                "Freed {} bytes ({:.2} KB)",
                gc_stats.freed_bytes,
                gc_stats.freed_bytes as f64 / 1024.0
            );
        }),
        Commands::User { command, identity } => command_future!({
            user::run(command, identity).await?;
        }),
        Commands::Publish {
            ref_name,
            hash,
            key,
        } => command_future!({
            use hashtree_core::{from_hex, Cid, ObjectKey};

            // Load config for relay list
            let config = Config::load()?;

            // Ensure nsec exists (generate if needed)
            let (nsec_str, was_generated) = ensure_keys_string()?;

            // Create Keys using nostr-sdk's version
            let keys = NostrKeys::parse(&nsec_str).context("Failed to parse nsec")?;
            let npub =
                NostrToBech32::to_bech32(&keys.public_key()).context("Failed to encode npub")?;

            if was_generated {
                println!("Identity: {} (new)", npub);
            }

            // Parse hash and optional key
            let hash_bytes = from_hex(&hash).context("Invalid hash (expected hex)")?;
            let key_bytes = key
                .as_ref()
                .map(|k| ObjectKey::from_hex(k))
                .transpose()
                .map_err(|e| anyhow::anyhow!("Invalid key: {}", e))?;

            let cid = Cid {
                hash: hash_bytes,
                key: key_bytes,
            };

            // Create resolver config with secret key for publishing
            let resolver_config = NostrResolverConfig {
                relays: config.nostr.relays.clone(),
                resolve_timeout: Duration::from_secs(5),
                secret_key: Some(keys),
            };

            // Create resolver
            let resolver = NostrRootResolver::new(resolver_config)
                .await
                .context("Failed to create Nostr resolver")?;

            // Build Nostr key: "npub.../ref_name"
            let nostr_key = format!("{}/{}", npub, ref_name);

            // Publish
            match resolver.publish(&nostr_key, &cid).await {
                Ok(true) => {
                    println!("Published: {}", nostr_key);
                    println!("  hash: {}", hash);
                    if let Some(k) = key {
                        println!("  key:  {}", k);
                    }
                }
                Ok(false) => {
                    eprintln!("Publish failed: no relay accepted the event");
                    std::process::exit(1);
                }
                Err(e) => {
                    eprintln!("Publish failed: {}", e);
                    std::process::exit(1);
                }
            }

            // Clean up
            let _ = resolver.stop().await;
        }),
        Commands::Release { command } => command_future!(match command {
            ReleaseCommands::Publish {
                tree_name,
                version_path,
                cid,
                expected_root,
                draft,
                local,
                legacy_keys,
            } => {
                let published = publish_release_version(
                    &data_dir,
                    &tree_name,
                    &version_path,
                    &cid,
                    ReleasePublishOptions {
                        local,
                        draft,
                        expected_root,
                        legacy_keys,
                    },
                )
                .await?;

                println!(
                    "Published release: htree://{}/{}/{}",
                    published.npub, published.tree_name, published.version_path
                );
                println!("Release tree root: {}", published.root);
                if let Some(latest_path) = published.latest_path {
                    println!(
                        "Latest release:    htree://{}/{}/{}",
                        published.npub, published.tree_name, latest_path
                    );
                }
                if let Some(draft_path) = published.draft_path {
                    println!(
                        "Draft release:     htree://{}/{}/{}",
                        published.npub, published.tree_name, draft_path
                    );
                }
            }
        }),
        Commands::Install {
            reference,
            to,
            check,
            download_only,
            current_version,
            target,
            manifest_path,
            kind,
            executable,
            archive_entry,
            only_if_newer,
        } => command_future!({
            super::update::run_install(
                &data_dir,
                reference,
                to,
                check,
                download_only,
                current_version,
                target,
                manifest_path,
                kind,
                executable,
                archive_entry,
                only_if_newer,
            )
            .await?;
        }),
        Commands::Update { check, force } => command_future!({
            super::update::run_self_update(&data_dir, check, force).await?;
        }),
        Commands::BgCheck => command_future!({
            super::update::run_bg_check(&data_dir).await?;
        }),
        Commands::Follow { npub } => command_future!({
            follow_user(&data_dir, &npub, true).await?;
        }),
        Commands::Unfollow { npub } => command_future!({
            follow_user(&data_dir, &npub, false).await?;
        }),
        Commands::Mute { npub, reason } => command_future!({
            mute_user(&data_dir, &npub, reason.as_deref(), true).await?;
        }),
        Commands::Unmute { npub } => command_future!({
            mute_user(&data_dir, &npub, None, false).await?;
        }),
        Commands::Following => command_future!({
            list_following(&data_dir).await?;
        }),
        Commands::Muted => command_future!({
            list_muted(&data_dir).await?;
        }),
        Commands::Socialgraph { command } => command_future!({
            super::socialgraph::run(data_dir, command.0).await?;
        }),
        Commands::Profile {
            name,
            about,
            picture,
        } => command_future!({
            update_profile(name, about, picture).await?;
        }),
        Commands::Push {
            cid: cid_input,
            server,
            force,
            shallow,
            previous_root,
        } => command_future!({
            // Resolve npub/repo or htree:// URLs to CID
            let resolved = resolve_cid_input(&cid_input).await?;
            let cid = resolved.cid.to_string();
            let previous = match previous_root {
                Some(input) => Some(resolve_cid_input(&input).await?.cid.to_string()),
                None => None,
            };
            push_to_blossom(&data_dir, &cid, server, force, shallow, previous.as_deref()).await?;
        }),
        Commands::Blossom { command } => command_future!({
            match command {
                BlossomCommands::List {
                    author,
                    relays,
                    timeout_secs,
                } => {
                    list_blossom_servers(author.as_deref(), relays.as_deref(), timeout_secs)
                        .await?;
                }
                BlossomCommands::Publish {
                    servers,
                    replace,
                    dry_run,
                    relays,
                    timeout_secs,
                } => {
                    publish_blossom_servers(
                        &servers,
                        replace,
                        dry_run,
                        relays.as_deref(),
                        timeout_secs,
                    )
                    .await?;
                }
            }
        }),
        Commands::Storage { command } => command_future!({
            super::storage_cmd::run(cli.data_dir.clone(), command.0).await?;
        }),
        Commands::Peer { addr } => command_future!({
            list_peers(&addr).await?;
        }),
        Commands::Cashu { command } => command_future!({
            run_cashu_helper(&data_dir, &command)?;
        }),
        Commands::Paid { command } => command_future!({
            super::paid::run(command, cli.data_dir.clone()).await?;
        }),
        Commands::Pr { command } => command_future!({
            super::pr::run(&data_dir, command).await?;
        }),
        Commands::Issue { command } => command_future!({
            super::issue::run(&data_dir, command).await?;
        }),
        Commands::Ci { command } => command_future!({
            super::ci::run(&data_dir, command).await?;
        }),
        Commands::Repos { owner } => command_future!({
            super::repos::list_repos(owner.as_deref()).await?;
        }),
    }
}

pub(crate) fn format_cid_for_display(cid: &Cid) -> String {
    hashtree_core::nhash_encode_full(&NHashData {
        hash: cid.hash,
        decrypt_key: cid.key,
    })
    .unwrap_or_else(|_| cid.to_string())
}

pub(crate) async fn resolve_load_target_cid(
    fetcher: &Fetcher,
    store: &Arc<HashtreeStore>,
    resolved: &ResolvedCid,
    progress: Option<&FetchProgress>,
) -> Result<Cid> {
    let cid = resolved.cid.clone();
    if let Some(path) = resolved.path.as_deref() {
        if cid_is_directory_with_fetch(fetcher, store, &cid).await? {
            let resolved_cid = resolve_path_with_fetch(fetcher, store, &cid, path)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Path not found in directory: {}", path))?;
            fetcher
                .fetch_cid_tree_with_progress(store, &resolved_cid, progress)
                .await?;
            return Ok(resolved_cid);
        }

        fetcher
            .fetch_cid_tree_with_progress(store, &cid, progress)
            .await?;
        return Ok(cid);
    }

    fetcher
        .fetch_cid_tree_with_progress(store, &cid, progress)
        .await?;
    Ok(cid)
}

pub(crate) async fn resolve_cat_target_cid(
    fetcher: &Fetcher,
    store: &Arc<HashtreeStore>,
    resolved: &ResolvedCid,
) -> Result<Cid> {
    let cid = resolved.cid.clone();
    if let Some(path) = resolved.path.as_deref() {
        if cid_is_directory_with_fetch(fetcher, store, &cid).await? {
            let resolved_cid = resolve_path_with_fetch(fetcher, store, &cid, path)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Path not found in directory: {}", path))?;
            fetcher.fetch_cid_tree(store, &resolved_cid).await?;
            return Ok(resolved_cid);
        }

        fetcher.fetch_cid_tree(store, &cid).await?;
        return Ok(cid);
    }

    if cid_is_directory_with_fetch(fetcher, store, &cid).await? {
        anyhow::bail!("Cannot cat a directory; specify a file path or use `htree get`");
    }

    fetcher.fetch_cid_tree(store, &cid).await?;
    Ok(cid)
}

fn ensure_loaded_target_present(store: &HashtreeStore, cid: &Cid) -> Result<()> {
    if store.get_chunk(&cid.hash)?.is_some() {
        return Ok(());
    }
    anyhow::bail!("Hash not found: {}", format_cid_for_display(cid));
}

pub(crate) async fn resolve_info_target(
    store: &Arc<HashtreeStore>,
    fetcher: &Fetcher,
    root_cid: &Cid,
    path: Option<&str>,
) -> Result<Cid> {
    let Some(path) = path else {
        ensure_root_chunk_loaded(fetcher, store, root_cid).await?;
        return Ok(root_cid.clone());
    };

    if !cid_is_directory_with_fetch(fetcher, store, root_cid).await? {
        return Ok(root_cid.clone());
    }

    let target_cid = resolve_path_with_fetch(fetcher, store, root_cid, path)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Path not found in directory: {}", path))?;

    ensure_root_chunk_loaded(fetcher, store, &target_cid).await?;
    Ok(target_cid)
}

async fn ensure_root_chunk_loaded(
    fetcher: &Fetcher,
    store: &Arc<HashtreeStore>,
    cid: &Cid,
) -> Result<()> {
    fetcher
        .fetch_chunk_with_store(store, &cid.hash)
        .await
        .with_context(|| format!("Failed to fetch {}", format_cid_for_display(cid)))?;
    Ok(())
}

async fn fetch_missing_chunk(
    fetcher: &Fetcher,
    store: &Arc<HashtreeStore>,
    missing: &str,
    seen_missing: &mut HashSet<String>,
) -> Result<()> {
    if !seen_missing.insert(missing.to_string()) {
        anyhow::bail!("Repeated missing chunk {}", missing);
    }
    let hash =
        from_hex(missing).with_context(|| format!("Invalid missing chunk hash {}", missing))?;
    fetcher
        .fetch_chunk_with_store(store, &hash)
        .await
        .with_context(|| format!("Failed to fetch missing chunk {}", missing))?;
    Ok(())
}

async fn cid_is_directory_with_fetch(
    fetcher: &Fetcher,
    store: &Arc<HashtreeStore>,
    cid: &Cid,
) -> Result<bool> {
    ensure_root_chunk_loaded(fetcher, store, cid).await?;
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let mut seen_missing = HashSet::new();

    loop {
        match tree.is_dir(cid).await {
            Ok(is_directory) => return Ok(is_directory),
            Err(HashTreeError::MissingChunk(missing)) => {
                fetch_missing_chunk(fetcher, store, &missing, &mut seen_missing).await?;
            }
            Err(error) => {
                return Err(anyhow::anyhow!("Failed to inspect directory: {}", error));
            }
        }
    }
}

async fn resolve_path_with_fetch(
    fetcher: &Fetcher,
    store: &Arc<HashtreeStore>,
    cid: &Cid,
    path: &str,
) -> Result<Option<Cid>> {
    ensure_root_chunk_loaded(fetcher, store, cid).await?;
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let mut seen_missing = HashSet::new();

    loop {
        match tree.resolve_path(cid, path).await {
            Ok(resolved) => return Ok(resolved),
            Err(HashTreeError::MissingChunk(missing)) => {
                fetch_missing_chunk(fetcher, store, &missing, &mut seen_missing).await?;
            }
            Err(error) => {
                return Err(anyhow::anyhow!("Failed to resolve path: {}", error));
            }
        }
    }
}

async fn run_with_fetch_progress<T, F>(
    label: &'static str,
    progress: Arc<FetchProgress>,
    future: F,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    if !std::io::stderr().is_terminal() {
        return future.await;
    }

    let done = Arc::new(AtomicBool::new(false));
    let outcome = Arc::new(AtomicU8::new(0));
    let progress_task =
        spawn_fetch_progress_task(label, progress, Arc::clone(&done), Arc::clone(&outcome));
    let result = future.await;
    outcome.store(if result.is_ok() { 1 } else { 2 }, Ordering::Relaxed);
    done.store(true, Ordering::Relaxed);
    let _ = progress_task.await;
    result
}

fn spawn_fetch_progress_task(
    label: &'static str,
    progress: Arc<FetchProgress>,
    done: Arc<AtomicBool>,
    outcome: Arc<AtomicU8>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(200));
        let start = tokio::time::Instant::now();
        let mut shown = false;
        let mut previous_line_len = 0usize;
        let mut last_report_second = None;

        loop {
            interval.tick().await;
            let elapsed = start.elapsed();
            let snapshot = progress.snapshot();

            if done.load(Ordering::Relaxed) {
                if shown {
                    let status = match outcome.load(Ordering::Relaxed) {
                        2 => "stopped",
                        _ => "complete",
                    };
                    let final_line = format!(
                        "{} {}: {}",
                        label,
                        status,
                        format_fetch_progress_line(snapshot, elapsed)
                    );
                    print_progress_line(&final_line, &mut previous_line_len, true);
                }
                break;
            }

            if elapsed < Duration::from_secs(1) {
                continue;
            }

            let elapsed_seconds = elapsed.as_secs();
            if last_report_second == Some(elapsed_seconds) {
                continue;
            }
            last_report_second = Some(elapsed_seconds);
            shown = true;
            let line = format!(
                "{label}... {}",
                format_fetch_progress_line(snapshot, elapsed)
            );
            print_progress_line(&line, &mut previous_line_len, false);
        }
    })
}

fn print_progress_line(line: &str, previous_line_len: &mut usize, newline: bool) {
    let padding_len = previous_line_len.saturating_sub(line.len());
    let padding = " ".repeat(padding_len);
    if newline {
        eprintln!("\r{line}{padding}");
    } else {
        eprint!("\r{line}{padding}");
        let _ = std::io::stderr().flush();
    }
    *previous_line_len = line.len();
}

fn format_fetch_progress_line(
    snapshot: hashtree_cli::FetchProgressSnapshot,
    elapsed: Duration,
) -> String {
    if snapshot.chunks_fetched == 0 {
        return format!("waiting for data ({})", format_duration_compact(elapsed));
    }
    format!(
        "{} fetched in {}",
        format_fetch_summary(snapshot),
        format_duration_compact(elapsed)
    )
}

fn format_fetch_summary(snapshot: hashtree_cli::FetchProgressSnapshot) -> String {
    let chunk_label = if snapshot.chunks_fetched == 1 {
        "chunk"
    } else {
        "chunks"
    };
    format!(
        "{} {} ({})",
        snapshot.chunks_fetched,
        chunk_label,
        format_bytes(snapshot.bytes_fetched)
    )
}

async fn fetch_daemon_status_quietly(addr: &str) -> Option<serde_json::Value> {
    let url = format!("http://{}/api/status", addr);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(700))
        .build()
        .ok()?;
    let response = client.get(&url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

fn status_u64(status: &serde_json::Value, section: &str, key: &str) -> u64 {
    status
        .get(section)
        .and_then(|value| value.get(key))
        .and_then(|value| value.as_u64())
        .unwrap_or(0)
}

fn print_network_stats(status: &serde_json::Value) {
    let mesh_enabled = status
        .get("mesh")
        .and_then(|mesh| mesh.get("enabled"))
        .and_then(|enabled| enabled.as_bool())
        .unwrap_or(false);
    let relay_enabled = status
        .get("relay")
        .and_then(|relay| relay.get("enabled"))
        .and_then(|enabled| enabled.as_bool())
        .unwrap_or(false);
    if !mesh_enabled && !relay_enabled {
        return;
    }

    let mesh_sent = status_u64(status, "mesh", "bytes_sent");
    let mesh_received = status_u64(status, "mesh", "bytes_received");
    let relay_sent = status_u64(status, "relay", "bytes_sent");
    let relay_received = status_u64(status, "relay", "bytes_received");

    println!();
    println!("Network:");
    if mesh_enabled {
        let total_peers = status_u64(status, "mesh", "total_peers");
        let connected = status_u64(status, "mesh", "connected");
        println!("  Peers: {connected}/{total_peers} connected");
    }
    let uptime = status
        .get("uptime_seconds")
        .and_then(|value| value.as_u64())
        .map(|seconds| {
            format!(
                " (uptime {})",
                format_duration_compact(Duration::from_secs(seconds))
            )
        })
        .unwrap_or_default();
    println!(
        "  Traffic since daemon start{}: up {}, down {}",
        uptime,
        format_bytes(mesh_sent.saturating_add(relay_sent)),
        format_bytes(mesh_received.saturating_add(relay_received))
    );
    if mesh_enabled {
        println!(
            "  Mesh traffic: up {}, down {}",
            format_bytes(mesh_sent),
            format_bytes(mesh_received)
        );
    }
    if relay_enabled {
        println!(
            "  Relay traffic: up {}, down {}",
            format_bytes(relay_sent),
            format_bytes(relay_received)
        );
    }
}

fn format_duration_compact(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 60 {
        return format!("{}m{:02}s", seconds / 60, seconds % 60);
    }
    if seconds > 0 {
        return format!("{seconds}s");
    }
    format!("{}ms", duration.as_millis())
}

async fn print_info_for_cid(store: &Arc<HashtreeStore>, cid: &Cid) -> Result<bool> {
    use hashtree_core::to_hex;

    if store.get_chunk(&cid.hash)?.is_none() {
        return Ok(false);
    }

    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let total_size = tree
        .get_size_cid(cid)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to get size: {}", e))?;
    let is_directory = tree
        .is_dir(cid)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to inspect directory: {}", e))?;
    let node = if is_directory {
        tree.get_directory_node(cid)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get directory node: {}", e))?
    } else {
        tree.get_node(cid)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get tree node: {}", e))?
    };

    println!("Hash: {}", format_cid_for_display(cid));
    println!("Pinned: {}", store.is_pinned(&cid.hash)?);
    println!("Total size: {} bytes", total_size);

    if is_directory {
        println!("Directory: true");
        let entries = tree
            .list_directory(cid)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list directory: {}", e))?;
        println!("\nDirectory contents:");
        for entry in entries {
            let type_str = if entry.link_type.is_tree() {
                "dir"
            } else {
                "file"
            };
            let entry_cid = Cid {
                hash: entry.hash,
                key: entry.key,
            };
            println!(
                "  [{}] {} -> {} ({} bytes)",
                type_str,
                entry.name,
                format_cid_for_display(&entry_cid),
                entry.size
            );
        }
    } else if let Some(node) = &node {
        let is_chunked = !node.links.is_empty();
        println!("Chunked: {}", is_chunked);

        if is_chunked {
            println!("Chunks: {}", node.links.len());
            println!("\nChunk details:");
            for (i, link) in node.links.iter().enumerate() {
                println!("  [{}] {} ({} bytes)", i, to_hex(&link.hash), link.size);
            }
        }
    } else {
        println!("Chunked: false");
    }

    if let Some(node) = node {
        println!("\nTree node info:");
        println!("  Links: {}", node.links.len());
        for (i, link) in node.links.iter().enumerate() {
            let name = link.name.as_deref().unwrap_or("<unnamed>");
            println!(
                "    [{}] {} -> {} ({} bytes)",
                i,
                name,
                to_hex(&link.hash),
                link.size
            );
        }
    }

    Ok(true)
}
