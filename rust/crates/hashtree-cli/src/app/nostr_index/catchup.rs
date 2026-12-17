use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use hashtree_cli::{Config, HashtreeStore};
use hashtree_nostr::catchup::{
    author_catchup_budget_for_distance, fetch_catchup_author_with_coverage_capped_parallel,
    fetch_catchup_author_with_coverage_parallel, CatchupPolicy, CatchupRunSources,
    CatchupSourceMode, CatchupState, DEFAULT_CATCHUP_OVERLAP_SECS,
};
use hashtree_nostr::{prepare_append_events, NostrEventStore, NostrEventStoreOptions};
use sha2::{Digest, Sha256};

use super::{cid_to_nhash, parse_root_text, persist_json_atomic, CrawlStateLock, INDEX_DIR};

mod append_checkpoint;
mod continuous;
mod coverage;
pub(crate) mod forward;
mod outbox;
mod pipeline;
mod progress;
mod pubsub;
pub(in crate::app::nostr_index) mod read_cache;
mod relay;
mod relay_batch;
mod repair_witness;

#[derive(clap::Args, Debug)]
pub(crate) struct CatchupArgs {
    /// Exact original archive root. Never inferred from a mutable pointer.
    #[arg(long)]
    root: String,
    /// Ordered newline-delimited lowercase author pubkeys.
    #[arg(long)]
    authors_file: PathBuf,
    /// Conservative original catchup floor, retained in the resume identity.
    #[arg(long)]
    since: u64,
    /// Fixed pass end. Defaults to saved unfinished end, or now for a new pass.
    #[arg(long)]
    until: Option<u64>,
    /// Revisit this many seconds before the previous pass end for late arrivals.
    #[arg(long, default_value_t = DEFAULT_CATCHUP_OVERLAP_SECS)]
    overlap_secs: u64,
    /// Source completion policy. Best-effort advances with at least one complete source.
    #[arg(long, default_value = "strict", value_parser = ["strict", "best-effort"])]
    source_mode: String,
    /// Source relay (repeatable); strict requires every source to complete.
    #[arg(long = "relay", required = true)]
    relays: Vec<String>,
    /// Optional kind allowlist (repeatable). When omitted, retains all durable
    /// public kinds (excluding ephemeral 20000..30000 and private/encrypted events).
    /// When specified, must include kind 5 for deletion events.
    #[arg(long = "kind")]
    kinds: Vec<u16>,
    /// Stop successfully after this many durable author checkpoints.
    #[arg(long)]
    max_authors_per_run: Option<usize>,
    #[arg(long, default_value_t = 1000)]
    page_size: usize,
    #[arg(long, default_value_t = 10000)]
    max_pages_per_author: usize,
    #[arg(long, default_value_t = 65536)]
    max_events_per_author: usize,
    #[arg(long, default_value_t = 67108864)]
    max_bytes_per_author: usize,
    #[arg(long, default_value_t = 30)]
    fetch_timeout_secs: u64,
    #[arg(long, default_value_t = 256)]
    index_commit_batch_size: usize,
    /// Commit up to this many consecutive authors together in one index build when
    /// their combined events fit within `--index-commit-batch-size` (runtime tuning only).
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=4096))]
    author_commit_batch_size: u16,
    /// Query up to this many consecutive authors per batched REQ on independent
    /// per-relay workers with automatic per-author fallback on saturation or
    /// error (`1` uses single-author per-slot queries; runtime tuning only).
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=64))]
    relay_fetch_batch_size: u16,
    /// Immutable read-cache payload budget in MiB (0 disables; not resume policy).
    #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u16).range(0..=2048))]
    read_cache_mib: u16,
    /// Coalesce index projection writes below this MiB threshold (0 disables).
    /// Runtime tuning only; every event commit still flushes before checkpointing.
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u16).range(0..=2048))]
    index_write_buffer_mib: u16,
    /// Optional disposable persistent 2-generation NVMe blob cache directory for
    /// small Merkle tree/index nodes (runtime tuning only; not resume policy).
    #[arg(long, env = "HTREE_NVME_BLOB_CACHE_DIR")]
    nvme_blob_cache_dir: Option<PathBuf>,
    /// Total budget in GiB for `--nvme-blob-cache-dir` across both generations.
    #[arg(long, env = "HTREE_NVME_BLOB_CACHE_GIB", default_value_t = 96, value_parser = clap::value_parser!(u16).range(1..=2048))]
    nvme_blob_cache_gib: u16,
    /// Query up to this many NIP-65 (kind 10002, falling back to legacy kind 3)
    /// public write relays per author as best-effort supplemental sources
    /// (0 disables; runtime tuning only, not resume policy).
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=4))]
    author_write_relays: u8,
    /// Compact any archive index B-tree whose probed depth exceeds this threshold
    /// (or has >= 2 consecutive unary internal nodes) before committing a batch
    /// (0 disables; runtime tuning only, not resume policy).
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=64))]
    compact_max_depth: u8,
    /// Apply distance-tiered per-author event/byte caps during best-effort
    /// catch-up (using hop distances from `--live-authors-file`) and distance-tiered
    /// sliding-window per-author rate limits on live relay intake (runtime tuning only).
    #[arg(long)]
    distance_event_caps: bool,
    /// Log content-free append phase starts and batch counts to stderr.
    /// Diagnostic only; batch completion is not an author checkpoint.
    /// At most 40 rows per event batch, plus six rows per author.
    /// At most 16 MiB per invocation, including one budget-exhausted marker.
    #[arg(long)]
    trace_append: bool,
    /// Explicit pinned projection-repair lineage for an immutable old coverage head.
    #[arg(long, requires = "repair_witness_sha256")]
    repair_witness: Option<PathBuf>,
    #[arg(long, requires = "repair_witness")]
    repair_witness_sha256: Option<String>,
    /// Physical free-space floor checked at each local write (not resume policy).
    #[arg(long, default_value_t = 10 * 1024 * 1024 * 1024u64)]
    min_free_bytes: u64,
    #[command(flatten)]
    pub(crate) continuous: continuous::ContinuousPublishArgs,
}

