//! Single-binary continuous Nostr index sync daemon:
//! open relay subscriptions -> bounded verified in-memory buffer -> direct LMDB/pack
//! `NostrEventStore` commit (with optional NVMe read cache & B-tree compaction) ->
//! optional sampled `/blob/batch` HTTP verification -> optional signed kind-30064 root publication.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use hashtree_cli::{Config, HashtreeStore};
use hashtree_core::Cid;
use hashtree_nostr::{NostrEventStore, NostrEventStoreOptions, StoredNostrEvent};
use serde::{Deserialize, Serialize};

use super::catchup::compact_archive_before_commit;
use super::catchup::read_cache::{CatchupBackingStore, CatchupReadCache};
use super::{
    cid_to_nhash, parse_root_text, persist_json_atomic, CrawlStateLock, INDEX_DIR, LATEST_ROOT_FILE,
};

pub(in crate::app::nostr_index) mod hydrate;
pub(in crate::app::nostr_index) mod live_buffer;
pub(in crate::app::nostr_index) mod prune;
pub(in crate::app::nostr_index) mod publisher;
pub(in crate::app::nostr_index) mod verifier;

#[cfg(test)]
mod tests;

use hydrate::{
    HydrateConfig, ReferenceHydrator, DEFAULT_HYDRATE_MAX_TARGETS, DEFAULT_HYDRATE_TIMEOUT_SECS,
};
use live_buffer::{
    unix_now_secs, AuthorAllowlist, IntakeSignal, LiveRelayIntake, LiveSubscriptionConfig,
};
use prune::{SupersededNodePruner, DEFAULT_LIVE_PRUNE_GRACE_SECS};
use publisher::{load_publisher_keys, publish_root_pointer, PublishConfig, PublishedHead};
use verifier::{verify_published_root, VerifyReport};

const SYNC_STATE_VERSION: u32 = 1;
const DEFAULT_SYNC_STATE_FILE: &str = "sync-state.json";