pub(crate) async fn run(data_dir: PathBuf, args: CatchupArgs) -> Result<()> {
    let trace_append = args.trace_append;
    let trace_budget = progress::TraceBudget::default();
    if args.max_authors_per_run == Some(0) {
        anyhow::bail!("--max-authors-per-run must be greater than zero");
    }
    let author_bytes = std::fs::read(&args.authors_file).context("read catchup authors")?;
    if author_bytes.len() > 64 * 1024 * 1024 {
        anyhow::bail!("catchup author file exceeds 64 MiB");
    }
    let text = std::str::from_utf8(&author_bytes).context("catchup authors must be UTF-8")?;
    let authors = text.lines().map(str::to_owned).collect::<Vec<_>>();
    let mut unique = BTreeSet::new();
    for author in &authors {
        if author.len() != 64
            || author
                .bytes()
                .any(|byte| !byte.is_ascii_digit() && !(b'a'..=b'f').contains(&byte))
            || !unique.insert(author)
        {
            anyhow::bail!("catchup authors must be unique lowercase hexadecimal public keys");
        }
    }
    let mut relays = args.relays;
    relays.sort();
    relays.dedup();
    for relay in &relays {
        let url = reqwest::Url::parse(relay).context("invalid catchup relay URL")?;
        if !matches!(url.scheme(), "ws" | "wss") || url.host_str().is_none() {
            anyhow::bail!("catchup relays must be ws:// or wss:// URLs");
        }
    }
    let mut kinds = args.kinds;
    kinds.sort();
    kinds.dedup();
    if !kinds.is_empty()
        && (!kinds.contains(&5) || kinds.iter().any(|kind| (20000..30000).contains(kind)))
    {
        anyhow::bail!("catchup must retain kind 5 and cannot retain ephemeral kinds");
    }
    let base_root = parse_root_text(&args.root).context("parse exact catchup base root")?;
    let policy = CatchupPolicy {
        base_root: cid_to_nhash(&base_root)?,
        source_mode: if args.source_mode == "best-effort" {
            CatchupSourceMode::BestEffort
        } else {
            CatchupSourceMode::Strict
        },
        authors_sha256: hex::encode(Sha256::digest(&author_bytes)),
        author_count: authors.len(),
        initial_since: args.since,
        overlap_secs: args.overlap_secs,
        relays,
        kinds,
        page_size: args.page_size,
        max_pages_per_author: args.max_pages_per_author,
        max_events_per_author: args.max_events_per_author,
        max_bytes_per_author: args.max_bytes_per_author,
        fetch_timeout_secs: args.fetch_timeout_secs,
        index_commit_batch_size: args.index_commit_batch_size,
    };
    // The advisory lock has no payload; only first-time namespace creation can
    // allocate. Admit that small operation before opening any writable store.
    #[cfg(feature = "lmdb")]
    {
        let guard = hashtree_lmdb::PhysicalSpaceGuard::new(args.min_free_bytes)?;
        let directory = data_dir.join(INDEX_DIR);
        guard
            .create_dir_all(&directory)
            .with_context(|| guard.status())?;
        if !directory.join(super::CRAWL_LOCK_FILE).exists() {
            guard
                .admit_file(&std::fs::File::open(&directory)?, 0, 1)
                .with_context(|| guard.status())?;
        }
    }
    // Share the existing writer lock while preserving the original crawl state.
    let _lock = CrawlStateLock::acquire(&data_dir)?;
    // A forward transaction may have synced its blocks and replaced the root
    // before the process stopped. Finish its durable acknowledgement before
    // reading or advancing the historical checkpoint.
    forward::recover_if_pending(&data_dir, &author_bytes, args.min_free_bytes).await?;
    let state_file = data_dir.join(INDEX_DIR).join("catchup-state.json");
    let mut saved_bytes = Vec::new();
    let saved = match std::fs::read(&state_file) {
        Ok(bytes) => {
            let saved = serde_json::from_slice::<CatchupState>(&bytes)
                .context("read catchup checkpoint")?;
            saved_bytes = bytes;
            Some(saved)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("read catchup checkpoint"),
    };
    let coverage_directory = data_dir.join(INDEX_DIR).join("catchup-coverage");
    let repair_witness = args
        .repair_witness
        .as_ref()
        .map(|path| {
            repair_witness::RepairWitness::load(
                path,
                args.repair_witness_sha256
                    .as_deref()
                    .context("missing repair witness digest")?,
            )
        })
        .transpose()?;
    let mut repair_bridge_active = false;
    if let Some(saved) = &saved {
        if let Err(original_error) = coverage::validate_head(&coverage_directory, saved, &authors) {
            let Some(witness) = &repair_witness else {
                return Err(original_error);
            };
            let before = witness.original_state(saved, &saved_bytes)?;
            coverage::validate_head(&coverage_directory, before, &authors)?;
            repair_bridge_active = true;
        }
    }
    let append_checkpoint_file = data_dir.join(INDEX_DIR).join("catchup-append.json");
    let append_checkpoint =
        append_checkpoint::AppendCheckpoint::load(&append_checkpoint_file, saved.as_ref())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let index_dir = data_dir.join(INDEX_DIR);
    let live_state_file = index_dir.join(continuous::LIVE_SYNC_STATE_FILE);
    let mut resumed_live_sync = false;
    let mut live_since_override = None;
    let mut state = match saved {
        Some(mut saved_state) if saved_state.complete() => {
            let live_saved = continuous::load_live_sync_state(&index_dir, &saved_state, &policy)?;
            if args.continuous.has_live_relays()
                && args.until.is_none()
                && args.max_authors_per_run.is_none()
            {
                // Historical pass already completed and continuous live sync is enabled:
                // resume directly from the latest live-sync root instead of restarting
                // a full historical pass or reverting to the backfill-completion root.
                resumed_live_sync = true;
                let resumed = match live_saved {
                    Some(live) => {
                        if live.pass_until > saved_state.pass_until {
                            let watermark = live
                                .pass_until
                                .saturating_sub(300)
                                .max(now.saturating_sub(86_400));
                            live_since_override = Some(watermark.min(now.saturating_sub(3600)));
                        }
                        live
                    }
                    None => saved_state,
                };
                resumed
            } else {
                // Explicit new historical overlap pass: preserve any post-backfill live
                // commits on top of the previous pass before advancing to the new pass.
                if let Some(live) = live_saved {
                    saved_state.root = live.root;
                    saved_state.events_received = live.events_received;
                }
                CatchupState::prepare(Some(saved_state), policy, args.until, now)?
            }
        }
        other => CatchupState::prepare(other, policy, args.until, now)?,
    };
    let resume_author = state.next_author;
    let mut continuous = continuous::ContinuousRuntime::start(
        &args.continuous,
        &state.policy.relays,
        &state.policy.kinds,
        live_since_override,
        args.distance_event_caps,
    )
    .await?;
    let shutdown_rx = continuous::install_shutdown_signal();
    let config = Config::load()?;
    let store = Arc::new(HashtreeStore::with_catchup_physical_space(
        &data_dir,
        config.storage.s3.as_ref(),
        config.storage.max_size_gb * 1024 * 1024 * 1024,
        args.min_free_bytes,
    ).with_context(|| format!("open catch-up storage: physical-space floor={} metadata_margin=16777216 max_write_quantum=67108864", args.min_free_bytes))?);
    let backing_store = Arc::new(
        read_cache::CatchupBackingStore::open(
            store.store_arc(),
            args.nvme_blob_cache_dir.as_deref(),
            args.nvme_blob_cache_gib,
        )
        .context("open catch-up NVMe blob cache")?,
    );
    let read_cache = Arc::new(read_cache::CatchupReadCache::new(
        Arc::clone(&backing_store),
        usize::from(args.read_cache_mib) * 1024 * 1024,
    ));
    let local_only = config.storage.s3.is_none();
    let event_store = NostrEventStore::with_options(
        read_cache.clone(),
        NostrEventStoreOptions {
            index_commit_batch_size: Some(state.policy.index_commit_batch_size),
            btree_update_concurrency: Some(if local_only { 64 } else { 4 }),
            ..Default::default()
        },
    )
    // The local router performs synchronous reads. Sixty-four bounded workers keep
    // mirrored RAID/NCQ queues (2x32 slots) fed; keep remote storage on its existing path.
    .with_index_read_concurrency(if local_only { 64 } else { 1 })
    .with_index_write_buffer_bytes(usize::from(args.index_write_buffer_mib) * 1024 * 1024);
    if repair_bridge_active {
        repair_witness
            .as_ref()
            .expect("active repair witness")
            .validate_archive(store.store_arc())
            .await?;
    }
    // An unreadable supplied root is fatal. Never silently start an empty index.
    event_store
        .validate_index_root(Some(&base_root))
        .await
        .context("validate original catchup base root")?;
    let mut root = parse_root_text(&state.root).context("parse catchup checkpoint root")?;
    event_store
        .validate_index_root(Some(&root))
        .await
        .context("validate catchup checkpoint root")?;
    // The witness binds exact repaired checkpoint bytes. Keep those bytes
    // untouched until the first new coverage/checkpoint pair commits, so a
    // source failure (or crash after preparing a new pass) remains resumable.
    // Likewise, never overwrite `catchup-state.json` when resuming post-backfill
    // live sync, so its verified historical `coverage_head` stays intact.
    if !repair_bridge_active && !resumed_live_sync {
        store.admit_checkpoint_write(&state_file, serde_json::to_vec(&state)?.len() + 1)?;
        persist_json_atomic(&state_file, &state, "Nostr catchup checkpoint")?;
    }
    // Crash-safe publication catch-up: if the previous process committed a new
    // local checkpoint (historical or live) before publishing, verify and
    // publish it before advancing.
    if let Some(rt) = continuous.as_mut() {
        if rt.has_unpublished_root(&state.root) {
            let publish_state_file = if resumed_live_sync && live_state_file.exists() {
                &live_state_file
            } else {
                &state_file
            };
            rt.verify_and_publish(
                &event_store,
                &index_dir,
                publish_state_file,
                &state,
                &root,
                &[],
            )
            .await?;
        }
    }

    let overall_end = args
        .max_authors_per_run
        .map(|count| state.next_author.saturating_add(count).min(authors.len()))
        .unwrap_or(authors.len());
    let authors = Arc::new(authors);
    let policy = Arc::new(state.policy.clone());
    let pass_since = state.pass_since;
    let pass_until = state.pass_until;
    let run_sources = CatchupRunSources::default();
    let pubsub_timeout =
        std::time::Duration::from_millis(config.server.fips_request_timeout_ms.max(250))
            .min(std::time::Duration::from_secs(policy.fetch_timeout_secs));
    let relay_fetch_batch_size = usize::from(args.relay_fetch_batch_size);
    let pubsub_runtime = if state.next_author < overall_end {
        match pubsub::Runtime::start(&config, &policy.relays, pubsub_timeout).await {
            Ok(runtime) => Some(Arc::new(runtime)),
            Err(error) => {
                tracing::warn!(%error, "P2P intake unavailable; continuing relay catch-up");
                None
            }
        }
    } else {
        None
    };
    let author_commit_batch_size = usize::from(args.author_commit_batch_size);
    let compact_max_depth = usize::from(args.compact_max_depth);
    let mut compacted_this_run = false;
    let publish_window = continuous.as_ref().and_then(|rt| rt.publish_window());
    let initial_first_author = state.next_author;
    // Track consecutive silent/unavailable FIPS pubsub probes. When peers are
    // present on the mesh (e.g., an HTTP-only local daemon) but do not serve
    // Nostr pubsub replay, back off from per-author 250ms waits to 1-in-64
    // periodic probes and immediately resume full probing on any observed event.
    const PUBSUB_BACKOFF_THRESHOLD: usize = 16;
    const PUBSUB_PROBE_STRIDE: usize = 64;
    let pubsub_consecutive_misses = Arc::new(AtomicUsize::new(0));

    let author_distances: Option<Arc<Vec<Option<u32>>>> = if args.distance_event_caps {
        continuous
            .as_ref()
            .and_then(|rt| rt.author_distances_for(&authors))
            .map(Arc::new)
    } else {
        None
    };
    let cap_prolific_authors =
        args.distance_event_caps && policy.source_mode == CatchupSourceMode::BestEffort;
    let skip_malformed_events = policy.source_mode == CatchupSourceMode::BestEffort;

    // Keep one relay batch prefetcher alive across continuous publish windows so
    // TLS connections stay warm and window N+1 prefetches while window N commits,
    // verifies, and publishes.
    let relay_batch_prefetcher = if relay_fetch_batch_size > 1 && state.next_author < overall_end {
        let timeout_secs = policy.fetch_timeout_secs;
        let max_bytes = policy.max_bytes_per_author;
        Some(
            relay_batch::RelayBatchPrefetcher::start_with_author_distances(
                policy.clone(),
                run_sources.clone(),
                authors.clone(),
                author_distances.clone(),
                cap_prolific_authors,
                state.next_author..overall_end,
                pass_since,
                pass_until,
                relay_fetch_batch_size,
                move || {
                    relay::RelaySource::new(timeout_secs, max_bytes)
                        .with_skip_malformed_events(skip_malformed_events)
                },
            ),
        )
    } else {
        None
    };
    let relay_batch_handle = relay_batch_prefetcher.as_ref().map(|p| p.handle());

    let window_loop_result: Result<(
        hashtree_core::Cid,
        CatchupState,
        Option<continuous::ContinuousRuntime>,
    )> = async {
    while state.next_author < overall_end && !*shutdown_rx.borrow() {
        let window_start = state.next_author;
        let end = publish_window
            .map(|step| state.next_author.saturating_add(step).min(overall_end))
            .unwrap_or(overall_end);
        let outbox_session = if args.author_write_relays > 0 && state.next_author < end {
            outbox::OutboxSession::discover(
                &policy.relays,
                &authors[state.next_author..end],
                outbox::OutboxConfig::new(usize::from(args.author_write_relays)),
            )
            .await
        } else {
            None
        };
        // Use 16 parallel author fetch slots when batched per-relay prefetching is
        // active so outbox supplementation and P2P intake overlap aggressively with
        // commits; keep 8 slots in single-author mode to bound per-relay sockets.
        let fetch_slots = if relay_batch_handle.is_some() { 16 } else { 8 };
        let sources: Vec<_> = (0..fetch_slots)
            .map(|_| {
                if relay_batch_handle.is_some() {
                    Vec::new()
                } else {
                    policy
                        .relays
                        .iter()
                        .map(|relay| {
                            (
                                relay.clone(),
                                relay::RelaySource::new(
                                    policy.fetch_timeout_secs,
                                    policy.max_bytes_per_author,
                                )
                                .with_skip_malformed_events(skip_malformed_events),
                            )
                        })
                        .collect::<Vec<_>>()
                }
            })
            .collect();
        let pipeline_result = pipeline::run(
            sources,
            state.next_author..end,
            |mut source, ordinal| {
                let authors = authors.clone();
                let policy = policy.clone();
                let run_sources = run_sources.clone();
                let pubsub_runtime = pubsub_runtime.clone();
                let pubsub_consecutive_misses = pubsub_consecutive_misses.clone();
                let outbox_session = outbox_session.clone();
                let relay_batch_handle = relay_batch_handle.clone();
                let author_distances = author_distances.clone();
                let post_relay_peer_grace = if ordinal == initial_first_author {
                    pubsub_timeout
                } else {
                    std::time::Duration::from_millis(250)
                };
                let should_probe_pubsub = ordinal == initial_first_author
                    || pubsub_consecutive_misses.load(Ordering::Relaxed)
                        < PUBSUB_BACKOFF_THRESHOLD
                    || (ordinal - initial_first_author) % PUBSUB_PROBE_STRIDE == 0;
                async move {
                    let started = Instant::now();
                    let events = async {
                        let filter =
                            pubsub::filter(&policy, &authors[ordinal], pass_since, pass_until)?;
                        let relay_fetch = async {
                            if let Some(handle) = relay_batch_handle.as_ref() {
                                handle.take_author(ordinal).await
                            } else if cap_prolific_authors {
                                let dist = author_distances
                                    .as_deref()
                                    .and_then(|d| d.get(ordinal).copied().flatten());
                                let (cap_events, cap_bytes) = author_catchup_budget_for_distance(
                                    dist,
                                    policy.max_events_per_author,
                                    policy.max_bytes_per_author,
                                );
                                fetch_catchup_author_with_coverage_capped_parallel(
                                    &mut source,
                                    &policy,
                                    &run_sources,
                                    &authors[ordinal],
                                    pass_since,
                                    pass_until,
                                    cap_events,
                                    cap_bytes,
                                )
                                .await
                            } else {
                                fetch_catchup_author_with_coverage_parallel(
                                    &mut source,
                                    &policy,
                                    &run_sources,
                                    &authors[ordinal],
                                    pass_since,
                                    pass_until,
                                )
                                .await
                            }
                        };
                        let peer_fetch = async {
                            let Some(runtime) = pubsub_runtime.as_ref() else {
                                return None;
                            };
                            // Healthy running pubsub runtime skipping a redundant zero-peer or
                            // backed-off probe still yields an empty observation rather than
                            // marking the transport unavailable, keeping coverage receipts
                            // deterministic across batching and restarts.
                            if !should_probe_pubsub {
                                return Some(nostr_pubsub::QueryReport { events: Vec::new() });
                            }
                            if ordinal != initial_first_author
                                && !runtime.has_available_peers().await
                            {
                                return Some(nostr_pubsub::QueryReport { events: Vec::new() });
                            }
                            pubsub::query(
                                runtime.client.as_ref(),
                                filter.clone(),
                                pubsub_timeout + std::time::Duration::from_millis(100),
                            )
                            .await
                        };
                        tokio::pin!(peer_fetch);
                        // Run P2P intake alongside relays; allow the configured pubsub
                        // timeout for cold peer discovery on the first author, then cap
                        // post-relay waiting so silent peers never stall bulk catch-up.
                        let (fetched, peer_report) = {
                            tokio::pin!(relay_fetch);
                            let mut early_peer: Option<Option<_>> = None;
                            let fetched = loop {
                                tokio::select! {
                                    res = &mut relay_fetch => break res,
                                    rep = &mut peer_fetch, if early_peer.is_none() => {
                                        early_peer = Some(rep);
                                    }
                                }
                            };
                            let peer_report = match early_peer {
                                Some(rep) => rep,
                                None => tokio::time::timeout(
                                    post_relay_peer_grace,
                                    &mut peer_fetch,
                                )
                                .await
                                .ok()
                                .flatten(),
                            };
                            (fetched, peer_report)
                        };
                        if should_probe_pubsub && pubsub_runtime.is_some() {
                            if peer_report
                                .as_ref()
                                .is_some_and(|report| !report.events.is_empty())
                            {
                                pubsub_consecutive_misses.store(0, Ordering::Relaxed);
                            } else {
                                pubsub_consecutive_misses.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        // A peer result never rescues incomplete required relay coverage.
                        let mut fetched = fetched?;
                        let supplement = Some(pubsub::merge(
                            &mut fetched.events,
                            peer_report,
                            &filter,
                            &policy,
                        )?);
                        if let Some(outbox) = outbox_session.as_ref() {
                            outbox
                                .supplement_author(
                                    &authors[ordinal],
                                    &policy,
                                    pass_since,
                                    pass_until,
                                    &mut fetched.events,
                                )
                                .await;
                        }
                        Ok::<_, anyhow::Error>((fetched, supplement))
                    }
                    .await;
                    let fetch_ms = started.elapsed().as_millis();
                    (
                        source,
                        events.map(|(events, supplement)| (events, supplement, fetch_ms, started)),
                    )
                }
            },
            (
                root,
                state,
                PendingAuthorBatch::default(),
                compacted_this_run,
                continuous,
                Vec::<hashtree_nostr::StoredNostrEvent>::new(),
            ),
            |(
                mut root,
                mut state,
                mut pending,
                mut compacted_this_run,
                mut continuous,
                mut window_events,
            ),
             ordinal,
             (fetched, supplement, fetch_ms, author_started)| {
                let author = &authors[ordinal];
                let store = &store;
                let event_store = &event_store;
                let read_cache = &read_cache;
                let state_file = &state_file;
                let coverage_directory = &coverage_directory;
                let author_count = authors.len();
                let trace_budget = &trace_budget;
                let append_checkpoint = &append_checkpoint;
                let append_checkpoint_file = &append_checkpoint_file;
                async move {
                    // Fetches may finish out of order, but there is exactly one
                    // writer and its next author must match the saved frontier.
                    let expected_ordinal = state.next_author + pending.authors.len();
                    anyhow::ensure!(ordinal == expected_ordinal, "catchup author order changed");
                    let received = fetched.events.len() as u64;
                    let events = prepare_append_events(fetched.events);
                    let batch_limit = state.policy.index_commit_batch_size;
                    let has_resume_cursor =
                        append_checkpoint.as_ref().is_some() && ordinal == resume_author;
                    let force_single = author_commit_batch_size <= 1
                        || has_resume_cursor
                        || events.len() > batch_limit;

                    if !force_single {
                        if !pending.is_empty() && pending.events.len() + events.len() > batch_limit
                        {
                            let did_compact = if !compacted_this_run && compact_max_depth > 0 {
                                let (compacted_root, compacted) = compact_archive_before_commit(
                                    event_store,
                                    &root,
                                    compact_max_depth,
                                )
                                .await?;
                                root = compacted_root;
                                compacted_this_run = true;
                                compacted
                            } else {
                                false
                            };
                            (root, state) = flush_pending_author_batch(
                                root,
                                state,
                                &mut pending,
                                continuous.as_mut(),
                                &mut window_events,
                                store,
                                event_store,
                                read_cache,
                                state_file,
                                coverage_directory,
                                author_count,
                                trace_append,
                                trace_budget,
                                did_compact,
                            )
                            .await?;
                        }
                        pending.push(
                            coverage::BatchAuthorCoverage {
                                author: author.clone(),
                                received,
                                sources: fetched.sources,
                                pubsub: supplement,
                            },
                            events,
                            fetch_ms,
                            author_started,
                        );
                        if pending.authors.len() >= author_commit_batch_size
                            || pending.events.len() >= batch_limit
                        {
                            let did_compact = if !compacted_this_run && compact_max_depth > 0 {
                                let (compacted_root, compacted) = compact_archive_before_commit(
                                    event_store,
                                    &root,
                                    compact_max_depth,
                                )
                                .await?;
                                root = compacted_root;
                                compacted_this_run = true;
                                compacted
                            } else {
                                false
                            };
                            (root, state) = flush_pending_author_batch(
                                root,
                                state,
                                &mut pending,
                                continuous.as_mut(),
                                &mut window_events,
                                store,
                                event_store,
                                read_cache,
                                state_file,
                                coverage_directory,
                                author_count,
                                trace_append,
                                trace_budget,
                                did_compact,
                            )
                            .await?;
                        }
                        return Ok((
                            root,
                            state,
                            pending,
                            compacted_this_run,
                            continuous,
                            window_events,
                        ));
                    }

                    if !pending.is_empty() {
                        let did_compact = if !compacted_this_run && compact_max_depth > 0 {
                            let (compacted_root, compacted) = compact_archive_before_commit(
                                event_store,
                                &root,
                                compact_max_depth,
                            )
                            .await?;
                            root = compacted_root;
                            compacted_this_run = true;
                            compacted
                        } else {
                            false
                        };
                        (root, state) = flush_pending_author_batch(
                            root,
                            state,
                            &mut pending,
                            continuous.as_mut(),
                            &mut window_events,
                            store,
                            event_store,
                            read_cache,
                            state_file,
                            coverage_directory,
                            author_count,
                            trace_append,
                            trace_budget,
                            did_compact,
                        )
                        .await?;
                    }

                    let append_started = Instant::now();
                    let trace = progress::AppendTrace::new(trace_append, ordinal, trace_budget);
                    let resumed = append_checkpoint.as_ref().filter(|_| ordinal == resume_author);
                    let resumed = match resumed {
                        Some(cursor) if cursor.matches(&state, &events, received)? => {
                            Some(cursor.clone())
                        }
                        Some(_) => {
                            tracing::warn!("Catchup author input changed; replaying from durable author checkpoint");
                            None
                        }
                        None => None,
                    };
                    let (mut cursor, ids_scanned, ids_restored) = if let Some(cursor) = resumed {
                        eprintln!("Nostr catchup resume: completed_events={}", cursor.next_event);
                        (cursor, 0, 0)
                    } else {
                        if !compacted_this_run && compact_max_depth > 0 {
                            let (compacted_root, _) = compact_archive_before_commit(
                                event_store,
                                &root,
                                compact_max_depth,
                            )
                            .await?;
                            root = compacted_root;
                            compacted_this_run = true;
                        }
                        trace.phase(progress::AuthorPhase::Reconcile, read_cache);
                        let reconciliation = event_store
                            .reconcile_author_note_ids_for_append(&root, author, &events)
                            .await
                            .with_context(|| {
                                format!("reconcile retained note IDs for author {author}")
                            })?;
                        let cursor = append_checkpoint::AppendCheckpoint::new(
                            &state,
                            &events,
                            received,
                            cid_to_nhash(&reconciliation.root)?,
                        )?;
                        cursor.save(store, append_checkpoint_file)?;
                        (
                            cursor,
                            reconciliation.entries_scanned,
                            reconciliation.ids_restored,
                        )
                    };
                    let mut next_root = parse_root_text(&cursor.root)?;
                    event_store.validate_index_root(Some(&next_root)).await?;
                    let batch_size = state.policy.index_commit_batch_size;
                    let batches = events.len().div_ceil(batch_size);
                    trace.phase(progress::AuthorPhase::Append, read_cache);
                    while cursor.next_event < events.len() {
                        let end = cursor
                            .next_event
                            .saturating_add(batch_size)
                            .min(events.len());
                        let completed = cursor.next_event / batch_size;
                        let observer = |mut row: hashtree_nostr::NostrAppendProgress| {
                            row.batch += completed;
                            row.completed_batches += completed;
                            row.batches = batches;
                            trace.batch(row, read_cache);
                        };
                        let report = event_store
                            .build_with_superseded_nodes_and_observer(
                                Some(&next_root),
                                events[cursor.next_event..end].to_vec(),
                                trace_append.then_some(&observer),
                            )
                            .await
                            .with_context(|| {
                                format!(
                                    "append catchup author {}; {}",
                                    ordinal,
                                    store.physical_space_status()
                                )
                            })?;
                        next_root = report
                            .root
                            .context("catchup writer discarded its nonempty base root")?;
                        cursor.root = cid_to_nhash(&next_root)?;
                        cursor.next_event = end;
                        cursor.save(store, append_checkpoint_file)?;
                    }
                    collect_verify_sample(&mut window_events, &events);
                    if let Some(rt) = continuous.as_mut() {
                        let hydrate_report = rt
                            .hydrate_references(event_store, Some(&next_root), &events)
                            .await;
                        if !hydrate_report.events.is_empty() {
                            let hydrated = prepare_append_events(hydrate_report.events);
                            collect_verify_sample(&mut window_events, &hydrated);
                            let report = event_store
                                .build_with_superseded_nodes(Some(&next_root), hydrated)
                                .await
                                .with_context(|| {
                                    format!(
                                        "append hydrated references for catchup author {}; {}",
                                        ordinal,
                                        store.physical_space_status()
                                    )
                                })?;
                            next_root = report
                                .root
                                .context("catchup hydration writer discarded nonempty root")?;
                        }
                    }
                    let append_ms = append_started.elapsed().as_millis();
                    trace.phase(progress::AuthorPhase::Validate, read_cache);
                    let validate_started = Instant::now();
                    event_store.validate_index_root(Some(&next_root)).await?;
                    let validate_ms = validate_started.elapsed().as_millis();
                    trace.phase(progress::AuthorPhase::Sync, read_cache);
                    let sync_started = Instant::now();
                    store.force_sync().context("force-sync catchup blocks")?;
                    let sync_ms = sync_started.elapsed().as_millis();
                    trace.phase(progress::AuthorPhase::Checkpoint, read_cache);
                    let checkpoint_started = Instant::now();
                    let mut next = state.clone();
                    next.root = cid_to_nhash(&next_root)?;
                    next.next_author += 1;
                    next.events_received = next.events_received.saturating_add(received);
                    next = coverage::commit_with_pubsub(
                        store,
                        coverage_directory,
                        state_file,
                        &state,
                        next,
                        author,
                        fetched.sources,
                        supplement,
                    )?;
                    append_checkpoint::AppendCheckpoint::retire(append_checkpoint_file)?;
                    let state = next;
                    trace.phase(progress::AuthorPhase::Saved, read_cache);
                    let (read_hits, read_misses, cache_bytes, cache_entries) =
                        read_cache.read_stats();
                    let (write_calls, submitted_write_bytes) = read_cache.write_stats();
                    eprintln!(
                        "Nostr catchup checkpoint: authors={}/{} interval={}..{} events_received={} author_events={} ids_scanned={} ids_restored={} fetch_ms={} append_ms={} validate_ms={} sync_ms={} checkpoint_ms={} elapsed_ms={} read_cache_hits={} read_cache_misses={} read_cache_bytes={} read_cache_entries={} store_write_calls={} store_submitted_write_bytes={}",
                        state.next_author,
                        author_count,
                        state.pass_since,
                        state.pass_until,
                        state.events_received,
                        received,
                        ids_scanned,
                        ids_restored,
                        fetch_ms,
                        append_ms,
                        validate_ms,
                        sync_ms,
                        checkpoint_started.elapsed().as_millis(),
                        author_started.elapsed().as_millis(),
                        read_hits,
                        read_misses,
                        cache_bytes,
                        cache_entries,
                        write_calls,
                        submitted_write_bytes
                    );
                    Ok((
                        next_root,
                        state,
                        pending,
                        compacted_this_run,
                        continuous,
                        window_events,
                    ))
                }
            },
        )
        .await;
        if let Some(outbox) = outbox_session.as_ref() {
            outbox.log_summary();
        }
        let (
            next_root,
            next_state,
            mut pending,
            next_compacted,
            next_continuous,
            mut window_events,
        ) = pipeline_result?;
        root = next_root;
        state = next_state;
        compacted_this_run = next_compacted;
        continuous = next_continuous;
        if !pending.is_empty() {
            let did_compact = if !compacted_this_run && compact_max_depth > 0 {
                let (compacted_root, compacted) =
                    compact_archive_before_commit(&event_store, &root, compact_max_depth).await?;
                root = compacted_root;
                compacted_this_run = true;
                compacted
            } else {
                false
            };
            (root, state) = flush_pending_author_batch(
                root,
                state,
                &mut pending,
                continuous.as_mut(),
                &mut window_events,
                &store,
                &event_store,
                &read_cache,
                &state_file,
                &coverage_directory,
                authors.len(),
                trace_append,
                &trace_budget,
                did_compact,
            )
            .await?;
        }
        if let Some(rt) = continuous.as_mut() {
            if state.next_author > window_start || rt.has_unpublished_root(&state.root) {
                rt.verify_and_publish(
                    &event_store,
                    &index_dir,
                    &state_file,
                    &state,
                    &root,
                    &window_events,
                )
                .await?;
            }
        }
        if publish_window.is_none() {
            break;
        }
    }
    Ok((root, state, continuous))
    }
    .await;

    if let Some(prefetcher) = relay_batch_prefetcher {
        prefetcher.shutdown().await;
    }
    if let Some(runtime) = pubsub_runtime {
        runtime.shutdown().await;
    }
    let (mut root, mut state, mut continuous) = window_loop_result?;

    if state.complete() && args.max_authors_per_run.is_none() && !*shutdown_rx.borrow() {
        if let Some(rt) = continuous.as_mut() {
            if rt.has_live_intake() {
                (root, state) = rt
                    .run_live_loop(
                        &store,
                        &event_store,
                        read_cache.as_ref(),
                        &index_dir,
                        &state_file,
                        root,
                        state,
                        shutdown_rx.clone(),
                    )
                    .await?;
            }
        }
    }
    if let Some(rt) = continuous {
        rt.shutdown().await;
    }
    let _ = root;
    #[cfg(feature = "lmdb")]
    if let Some(nvme_stats) = backing_store.nvme_stats() {
        eprintln!(
            "Nostr catchup nvme cache: hits={} misses={} warm_promotions={} writes={} corrupt_fallbacks={} rotations={} active_mib={} warm_mib={}",
            nvme_stats.hits,
            nvme_stats.misses,
            nvme_stats.warm_promotions,
            nvme_stats.writes,
            nvme_stats.corrupt_fallbacks,
            nvme_stats.rotations,
            nvme_stats.active_bytes / (1024 * 1024),
            nvme_stats.warm_bytes / (1024 * 1024),
        );
    }
    let mut output = serde_json::json!({
        "format": "hashtree/nostr-index-catchup@2",
        "root": state.root,
        "pass_since": state.pass_since,
        "pass_until": state.pass_until,
        "next_author": state.next_author,
        "author_count": authors.len(),
        "events_received": state.events_received,
        "complete": state.complete(),
    });
    output["coverage_head"] = serde_json::json!(state.coverage_head);
    output["source_mode"] = serde_json::json!(state.policy.source_mode);
    println!("{output}");
    Ok(())
}

#[derive(Default)]
struct PendingAuthorBatch {
    authors: Vec<coverage::BatchAuthorCoverage>,
    author_events: Vec<Vec<hashtree_nostr::StoredNostrEvent>>,
    events: Vec<hashtree_nostr::StoredNostrEvent>,
    fetch_ms: u128,
    started: Option<Instant>,
}

impl PendingAuthorBatch {
    fn is_empty(&self) -> bool {
        self.authors.is_empty()
    }

    fn push(
        &mut self,
        author: coverage::BatchAuthorCoverage,
        events: Vec<hashtree_nostr::StoredNostrEvent>,
        fetch_ms: u128,
        started: Instant,
    ) {
        self.authors.push(author);
        self.events.extend(events.iter().cloned());
        self.author_events.push(events);
        self.fetch_ms = self.fetch_ms.saturating_add(fetch_ms);
        if self.started.is_none() {
            self.started = Some(started);
        }
    }
}

pub(in crate::app::nostr_index) async fn compact_archive_before_commit<S: hashtree_core::Store>(
    event_store: &NostrEventStore<read_cache::CatchupReadCache<S>>,
    root: &hashtree_core::Cid,
    compact_max_depth: usize,
) -> Result<(hashtree_core::Cid, bool)> {
    if compact_max_depth == 0 {
        return Ok((root.clone(), false));
    }
    let started = Instant::now();
    let options = hashtree_nostr::NostrIndexCompactOptions {
        max_depth: compact_max_depth,
        ..Default::default()
    };
    let on_tree = |tree: &hashtree_nostr::NostrIndexTreeCompactReport| {
        eprintln!(
            "Nostr catchup compact: index={} compacted={} before_depth={} after_depth={} before_unary={} after_unary={} entries={} nodes_read={} kept_subtrees={} nodes_written={} opaque_verified={} elapsed_ms={}",
            tree.index.name(),
            tree.report.compacted,
            tree.report.before_depth,
            tree.report.after_depth,
            tree.report.before_max_consecutive_unary,
            tree.report.after_max_consecutive_unary,
            tree.report.entry_count,
            tree.report.nodes_read,
            tree.report.kept_subtrees,
            tree.report.nodes_written,
            tree.report.opaque_verified_subtrees,
            tree.elapsed_ms,
        );
    };
    let on_wave = |index: hashtree_nostr::NostrEventIndex,
                   wave: hashtree_index::CompactWaveProgress| {
        if wave.expanded_in_wave >= 256 || wave.next_expand == 0 {
            eprintln!(
                "Nostr catchup compact wave: index={} wave={} expanded={} total_reads={} kept={} next_expand={} elapsed_ms={}",
                index.name(),
                wave.wave,
                wave.expanded_in_wave,
                wave.total_nodes_read,
                wave.kept_so_far,
                wave.next_expand,
                started.elapsed().as_millis(),
            );
        }
    };
    let report = event_store
        .compact_index_trees_with_observers(root, options, Some(&on_tree), Some(&on_wave))
        .await
        .context("compact imbalanced catch-up index B-trees")?;
    if report.compacted_any {
        eprintln!(
            "Nostr catchup compact complete: compacted_trees={} total_elapsed_ms={}",
            report
                .trees
                .iter()
                .filter(|tree| tree.report.compacted)
                .count(),
            started.elapsed().as_millis(),
        );
    }
    Ok((report.root, report.compacted_any))
}

const MAX_WINDOW_VERIFY_SAMPLE: usize = 4_096;

fn collect_verify_sample(
    dst: &mut Vec<hashtree_nostr::StoredNostrEvent>,
    src: &[hashtree_nostr::StoredNostrEvent],
) {
    if src.is_empty() || dst.len() >= MAX_WINDOW_VERIFY_SAMPLE {
        return;
    }
    let remaining = MAX_WINDOW_VERIFY_SAMPLE - dst.len();
    if src.len() <= remaining {
        dst.extend(src.iter().cloned());
    } else {
        dst.push(src[0].clone());
        let step = (src.len() / remaining).max(1);
        for ev in src.iter().skip(1).step_by(step).take(remaining - 2) {
            dst.push(ev.clone());
        }
        if let Some(last) = src.last() {
            dst.push(last.clone());
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn flush_pending_author_batch<S: hashtree_core::Store>(
    root: hashtree_core::Cid,
    state: CatchupState,
    pending: &mut PendingAuthorBatch,
    continuous: Option<&mut continuous::ContinuousRuntime>,
    window_events: &mut Vec<hashtree_nostr::StoredNostrEvent>,
    store: &HashtreeStore,
    event_store: &NostrEventStore<read_cache::CatchupReadCache<S>>,
    read_cache: &Arc<read_cache::CatchupReadCache<S>>,
    state_file: &std::path::Path,
    coverage_directory: &std::path::Path,
    author_count: usize,
    trace_append: bool,
    trace_budget: &progress::TraceBudget,
    did_compact: bool,
) -> Result<(hashtree_core::Cid, CatchupState)> {
    let authors = std::mem::take(&mut pending.authors);
    let author_events = std::mem::take(&mut pending.author_events);
    let mut raw_events = std::mem::take(&mut pending.events);
    let (live_count, hydrated_count) = match continuous {
        Some(rt) => {
            let live_events = rt.drain_live_events();
            let live_len = live_events.len();
            raw_events.extend(live_events);
            let hydrate_report = rt
                .hydrate_references(event_store, Some(&root), &raw_events)
                .await;
            let hydrated_len = hydrate_report.events.len();
            if hydrated_len > 0 {
                raw_events.extend(hydrate_report.events);
            }
            (live_len, hydrated_len)
        }
        None => (0, 0),
    };
    let fetch_ms = std::mem::take(&mut pending.fetch_ms);
    let batch_started = pending.started.take().unwrap_or_else(Instant::now);

    let batch_authors = authors.len();
    let total_received: u64 = authors.iter().map(|author| author.received).sum();
    let last_ordinal = state.next_author + batch_authors - 1;
    let events = prepare_append_events(raw_events);
    collect_verify_sample(window_events, &events);

    let trace = progress::AppendTrace::new(trace_append, last_ordinal, trace_budget);
    trace.phase(progress::AuthorPhase::Reconcile, read_cache);
    let author_inputs = authors
        .iter()
        .zip(&author_events)
        .map(|(coverage, events)| (coverage.author.as_str(), events.as_slice()))
        .collect::<Vec<_>>();
    let reconciliation = event_store
        .reconcile_authors_note_ids_for_append(&root, &author_inputs)
        .await
        .with_context(|| format!("reconcile retained note IDs for batch ending {last_ordinal}"))?;
    let reconciled_root = reconciliation.root;
    let ids_scanned = reconciliation.entries_scanned;
    let ids_restored = reconciliation.ids_restored;

    let append_started = Instant::now();
    trace.phase(progress::AuthorPhase::Append, read_cache);
    let next_root = if events.is_empty() {
        reconciled_root
    } else {
        let observer = |mut row: hashtree_nostr::NostrAppendProgress| {
            row.batches = 1;
            trace.batch(row, read_cache);
        };
        let report = event_store
            .build_with_superseded_nodes_and_observer(
                Some(&reconciled_root),
                events,
                trace_append.then_some(&observer),
            )
            .await
            .with_context(|| {
                format!(
                    "append catchup author batch ending {}; {}",
                    last_ordinal,
                    store.physical_space_status()
                )
            })?;
        report
            .root
            .context("catchup writer discarded its nonempty base root")?
    };
    let append_ms = append_started.elapsed().as_millis();

    trace.phase(progress::AuthorPhase::Validate, read_cache);
    let validate_started = Instant::now();
    event_store.validate_index_root(Some(&next_root)).await?;
    let validate_ms = validate_started.elapsed().as_millis();

    trace.phase(progress::AuthorPhase::Sync, read_cache);
    let sync_started = Instant::now();
    if total_received > 0 || live_count > 0 || hydrated_count > 0 || ids_restored > 0 || did_compact
    {
        store.force_sync().context("force-sync catchup blocks")?;
    }
    let sync_ms = sync_started.elapsed().as_millis();

    trace.phase(progress::AuthorPhase::Checkpoint, read_cache);
    let checkpoint_started = Instant::now();
    let next_state = coverage::commit_batch_with_pubsub(
        store,
        coverage_directory,
        state_file,
        &state,
        cid_to_nhash(&next_root)?,
        authors,
    )?;
    trace.phase(progress::AuthorPhase::Saved, read_cache);

    let (read_hits, read_misses, cache_bytes, cache_entries) = read_cache.read_stats();
    let (write_calls, submitted_write_bytes) = read_cache.write_stats();
    eprintln!(
        "Nostr catchup checkpoint: authors={}/{} interval={}..{} events_received={} author_events={} live_events={} hydrated_events={} batch_authors={} ids_scanned={} ids_restored={} fetch_ms={} append_ms={} validate_ms={} sync_ms={} checkpoint_ms={} elapsed_ms={} read_cache_hits={} read_cache_misses={} read_cache_bytes={} read_cache_entries={} store_write_calls={} store_submitted_write_bytes={}",
        next_state.next_author,
        author_count,
        next_state.pass_since,
        next_state.pass_until,
        next_state.events_received,
        total_received,
        live_count,
        hydrated_count,
        batch_authors,
        ids_scanned,
        ids_restored,
        fetch_ms,
        append_ms,
        validate_ms,
        sync_ms,
        checkpoint_started.elapsed().as_millis(),
        batch_started.elapsed().as_millis(),
        read_hits,
        read_misses,
        cache_bytes,
        cache_entries,
        write_calls,
        submitted_write_bytes
    );
    Ok((next_root, next_state))
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use hashtree_core::{DirEntry, HashTree, HashTreeConfig, LinkType, MemoryStore};
    use hashtree_index::{BTree, BTreeOptions};
    use hashtree_nostr::stored_event_from_nostr_sdk_event;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    use super::*;
    use crate::app::args::{Cli, Commands, NostrIndexCommands};

    #[test]
    fn compact_max_depth_flag_defaults_to_zero_and_validates_bounds() {
        let base = vec![
            "htree",
            "nostr-index",
            "catch-up",
            "--root",
            "nhash1example",
            "--authors-file",
            "/tmp/authors.txt",
            "--since",
            "1700000000",
            "--relay",
            "wss://relay.example",
            "--kind",
            "1",
            "--kind",
            "5",
        ];
        let cli = Cli::try_parse_from(&base).unwrap();
        let Commands::NostrIndex { command } = cli.command else {
            panic!("expected nostr-index command");
        };
        let NostrIndexCommands::CatchUp { options: args } = *command.0 else {
            panic!("expected catch-up command");
        };
        assert_eq!(args.compact_max_depth, 0);

        let mut with_flag = base.clone();
        with_flag.extend(["--compact-max-depth", "8"]);
        let cli = Cli::try_parse_from(&with_flag).unwrap();
        let Commands::NostrIndex { command } = cli.command else {
            panic!("expected nostr-index command");
        };
        let NostrIndexCommands::CatchUp { options: args } = *command.0 else {
            panic!("expected catch-up command");
        };
        assert_eq!(args.compact_max_depth, 8);

        let mut too_large = base.clone();
        too_large.extend(["--compact-max-depth", "65"]);
        assert!(Cli::try_parse_from(&too_large).is_err());

        // Omitting --kind is allowed and represents all durable public kinds.
        let no_kinds = vec![
            "htree",
            "nostr-index",
            "catch-up",
            "--root",
            "nhash1example",
            "--authors-file",
            "/tmp/authors.txt",
            "--since",
            "1700000000",
            "--relay",
            "wss://relay.example",
        ];
        let cli = Cli::try_parse_from(&no_kinds).unwrap();
        let Commands::NostrIndex { command } = cli.command else {
            panic!("expected nostr-index command");
        };
        let NostrIndexCommands::CatchUp { options: args } = *command.0 else {
            panic!("expected catch-up command");
        };
        assert!(args.kinds.is_empty());
    }

    #[tokio::test]
    async fn compact_archive_before_commit_compacts_once_and_skips_healthy_archive() {
        let backing = Arc::new(MemoryStore::new());
        let read_cache = Arc::new(read_cache::CatchupReadCache::new(
            Arc::clone(&backing),
            16 * 1024 * 1024,
        ));
        let event_store = NostrEventStore::new(Arc::clone(&read_cache))
            .with_index_read_concurrency(2)
            .with_index_write_buffer_bytes(1024 * 1024);

        let keys = Keys::generate();
        let mut events = vec![
            stored_event_from_nostr_sdk_event(
                &EventBuilder::new(Kind::Metadata, r#"{"name":"alice"}"#)
                    .custom_created_at(Timestamp::from(1_700_000_000))
                    .sign_with_keys(&keys)
                    .unwrap(),
            ),
            stored_event_from_nostr_sdk_event(
                &EventBuilder::new(Kind::Custom(30023), "article")
                    .tag(Tag::identifier("slug"))
                    .custom_created_at(Timestamp::from(1_700_000_001))
                    .sign_with_keys(&keys)
                    .unwrap(),
            ),
        ];
        for i in 0..16u64 {
            events.push(stored_event_from_nostr_sdk_event(
                &EventBuilder::text_note(format!("note {i}"))
                    .tag(Tag::hashtag(format!("tag-{i}")))
                    .custom_created_at(Timestamp::from(1_700_000_010 + i))
                    .sign_with_keys(&keys)
                    .unwrap(),
            ));
        }

        let built = event_store.build(None, events).await.unwrap().unwrap();
        let mut manifest = event_store.get_manifest(Some(&built)).await.unwrap();
        let ht = HashTree::new(HashTreeConfig::new(Arc::clone(&read_cache)));
        let btree = BTree::new(Arc::clone(&read_cache), BTreeOptions::default());
        let orig_by_time = manifest.by_time.clone().unwrap();
        let entries = btree.links_entries(Some(&orig_by_time)).await.unwrap();
        let escaped = hashtree_index::escape_key(&entries[0].0);
        let mut wrapped = orig_by_time;
        for _ in 0..12 {
            wrapped = ht
                .put_directory(vec![DirEntry::from_cid(escaped.clone(), &wrapped)
                    .with_size(entries.len() as u64)
                    .with_link_type(LinkType::Dir)])
                .await
                .unwrap();
        }
        manifest.by_time = Some(wrapped);
        let skewed = event_store
            .write_bulk_index_manifest(&std::collections::BTreeMap::from([
                (hashtree_nostr::NostrEventIndex::ById, manifest.by_id),
                (
                    hashtree_nostr::NostrEventIndex::ByAuthorTime,
                    manifest.by_author_time,
                ),
                (
                    hashtree_nostr::NostrEventIndex::ByAuthorKindTime,
                    manifest.by_author_kind_time,
                ),
                (
                    hashtree_nostr::NostrEventIndex::ByKindTime,
                    manifest.by_kind_time,
                ),
                (
                    hashtree_nostr::NostrEventIndex::ByKindTimeAuthor,
                    manifest.by_kind_time_author,
                ),
                (hashtree_nostr::NostrEventIndex::ByTime, manifest.by_time),
                (hashtree_nostr::NostrEventIndex::ByTag, manifest.by_tag),
                (
                    hashtree_nostr::NostrEventIndex::Replaceable,
                    manifest.replaceable,
                ),
                (
                    hashtree_nostr::NostrEventIndex::ParameterizedReplaceable,
                    manifest.parameterized_replaceable,
                ),
            ]))
            .await
            .unwrap()
            .unwrap();

        let (compacted, did_compact) = compact_archive_before_commit(&event_store, &skewed, 8)
            .await
            .unwrap();
        assert!(did_compact);
        assert_ne!(compacted, skewed);
        let after_manifest = event_store.get_manifest(Some(&compacted)).await.unwrap();
        let probe = btree
            .probe_link_tree_depth(after_manifest.by_time.as_ref().unwrap())
            .await
            .unwrap();
        assert!(probe.max_depth <= 2, "got {probe:?}");
        assert_eq!(probe.max_consecutive_unary, 0);

        let (second, did_compact_again) =
            compact_archive_before_commit(&event_store, &compacted, 8)
                .await
                .unwrap();
        assert!(!did_compact_again);
        assert_eq!(second, compacted);
    }

    #[test]
    fn catchup_cli_parses_continuous_native_publish_and_live_flags() {
        let cli = crate::app::args::Cli::try_parse_from([
            "htree",
            "nostr-index",
            "catch-up",
            "--root",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "--authors-file",
            "/tmp/authors.txt",
            "--since",
            "1700000000",
            "--relay",
            "wss://r1.example",
            "--publish-every-authors",
            "1024",
            "--live-relay",
            "wss://live.example",
            "--verify-endpoint",
            "https://cdn.example",
            "--verify-sample-events",
            "64",
            "--tree-name",
            "nostr-event-index",
            "--publish-relay",
            "wss://p1.example",
            "--publish-relay",
            "wss://p2.example",
            "--min-confirmed-relays",
            "2",
            "--outbox-current-file",
            "/tmp/current.json",
        ])
        .expect("parse continuous catch-up args");
        let crate::app::args::Commands::NostrIndex { command } = cli.command else {
            panic!("expected nostr-index");
        };
        let crate::app::args::NostrIndexCommands::CatchUp { options } = *command.0 else {
            panic!("expected catch-up");
        };
        assert_eq!(options.continuous.publish_every_authors, Some(1024));
        assert_eq!(options.continuous.live_relays, vec!["wss://live.example"]);
        assert_eq!(
            options.continuous.verify_endpoint.as_deref(),
            Some("https://cdn.example")
        );
        assert_eq!(
            options.continuous.tree_name.as_deref(),
            Some("nostr-event-index")
        );
        assert_eq!(options.continuous.min_confirmed_relays, 2);
        assert!(!options.continuous.skip_quote_hydration);
        assert_eq!(options.continuous.hydrate_timeout_secs, 5);
        assert_eq!(options.continuous.hydrate_max_targets, 256);
    }
}