#[derive(clap::Args, Debug, Clone)]
pub(crate) struct SyncArgs {
    /// Optional explicit starting root (nhash or hex). Defaults to saved sync state
    /// or `<data_dir>/nostr-index/latest-root.txt`.
    #[arg(long)]
    pub(crate) root: Option<String>,
    /// Allow starting from an empty index when no saved state or root exists.
    #[arg(long)]
    pub(crate) allow_empty_start: bool,
    /// Optional path to durable sync state JSON (defaults to `<data_dir>/nostr-index/sync-state.json`).
    #[arg(long)]
    pub(crate) state_file: Option<PathBuf>,
    /// Source Nostr relay to keep an open subscription on (repeatable, required).
    #[arg(long = "relay", required = true)]
    pub(crate) relays: Vec<String>,
    /// Optional newline-delimited author allowlist (plain lowercase 64-hex or `<pubkey>\t<distance>`).
    #[arg(long)]
    pub(crate) authors_file: Option<PathBuf>,
    /// Optional kind allowlist (repeatable). Omitted retains all durable public kinds
    /// (excluding ephemeral 20000..30000 and private/encrypted kinds).
    #[arg(long = "kind")]
    pub(crate) kinds: Vec<u16>,
    /// Initial `since` timestamp (Unix seconds) when no saved state exists.
    /// Defaults to `now - 3600`.
    #[arg(long)]
    pub(crate) since: Option<u64>,
    /// Overlap window (seconds) subtracted from last seen timestamp on restart.
    #[arg(long, default_value_t = 300)]
    pub(crate) overlap_secs: u64,
    /// Flush buffered events at least every N seconds when non-empty.
    #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub(crate) commit_interval_secs: u64,
    /// Flush immediately once this many unique verified events accumulate.
    #[arg(long, default_value_t = 1024)]
    pub(crate) commit_max_events: usize,
    /// Bounded intake channel capacity for live relay events.
    #[arg(long, default_value_t = 16_384)]
    pub(crate) max_buffer_events: usize,
    /// Max events per `NostrEventStore` projection batch.
    #[arg(long, default_value_t = 1024)]
    pub(crate) index_commit_batch_size: usize,
    /// In-memory immutable read cache budget in MiB (kept warm across commits).
    #[arg(long, default_value_t = 128, value_parser = clap::value_parser!(u16).range(0..=2048))]
    pub(crate) read_cache_mib: u16,
    /// Coalesce index projection writes below this MiB threshold (0 disables).
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u16).range(0..=2048))]
    pub(crate) index_write_buffer_mib: u16,
    /// Optional disposable 2-generation NVMe blob cache directory for Merkle tree nodes.
    #[arg(long, env = "HTREE_NVME_BLOB_CACHE_DIR")]
    pub(crate) nvme_blob_cache_dir: Option<PathBuf>,
    /// Total budget in GiB for `--nvme-blob-cache-dir` across both generations.
    #[arg(long, env = "HTREE_NVME_BLOB_CACHE_GIB", default_value_t = 96, value_parser = clap::value_parser!(u16).range(1..=2048))]
    pub(crate) nvme_blob_cache_gib: u16,
    /// Compact any index B-tree whose probed depth exceeds this threshold before commit (0 disables).
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=64))]
    pub(crate) compact_max_depth: u8,
    /// Physical free-space floor checked before local writes.
    #[arg(long, default_value_t = 10 * 1024 * 1024 * 1024u64)]
    pub(crate) min_free_bytes: u64,
    /// Optional public HTTP endpoint (e.g. `https://cdn.iris.to`) to verify newly
    /// committed roots via `POST /blob/batch` before publishing.
    #[arg(long)]
    pub(crate) verify_endpoint: Option<String>,
    /// Deterministic sample size of committed events verified via `--verify-endpoint`.
    #[arg(long, default_value_t = 64)]
    pub(crate) verify_sample_events: usize,
    /// Fixed canary event IDs (64-hex, repeatable) that must remain readable via `--verify-endpoint`.
    #[arg(long = "verify-canary-id")]
    pub(crate) verify_canary_ids: Vec<String>,
    /// Optional Nostr tree name (`d` tag) for signed kind-30064 root publication.
    #[arg(long)]
    pub(crate) tree_name: Option<String>,
    /// Relays for kind-30064 root publication (repeatable; defaults to `--relay` when `--tree-name` is set).
    #[arg(long = "publish-relay")]
    pub(crate) publish_relays: Vec<String>,
    /// Minimum independent relays that must confirm (`OK` + readback) a root announcement.
    #[arg(long, default_value_t = 1)]
    pub(crate) min_confirmed_relays: usize,
    /// Optional path to publisher secret key file (`nsec1...`). Defaults to `~/.hashtree/keys`.
    #[arg(long)]
    pub(crate) keys_file: Option<PathBuf>,
    /// Skip competing-head check on publish relays (default false = enforce competing-head safety).
    #[arg(long)]
    pub(crate) skip_competing_head_check: bool,
    /// Disable best-effort depth-1 hydration of quoted posts, reply parents,
    /// repost targets, and missing kind-0 profiles of hydrated authors.
    #[arg(long)]
    pub(crate) skip_quote_hydration: bool,
    /// Hard time budget (seconds) per commit batch for reference hydration.
    #[arg(long, default_value_t = DEFAULT_HYDRATE_TIMEOUT_SECS, value_parser = clap::value_parser!(u64).range(1..=60))]
    pub(crate) hydrate_timeout_secs: u64,
    /// Maximum missing referenced targets fetched per commit batch.
    #[arg(long, default_value_t = DEFAULT_HYDRATE_MAX_TARGETS)]
    pub(crate) hydrate_max_targets: usize,
    /// Delay (seconds) before reclaiming superseded copy-on-write B-tree nodes
    /// from the primary local store after a newer root is published (`0` disables).
    #[arg(long, default_value_t = DEFAULT_LIVE_PRUNE_GRACE_SECS, value_parser = clap::value_parser!(u64).range(0..=86_400))]
    pub(crate) prune_grace_secs: u64,
    /// Perform one bounded pass (wait for relay EOSE or `--once-timeout-secs`), commit/verify/publish, and exit.
    #[arg(long)]
    pub(crate) once: bool,
    /// Maximum seconds to wait for initial relay EOSE in `--once` mode.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=600))]
    pub(crate) once_timeout_secs: u64,
    /// Optional hard stop after N committed batches (omitted = run continuously until signal).
    #[arg(long)]
    pub(crate) max_commits: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SyncState {
    version: u32,
    root: Option<String>,
    last_event_created_at: u64,
    events_indexed: u64,
    #[serde(default)]
    events_hydrated: u64,
    commits: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_published: Option<PublishedHead>,
}

#[derive(Debug, Clone, Serialize)]
struct SyncRunSummary {
    format: &'static str,
    root: Option<String>,
    commits: u64,
    events_indexed: u64,
    events_hydrated: u64,
    last_event_created_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_verify: Option<VerifyReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_published: Option<PublishedHead>,
}

fn normalize_ws_relays(raw: Vec<String>, label: &str) -> Result<Vec<String>> {
    let mut relays = raw;
    relays.sort();
    relays.dedup();
    if relays.is_empty() {
        bail!("{label} must include at least one ws:// or wss:// URL");
    }
    for relay in &relays {
        let url = reqwest::Url::parse(relay).with_context(|| format!("invalid {label} URL"))?;
        if !matches!(url.scheme(), "ws" | "wss") || url.host_str().is_none() {
            bail!("{label} URLs must use ws:// or wss://");
        }
    }
    Ok(relays)
}

fn validate_canary_ids(ids: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(ids.len());
    let mut seen = BTreeSet::new();
    for id in ids {
        let lower = id.trim().to_ascii_lowercase();
        if lower.len() != 64
            || lower
                .bytes()
                .any(|b| !b.is_ascii_digit() && !(b'a'..=b'f').contains(&b))
        {
            bail!("--verify-canary-id must be a 64-character hex event ID");
        }
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    Ok(out)
}

fn write_latest_root_atomic(index_dir: &Path, root_text: &str) -> Result<()> {
    let target = index_dir.join(LATEST_ROOT_FILE);
    let tmp = index_dir.join(format!("{LATEST_ROOT_FILE}.tmp.{}", std::process::id()));
    std::fs::write(&tmp, format!("{root_text}\n"))
        .with_context(|| format!("write temporary latest root {}", tmp.display()))?;
    std::fs::rename(&tmp, &target)
        .with_context(|| format!("replace latest root {}", target.display()))?;
    Ok(())
}

fn resolve_initial_state(
    data_dir: &Path,
    state_file: &Path,
    args: &SyncArgs,
    now_secs: u64,
) -> Result<(SyncState, Option<Cid>)> {
    let saved = match std::fs::read(state_file) {
        Ok(bytes) => {
            let state: SyncState =
                serde_json::from_slice(&bytes).context("parse nostr-index sync state")?;
            if state.version != SYNC_STATE_VERSION {
                bail!("unsupported sync-state version {}", state.version);
            }
            Some(state)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).context("read nostr-index sync state"),
    };

    if let Some(state) = saved {
        let cid = state
            .root
            .as_deref()
            .map(parse_root_text)
            .transpose()
            .context("parse saved sync state root")?;
        return Ok((state, cid));
    }

    let explicit_or_latest = if let Some(root_str) = &args.root {
        Some(parse_root_text(root_str).context("parse --root")?)
    } else {
        let latest_file = data_dir.join(INDEX_DIR).join(LATEST_ROOT_FILE);
        match std::fs::read_to_string(&latest_file) {
            Ok(text) if !text.trim().is_empty() => {
                Some(parse_root_text(text.trim()).context("parse latest-root.txt")?)
            }
            Ok(_) => None,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err).context("read latest-root.txt"),
        }
    };

    if explicit_or_latest.is_none() && !args.allow_empty_start {
        bail!("no existing index root found; pass --root <nhash> or --allow-empty-start");
    }

    let root_text = explicit_or_latest.as_ref().map(cid_to_nhash).transpose()?;
    let default_since = args.since.unwrap_or_else(|| now_secs.saturating_sub(3600));
    let state = SyncState {
        version: SYNC_STATE_VERSION,
        root: root_text,
        last_event_created_at: default_since,
        events_indexed: 0,
        events_hydrated: 0,
        commits: 0,
        last_published: None,
    };
    Ok((state, explicit_or_latest))
}

pub(crate) async fn run(data_dir: PathBuf, args: SyncArgs) -> Result<()> {
    let summary = run_inner(data_dir, args).await?;
    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

async fn run_inner(data_dir: PathBuf, args: SyncArgs) -> Result<SyncRunSummary> {
    let config = Config::load().unwrap_or_default();
    let local_only = config.storage.s3.is_none();
    let index_dir = data_dir.join(INDEX_DIR);
    #[cfg(feature = "lmdb")]
    {
        let guard = hashtree_lmdb::PhysicalSpaceGuard::new(args.min_free_bytes)?;
        guard
            .create_dir_all(&index_dir)
            .with_context(|| guard.status())?;
    }
    #[cfg(not(feature = "lmdb"))]
    std::fs::create_dir_all(&index_dir)?;

    let store = Arc::new(
        HashtreeStore::with_catchup_physical_space(
            &data_dir,
            config.storage.s3.as_ref(),
            config.storage.max_size_gb * 1024 * 1024 * 1024,
            args.min_free_bytes,
        )
        .context("open local hashtree storage for sync")?,
    );
    run_with_store(data_dir, store, local_only, args).await
}

async fn run_with_store(
    data_dir: PathBuf,
    store: Arc<HashtreeStore>,
    local_only: bool,
    args: SyncArgs,
) -> Result<SyncRunSummary> {
    if !(1..=65_536).contains(&args.commit_max_events) {
        bail!("--commit-max-events must be in 1..=65536");
    }
    if !(64..=262_144).contains(&args.max_buffer_events) {
        bail!("--max-buffer-events must be in 64..=262144");
    }
    if !(1..=65_536).contains(&args.index_commit_batch_size) {
        bail!("--index-commit-batch-size must be in 1..=65536");
    }
    if !(1..=4_096).contains(&args.verify_sample_events) {
        bail!("--verify-sample-events must be in 1..=4096");
    }
    if !(1..=4_096).contains(&args.hydrate_max_targets) {
        bail!("--hydrate-max-targets must be in 1..=4096");
    }
    if !(1..=16).contains(&args.min_confirmed_relays) {
        bail!("--min-confirmed-relays must be in 1..=16");
    }
    if args.max_commits == Some(0) {
        bail!("--max-commits must be greater than zero");
    }
    let relays = normalize_ws_relays(args.relays.clone(), "sync source relay")?;
    let mut kinds = args.kinds.clone();
    kinds.sort();
    kinds.dedup();
    if kinds.iter().any(|k| (20_000..30_000).contains(k)) {
        bail!("sync cannot retain ephemeral kinds (20000..30000)");
    }
    let authors = args
        .authors_file
        .as_deref()
        .map(AuthorAllowlist::load)
        .transpose()?;
    let canary_ids = validate_canary_ids(&args.verify_canary_ids)?;
    if let Some(endpoint) = &args.verify_endpoint {
        let _ = verifier::HttpVerifyStore::new(endpoint)?;
    }

    let publish_setup = if let Some(tree_name) = &args.tree_name {
        if tree_name.trim().is_empty() {
            bail!("--tree-name cannot be empty");
        }
        let pub_relays = if args.publish_relays.is_empty() {
            relays.clone()
        } else {
            normalize_ws_relays(args.publish_relays.clone(), "publish relay")?
        };
        if pub_relays.len() < args.min_confirmed_relays {
            bail!(
                "--min-confirmed-relays ({}) exceeds publish relay count ({})",
                args.min_confirmed_relays,
                pub_relays.len()
            );
        }
        let keys = load_publisher_keys(args.keys_file.as_deref())?;
        Some((
            keys,
            PublishConfig {
                tree_name: tree_name.clone(),
                relays: pub_relays,
                min_confirmed_relays: args.min_confirmed_relays,
                check_competing_head: !args.skip_competing_head_check,
            },
        ))
    } else {
        None
    };

    let index_dir = data_dir.join(INDEX_DIR);
    #[cfg(feature = "lmdb")]
    {
        let guard = hashtree_lmdb::PhysicalSpaceGuard::new(args.min_free_bytes)?;
        guard
            .create_dir_all(&index_dir)
            .with_context(|| guard.status())?;
    }
    #[cfg(not(feature = "lmdb"))]
    std::fs::create_dir_all(&index_dir)?;

    let _lock = CrawlStateLock::acquire(&data_dir)?;
    let state_file = args
        .state_file
        .clone()
        .unwrap_or_else(|| index_dir.join(DEFAULT_SYNC_STATE_FILE));
    let now_secs = unix_now_secs();
    let (mut state, mut current_root) =
        resolve_initial_state(&data_dir, &state_file, &args, now_secs)?;

    let backing_store = Arc::new(
        CatchupBackingStore::open(
            store.store_arc(),
            args.nvme_blob_cache_dir.as_deref(),
            args.nvme_blob_cache_gib,
        )
        .context("open sync NVMe blob cache")?,
    );
    let read_cache = Arc::new(CatchupReadCache::new(
        Arc::clone(&backing_store),
        usize::from(args.read_cache_mib) * 1024 * 1024,
    ));
    let event_store = NostrEventStore::with_options(
        Arc::clone(&read_cache),
        NostrEventStoreOptions {
            index_commit_batch_size: Some(args.index_commit_batch_size),
            btree_update_concurrency: Some(if local_only { 64 } else { 4 }),
            ..Default::default()
        },
    )
    .with_index_read_concurrency(if local_only { 64 } else { 1 })
    .with_index_write_buffer_bytes(usize::from(args.index_write_buffer_mib) * 1024 * 1024);

    if let Some(root) = &current_root {
        event_store
            .validate_index_root(Some(root))
            .await
            .context("validate starting nostr-index sync root")?;
    }

    let resume_since = args
        .since
        .filter(|_| state.commits == 0)
        .unwrap_or_else(|| {
            state
                .last_event_created_at
                .saturating_sub(args.overlap_secs)
        });

    let mut intake = LiveRelayIntake::start(LiveSubscriptionConfig {
        relays: relays.clone(),
        authors,
        kinds,
        since: resume_since,
        channel_capacity: args.max_buffer_events,
        enable_author_rate_limit: false,
    })
    .await?;

    let mut hydrator = (!args.skip_quote_hydration).then(|| {
        ReferenceHydrator::new(HydrateConfig::new(
            relays.clone(),
            args.hydrate_timeout_secs,
            args.hydrate_max_targets,
        ))
    });

    let mut buffered: Vec<StoredNostrEvent> = Vec::new();
    let mut buffered_ids: HashSet<String> = HashSet::new();
    let mut eose_relays: HashSet<String> = HashSet::new();
    let mut commit_ticker = tokio::time::interval(Duration::from_secs(args.commit_interval_secs));
    commit_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    commit_ticker.tick().await; // consume immediate first tick

    let once_deadline = args
        .once
        .then(|| tokio::time::Instant::now() + Duration::from_secs(args.once_timeout_secs));
    let mut eose_grace: Option<tokio::time::Instant> = None;
    let mut commits_this_run: usize = 0;
    let mut last_verify: Option<VerifyReport> = None;

    let mut sigterm = {
        #[cfg(unix)]
        {
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok()
        }
        #[cfg(not(unix))]
        {
            None::<()>
        }
    };

    let flush_ctx = FlushContext {
        store: &store,
        event_store: &event_store,
        read_cache: &read_cache,
        state_file: &state_file,
        index_dir: &index_dir,
        verify_endpoint: args.verify_endpoint.as_deref(),
        verify_sample_events: args.verify_sample_events,
        canary_ids: &canary_ids,
        compact_max_depth: usize::from(args.compact_max_depth),
        publish_setup: publish_setup.as_ref(),
    };
    let mut pruner = SupersededNodePruner::new(args.prune_grace_secs);

    loop {
        let should_stop_for_commits = args.max_commits.is_some_and(|max| commits_this_run >= max);
        if should_stop_for_commits {
            break;
        }

        let next_deadline = match (once_deadline, eose_grace) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let term_fut = async {
            #[cfg(unix)]
            if let Some(sig) = sigterm.as_mut() {
                sig.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
            #[cfg(not(unix))]
            let _ = &sigterm;
            #[cfg(not(unix))]
            std::future::pending::<()>().await;
        };

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            _ = term_fut => {
                break;
            }
            _ = async {
                match next_deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                break;
            }
            _ = commit_ticker.tick() => {
                if !buffered.is_empty() {
                    let batch = std::mem::take(&mut buffered);
                    buffered_ids.clear();
                    if flush_batch(&flush_ctx, batch, hydrator.as_mut(), &mut pruner, &mut current_root, &mut state, &mut last_verify).await? {
                        commits_this_run += 1;
                    }
                } else if pruner.pending_nodes() > 0 {
                    if let Some(live_root) = current_root.as_ref() {
                        let _ = pruner
                            .prune_expired_local(Instant::now(), live_root, &store, |hashes| {
                                read_cache.forget(hashes)
                            })
                            .await;
                    }
                }
            }
            signal = intake.rx.recv() => {
                match signal {
                    Some(IntakeSignal::Event(event)) => {
                        if buffered_ids.insert(event.id.clone()) {
                            buffered.push(event);
                        }
                        if buffered.len() >= args.commit_max_events {
                            let batch = std::mem::take(&mut buffered);
                            buffered_ids.clear();
                            if flush_batch(&flush_ctx, batch, hydrator.as_mut(), &mut pruner, &mut current_root, &mut state, &mut last_verify).await? {
                                commits_this_run += 1;
                            }
                            if args.once {
                                break;
                            }
                        }
                    }
                    Some(IntakeSignal::RelayEose(relay_url)) => {
                        let normalized = relay_url.trim_end_matches('/').to_owned();
                        eose_relays.insert(normalized);
                        if args.once && eose_relays.len() >= relays.len() && eose_grace.is_none() {
                            eose_grace = Some(tokio::time::Instant::now() + Duration::from_millis(100));
                        }
                    }
                    None => break,
                }
            }
        }
    }

    let hit_commit_limit = args.max_commits.is_some_and(|max| commits_this_run >= max);
    if !hit_commit_limit {
        // Drain any already-queued events before shutting down intake.
        while let Ok(sig) = intake.rx.try_recv() {
            if let IntakeSignal::Event(event) = sig {
                if buffered_ids.insert(event.id.clone()) {
                    buffered.push(event);
                }
            }
        }
    }
    intake.shutdown().await;

    if !hit_commit_limit && !buffered.is_empty() {
        let batch = std::mem::take(&mut buffered);
        buffered_ids.clear();
        let _ = flush_batch(
            &flush_ctx,
            batch,
            hydrator.as_mut(),
            &mut pruner,
            &mut current_root,
            &mut state,
            &mut last_verify,
        )
        .await?;
    }
    if let Some(hydrator) = hydrator {
        hydrator.shutdown().await;
    }

    #[cfg(feature = "lmdb")]
    if let Some(nvme_stats) = backing_store.nvme_stats() {
        eprintln!(
            "Nostr sync nvme cache: hits={} misses={} warm_promotions={} writes={} active_mib={} warm_mib={}",
            nvme_stats.hits,
            nvme_stats.misses,
            nvme_stats.warm_promotions,
            nvme_stats.writes,
            nvme_stats.active_bytes / (1024 * 1024),
            nvme_stats.warm_bytes / (1024 * 1024),
        );
    }

    Ok(SyncRunSummary {
        format: "hashtree/nostr-index-sync@1",
        root: state.root,
        commits: state.commits,
        events_indexed: state.events_indexed,
        events_hydrated: state.events_hydrated,
        last_event_created_at: state.last_event_created_at,
        last_verify,
        last_published: state.last_published,
    })
}

struct FlushContext<'a, S: hashtree_core::Store> {
    store: &'a Arc<HashtreeStore>,
    event_store: &'a NostrEventStore<CatchupReadCache<S>>,
    read_cache: &'a CatchupReadCache<S>,
    state_file: &'a Path,
    index_dir: &'a Path,
    verify_endpoint: Option<&'a str>,
    verify_sample_events: usize,
    canary_ids: &'a [String],
    compact_max_depth: usize,
    publish_setup: Option<&'a (nostr::Keys, PublishConfig)>,
}

async fn flush_batch<S: hashtree_core::Store>(
    ctx: &FlushContext<'_, S>,
    mut batch: Vec<StoredNostrEvent>,
    hydrator: Option<&mut ReferenceHydrator>,
    pruner: &mut SupersededNodePruner,
    current_root: &mut Option<Cid>,
    state: &mut SyncState,
    last_verify: &mut Option<VerifyReport>,
) -> Result<bool> {
    if batch.is_empty() {
        return Ok(false);
    }
    let started = Instant::now();
    // Advance the subscription cursor strictly from primary admitted events so
    // older or out-of-window hydrated targets never skew `since` on restart.
    let max_created_at = batch
        .iter()
        .map(|ev| ev.created_at)
        .max()
        .unwrap_or(state.last_event_created_at);

    let hydrate_report = match hydrator {
        Some(hydrator) => {
            hydrator
                .hydrate_for_batch(ctx.event_store, current_root.as_ref(), &batch)
                .await
        }
        None => hydrate::HydrateReport::default(),
    };
    let hydrated_len = hydrate_report.events.len();
    if hydrated_len > 0 {
        batch.extend(hydrate_report.events);
    }
    let batch_len = batch.len();

    if ctx.compact_max_depth > 0 {
        if let Some(root) = current_root.as_ref() {
            let (compacted_root, _) =
                compact_archive_before_commit(ctx.event_store, root, ctx.compact_max_depth).await?;
            *current_root = Some(compacted_root);
        }
    }

    if pruner.is_enabled() {
        ctx.read_cache.begin_write_tracking();
    }
    let build_res = ctx
        .event_store
        .build_with_superseded_nodes(current_root.as_ref(), batch.clone())
        .await;
    let written_hashes = if pruner.is_enabled() {
        ctx.read_cache.take_written_hashes()
    } else {
        HashSet::new()
    };
    let report = build_res.context("append live sync events to NostrEventStore")?;
    let Some(next_root) = report.root else {
        return Ok(false);
    };
    ctx.event_store
        .validate_index_root(Some(&next_root))
        .await
        .context("validate committed sync root")?;
    ctx.store
        .force_sync()
        .context("force-sync committed sync blocks")?;
    let next_root_text = cid_to_nhash(&next_root)?;

    let verify_report = if let Some(endpoint) = ctx.verify_endpoint {
        let vr = verify_published_root(
            ctx.event_store,
            endpoint,
            &next_root,
            &next_root_text,
            &batch,
            ctx.canary_ids,
            ctx.verify_sample_events,
        )
        .await
        .context("public HTTP verification failed; holding root publication")?;
        Some(vr)
    } else {
        None
    };

    let published = if let Some((keys, pub_cfg)) = ctx.publish_setup {
        let head = publish_root_pointer(
            keys,
            pub_cfg,
            &next_root,
            &next_root_text,
            state.last_published.as_ref(),
        )
        .await
        .context("publish kind-30064 root pointer")?;
        Some(head)
    } else {
        state.last_published.clone()
    };

    *current_root = Some(next_root);
    state.root = Some(next_root_text.clone());
    state.last_event_created_at = state.last_event_created_at.max(max_created_at);
    state.events_indexed = state.events_indexed.saturating_add(batch_len as u64);
    state.events_hydrated = state.events_hydrated.saturating_add(hydrated_len as u64);
    state.commits = state.commits.saturating_add(1);
    state.last_published = published;
    *last_verify = verify_report;

    persist_json_atomic(ctx.state_file, state, "nostr-index sync state")?;
    write_latest_root_atomic(ctx.index_dir, &next_root_text)?;

    let prune_now = Instant::now();
    let live_root_ref = current_root.as_ref().expect("just set current_root");
    pruner.record_commit(
        prune_now,
        &report.superseded_nodes,
        &written_hashes,
        live_root_ref,
    );
    let prune_report = pruner
        .prune_expired_local(prune_now, live_root_ref, ctx.store, |hashes| {
            ctx.read_cache.forget(hashes)
        })
        .await;

    let (hits, misses, cache_bytes, cache_entries) = ctx.read_cache.read_stats();
    eprintln!(
        "Nostr sync commit: commits={} batch_events={} hydrated_events={} hydrated_profiles={} hydrate_ms={} pruned_nodes={} pending_prune_nodes={} total_events={} elapsed_ms={} read_cache_hits={} read_cache_misses={} read_cache_bytes={} read_cache_entries={} verified={} published={}",
        state.commits,
        batch_len,
        hydrated_len,
        hydrate_report.profiles_fetched,
        hydrate_report.elapsed_ms,
        prune_report.pruned_nodes,
        prune_report.pending_nodes,
        state.events_indexed,
        started.elapsed().as_millis(),
        hits,
        misses,
        cache_bytes,
        cache_entries,
        last_verify.is_some(),
        state.last_published.is_some(),
    );
    Ok(true)
}
