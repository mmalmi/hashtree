//! Native Rust continuous/oneshot Nostr post-search catalog syncer (`htree socialgraph sync-post-search`).
//!
//! Drop-in compatible with `iris-social/scripts/sync-social-post-search.ts`:
//! resumes directly from the same `state.sqlite` + `blocks/` directory and produces
//! canonical `iris-social/routed-post-search-catalog@6` catalogs readable by `@hashtree/nostr`.

pub mod http_store;
pub mod snapshot_stream;
pub mod state_db;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use hashtree_core::{nhash_decode, nhash_encode, sha256, to_hex, Cid, Hash};
use hashtree_index::routed::{
    append_batch_run, backfill_routed_run_timestamps, build_routed_base_run, compact_routed_runs,
    complete_compaction, create_leveled_run_state, open_routed_run, plan_publication,
    prune_routed_run, LeveledRunState, RoutedBaseRunBuildOptions, RoutedCompactionOptions,
    RoutedRunPruneOutcome, SearchDocument, StoredDocument,
};
use hashtree_nostr::search::{
    author_cap_for_distance, can_admit_author_event, create_enriched_post_search_document,
    enriched_search_fields, estimate_event_tokens, extract_valid_deletion_keys,
    is_useful_search_event, non_kind1_cap_for_distance, verify_stored_event, write_routed_catalog,
    RoutedCatalogRunInput, WriteRoutedCatalogInput, POST_SEARCH_ROUTED_CATALOG_PIN_PLANNING_LIMIT,
};
use hashtree_nostr::{NostrEventManifest, StoredNostrEvent, HASHTREE_LABEL, HASHTREE_ROOT_KIND};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::json;

use self::http_store::{
    broadcast_event_to_relays, DaemonCredentials, HttpDaemonStore, BATCH_MAX_BYTES,
    BATCH_MAX_ITEMS, CHECK_CHUNK_SIZE,
};
use self::snapshot_stream::SnapshotReader;
use self::state_db::{
    load_graph_distances, load_profiles, ordered_graph_authors, read_snapshot_root,
    write_json_atomic, AuthorBackfillRecord, ExclusiveWorkLock, ShardedFsStore, StateDb,
};

const ALL_TIME_CURSOR_KIND: i64 = -1;
const MAX_BATCH_TOKEN_ESTIMATE: usize = 650_000;
const DOC_TARGET_PAGE_BYTES: usize = 65_536;
const POSTING_TARGET_PAGE_BYTES: usize = 131_072;
const TERM_TARGET_PAGE_BYTES: usize = 65_536;
const EMPTY_AUTHOR_RECHECK_SECS: u64 = 21_600;
const POST_SEARCH_POINTER_CONTENT_FORMAT: &str = "iris-social/post-search-pointer@1";

const DEFAULT_RELAYS: &[&str] = &[
    "wss://temp.iris.to",
    "wss://vault.iris.to",
    "wss://relay.primal.net",
    "wss://relay.nostr.net",
    "wss://relay.ditto.pub",
];

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct PostSearchSyncArgs {
    /// Working directory storing state.sqlite, blocks/, and status.json
    #[arg(long)]
    pub(crate) work_dir: PathBuf,
    /// Loopback Hashtree daemon URL
    #[arg(long, default_value = "http://127.0.0.1:8080")]
    pub(crate) daemon_url: String,
    /// Path to daemon Basic auth cookie file (user:pass)
    #[arg(long)]
    pub(crate) daemon_auth_file: PathBuf,
    /// Path to archive checkpoint JSON containing candidate.state.root or root
    #[arg(long)]
    pub(crate) checkpoint_file: PathBuf,
    /// Publisher secret key file (nsec or 64-hex). Required unless using --as.
    #[arg(long)]
    pub(crate) identity_key_file: Option<PathBuf>,
    /// Published Hashtree tree name
    #[arg(long, default_value = "nostr-post-search")]
    pub(crate) tree_name: String,
    /// Optional profiles-snapshot.json file for author name enrichment
    #[arg(long)]
    pub(crate) profiles_file: Option<PathBuf>,
    /// Optional forward-authors.tsv file (pubkey\tdistance) for WoT-ordered backfill
    #[arg(long)]
    pub(crate) graph_authors_file: Option<PathBuf>,
    /// Comma-separated Nostr relay URLs for pointer publication
    #[arg(long)]
    pub(crate) relays: Option<String>,
    /// Max documents per level-0 batch (1..=5000)
    #[arg(long, default_value_t = 2500)]
    pub(crate) batch_size: usize,
    /// Max backfill events in oneshot mode
    #[arg(long, default_value_t = 30000)]
    pub(crate) max_backfill: usize,
    /// Max runtime in seconds in oneshot mode
    #[arg(long, default_value_t = 480)]
    pub(crate) max_runtime_secs: u64,
    /// Concurrent archive block reads against the local daemon
    #[arg(long, default_value_t = 32)]
    pub(crate) read_concurrency: usize,
    /// Upload concurrency (kept for CLI parity with sync-social-post-search.ts)
    #[arg(long, default_value_t = 2)]
    pub(crate) upload_concurrency: usize,
    /// Publish catalog checkpoint every N newly indexed documents
    #[arg(long, default_value_t = 25000)]
    pub(crate) publish_every_docs: u64,
    /// Publish catalog checkpoint at least every N seconds when new docs exist
    #[arg(long, default_value_t = 1800)]
    pub(crate) publish_interval_secs: u64,
    /// Sleep seconds between completed passes in --continuous mode
    #[arg(long, default_value_t = 30)]
    pub(crate) idle_sleep_secs: u64,
    /// Run continuously until SIGINT/SIGTERM
    #[arg(long, default_value_t = false)]
    pub(crate) continuous: bool,
    /// Build and upload without pinning or publishing Nostr pointer
    #[arg(long, default_value_t = false)]
    pub(crate) skip_publish: bool,
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct PostSearchPruneArgs {
    /// Working directory storing state.sqlite, blocks/, and status.json
    #[arg(long)]
    pub(crate) work_dir: PathBuf,
    /// Loopback Hashtree daemon URL
    #[arg(long, default_value = "http://127.0.0.1:8080")]
    pub(crate) daemon_url: String,
    /// Path to daemon Basic auth cookie file (user:pass)
    #[arg(long)]
    pub(crate) daemon_auth_file: PathBuf,
    /// Path to archive checkpoint JSON containing candidate.state.root or root
    #[arg(long)]
    pub(crate) checkpoint_file: PathBuf,
    /// Publisher secret key file (nsec or 64-hex). Required unless using --as.
    #[arg(long)]
    pub(crate) identity_key_file: Option<PathBuf>,
    /// Published Hashtree tree name
    #[arg(long, default_value = "nostr-post-search")]
    pub(crate) tree_name: String,
    /// Optional file of pubkeys to remove (64-hex or `<pubkey>\t<distance>` TSV)
    #[arg(long)]
    pub(crate) exclude_authors_file: Option<PathBuf>,
    /// Optional file of pubkeys to KEEP (64-hex or `<pubkey>\t<distance>` TSV);
    /// any document authored by a pubkey outside this set is pruned.
    #[arg(long)]
    pub(crate) keep_authors_file: Option<PathBuf>,
    /// Comma-separated Nostr relay URLs for pointer publication
    #[arg(long)]
    pub(crate) relays: Option<String>,
    /// Build and upload without pinning or publishing Nostr pointer
    #[arg(long, default_value_t = false)]
    pub(crate) skip_publish: bool,
    /// Scan runs and report how many documents would be pruned without modifying state or publishing
    #[arg(long, default_value_t = false)]
    pub(crate) dry_run: bool,
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn file_mtime_secs(path: Option<&Path>) -> u64 {
    path.and_then(|p| fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

fn parse_publisher_keys(identity_key_file: Option<&Path>) -> Result<Keys> {
    let Some(identity_key_file) = identity_key_file else {
        return hashtree_cli::config::command_signer()
            .cloned()
            .context("Specify --as or --identity-key-file");
    };
    let raw = fs::read_to_string(identity_key_file)
        .with_context(|| format!("read identity key file {}", identity_key_file.display()))?;
    let token = raw
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow!("identity key file is empty"))?;
    Keys::parse(token).map_err(|e| anyhow!("invalid publisher secret key: {e}"))
}

fn parse_relays(relays_opt: Option<&str>) -> Vec<String> {
    match relays_opt {
        Some(raw) => raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        None => DEFAULT_RELAYS.iter().map(|s| (*s).to_owned()).collect(),
    }
}

pub(crate) async fn run_post_search_sync(args: PostSearchSyncArgs) -> Result<()> {
    fs::create_dir_all(&args.work_dir)?;
    let blocks_dir = args.work_dir.join("blocks");
    let local_store = Arc::new(ShardedFsStore::new(blocks_dir)?);
    let db_path = args.work_dir.join("state.sqlite");
    let _lock = ExclusiveWorkLock::acquire(&db_path)?;
    let mut db = StateDb::open(&db_path)?;

    let auth_raw = fs::read_to_string(&args.daemon_auth_file)
        .with_context(|| format!("read daemon auth file {}", args.daemon_auth_file.display()))?;
    let creds = DaemonCredentials::parse(&auth_raw)?;
    let remote_store = Arc::new(HttpDaemonStore::new(
        args.daemon_url.clone(),
        &creds,
        65_536,
    )?);
    let snapshot_reader = SnapshotReader::new(Arc::clone(&remote_store), args.read_concurrency);

    let publisher_keys = parse_publisher_keys(args.identity_key_file.as_deref())?;
    let publisher_id = publisher_keys.public_key().to_hex();
    let relays = parse_relays(args.relays.as_deref());
    let batch_size = args.batch_size.clamp(1, 5_000);

    let mut profiles_mtime = file_mtime_secs(args.profiles_file.as_deref());
    let mut profiles = load_profiles(args.profiles_file.as_deref());
    let mut graph_mtime = file_mtime_secs(args.graph_authors_file.as_deref());
    let mut graph_distances = load_graph_distances(args.graph_authors_file.as_deref());
    let mut sorted_authors = ordered_graph_authors(&graph_distances);
    let mut last_meta_refresh = Instant::now();

    let stopping = Arc::new(AtomicBool::new(false));
    {
        let stop_flag = Arc::clone(&stopping);
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            stop_flag.store(true, Ordering::SeqCst);
        });
        #[cfg(unix)]
        {
            let stop_flag = Arc::clone(&stopping);
            tokio::spawn(async move {
                if let Ok(mut sigterm) =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                {
                    sigterm.recv().await;
                    stop_flag.store(true, Ordering::SeqCst);
                }
            });
        }
    }

    let mut run_state: LeveledRunState = db
        .get_meta_json("leveled_runs")?
        .unwrap_or_else(|| create_leveled_run_state(batch_size as u64));
    let mut force_publish =
        upgrade_legacy_run_timestamps(&mut db, &local_store, &mut run_state).await?;
    let mut author_backfill_map = db.load_author_backfill_map()?;
    let mut author_cursor_idx = 0usize;
    let mut pending_backfill_saves: Vec<(String, AuthorBackfillRecord)> = Vec::new();

    let initial_catalog_docs: u64 = run_state.runs.iter().map(|r| r.document_count).sum();
    let last_published_docs: u64 = db.get_meta_json("last_published_docs")?.unwrap_or(0);
    let mut unpublished_docs = initial_catalog_docs.saturating_sub(last_published_docs);
    let mut unpublished_runs = 0u64;
    let mut del_added_since_publish = 0usize;
    let mut last_published_at = Instant::now();
    let mut last_batch_at = Instant::now();
    let mut last_snapshot_root_str = String::new();
    let mut snapshot_manifest: Option<NostrEventManifest> = None;
    let mut public_source_event_root = String::new();

    let mut pending_batch: Vec<StoredNostrEvent> = Vec::new();
    let mut pending_tokens = 0usize;
    let mut pending_seen_ids: HashSet<String> = HashSet::new();
    let mut pending_author_adds: HashMap<String, u64> = HashMap::new();
    let mut pending_author_other_adds: HashMap<String, u64> = HashMap::new();

    loop {
        let cycle_started = Instant::now();
        let deadline = if args.continuous {
            None
        } else {
            Some(cycle_started + Duration::from_secs(args.max_runtime_secs))
        };

        if last_meta_refresh.elapsed() >= Duration::from_secs(1_800) {
            last_meta_refresh = Instant::now();
            let next_pm = file_mtime_secs(args.profiles_file.as_deref());
            if next_pm > profiles_mtime {
                profiles = load_profiles(args.profiles_file.as_deref());
                profiles_mtime = next_pm;
            }
            let next_gm = file_mtime_secs(args.graph_authors_file.as_deref());
            if next_gm > graph_mtime {
                graph_distances = load_graph_distances(args.graph_authors_file.as_deref());
                sorted_authors = ordered_graph_authors(&graph_distances);
                graph_mtime = next_gm;
            }
        }

        let next_snapshot_str = read_snapshot_root(&args.checkpoint_file)?;
        let snapshot_changed = next_snapshot_str != last_snapshot_root_str;
        if snapshot_changed {
            let decoded = nhash_decode(&next_snapshot_str)?;
            let cid = Cid {
                hash: decoded.hash,
                key: decoded.decrypt_key,
            };
            public_source_event_root = nhash_encode(&decoded.hash)?;
            let manifest = snapshot_reader.load_manifest(&cid).await?;
            snapshot_manifest = Some(manifest);
            last_snapshot_root_str = next_snapshot_str.clone();
            println!(
                "{}",
                json!({
                    "event": "sync-start",
                    "engine": "rust-native",
                    "mode": if args.continuous { "continuous" } else { "oneshot" },
                    "snapshotRoot": next_snapshot_str,
                    "publisherId": publisher_id,
                    "profilesLoaded": profiles.len(),
                    "graphAuthorsLoaded": graph_distances.len(),
                    "batchSize": batch_size,
                    "readConcurrency": args.read_concurrency,
                    "publishEveryDocs": args.publish_every_docs,
                    "publishIntervalSecs": args.publish_interval_secs,
                })
            );

            // Sweep recent kind-5 deletions.
            let mut del_cursor = db.get_kind_cursor(5)?;
            let stop_del = del_cursor
                .newest_created_at
                .zip(del_cursor.newest_event_id.as_deref());
            let max_sweep = if stop_del.is_some() { 3_000 } else { 2_000 };
            let (del_events, first_del) = snapshot_reader
                .fetch_recent_by_kind(snapshot_manifest.as_ref().unwrap(), 5, max_sweep, stop_del)
                .await?;
            let valid_del_keys: Vec<String> = par_map(&del_events, |ev| {
                if verify_stored_event(ev) {
                    extract_valid_deletion_keys(ev)
                } else {
                    Vec::new()
                }
            })
            .into_iter()
            .flatten()
            .collect();
            del_added_since_publish += db.insert_deletion_keys(&valid_del_keys)?;
            if let Some((ts, id)) = first_del {
                del_cursor.newest_created_at = Some(ts);
                del_cursor.newest_event_id = Some(id);
                db.save_kind_cursor(&del_cursor)?;
            }

            // Forward pass over newest events via `by-time`.
            let mut time_cursor = db.get_kind_cursor(ALL_TIME_CURSOR_KIND)?;
            let stop_at = time_cursor
                .newest_created_at
                .zip(time_cursor.newest_event_id.as_deref());
            let max_forward = if stop_at.is_some() { 20_000 } else { 2_000 };
            let (cand_events, forward_scanned, first_seen) = snapshot_reader
                .fetch_recent_by_time(
                    snapshot_manifest.as_ref().unwrap(),
                    max_forward,
                    stop_at,
                    |id| pending_seen_ids.contains(id) || db.is_seen(id).unwrap_or(false),
                )
                .await?;

            // Parallel pre-filter + libsecp256k1 signature verification across all CPU cores!
            let verified_events = verify_and_filter_events(cand_events, &db, &pending_seen_ids)?;
            let mut forward_added = 0usize;
            for ev in verified_events {
                if admit_verified_event(
                    ev,
                    &mut db,
                    &local_store,
                    &profiles,
                    &graph_distances,
                    &mut run_state,
                    &mut pending_batch,
                    &mut pending_tokens,
                    &mut pending_seen_ids,
                    &mut pending_author_adds,
                    &mut pending_author_other_adds,
                    &mut unpublished_docs,
                    &mut unpublished_runs,
                    &mut last_batch_at,
                    batch_size,
                    None,
                )
                .await?
                {
                    forward_added += 1;
                }
            }
            if let Some((ts, id)) = first_seen {
                time_cursor.newest_created_at = Some(ts);
                time_cursor.newest_event_id = Some(id);
                flush_pending_batch(
                    &mut db,
                    &local_store,
                    &profiles,
                    &mut run_state,
                    &mut pending_batch,
                    &mut pending_tokens,
                    &mut pending_seen_ids,
                    &mut pending_author_adds,
                    &mut pending_author_other_adds,
                    &mut unpublished_docs,
                    &mut unpublished_runs,
                    &mut last_batch_at,
                    batch_size,
                    Some(&time_cursor),
                )
                .await?;
                println!(
                    "{}",
                    json!({
                        "event": "forward-pass-done",
                        "scanned": forward_scanned,
                        "added": forward_added,
                    })
                );
            }
        }

        let manifest = snapshot_manifest
            .as_ref()
            .ok_or_else(|| anyhow!("missing loaded snapshot manifest"))?;

        // Publish immediately if we upgraded legacy runs or already have >= publish_every_docs unpublished.
        if force_publish
            || should_publish(
                unpublished_docs,
                last_published_at,
                args.publish_every_docs,
                args.publish_interval_secs,
            )
        {
            flush_pending_batch(
                &mut db,
                &local_store,
                &profiles,
                &mut run_state,
                &mut pending_batch,
                &mut pending_tokens,
                &mut pending_seen_ids,
                &mut pending_author_adds,
                &mut pending_author_other_adds,
                &mut unpublished_docs,
                &mut unpublished_runs,
                &mut last_batch_at,
                batch_size,
                None,
            )
            .await?;
            publish_updated_catalog(
                &args,
                &mut db,
                &local_store,
                &remote_store,
                &run_state,
                &publisher_keys,
                &publisher_id,
                &relays,
                &last_snapshot_root_str,
                &public_source_event_root,
                unpublished_docs,
                unpublished_runs,
                del_added_since_publish,
                force_publish,
            )
            .await?;
            force_publish = false;
            unpublished_docs = 0;
            unpublished_runs = 0;
            del_added_since_publish = 0;
            last_published_at = Instant::now();
        }

        // WoT-ordered author backfill via `by-author-kind-time` with concurrent author prefetching
        // and bounded 512-key page streaming (no wasted HDD reads!).
        let mut backfill_added = 0usize;
        let mut authors_visited = 0usize;
        let mut author_pass_done = true;
        let now_sec = unix_now_secs();
        let author_prefetch_window = args.read_concurrency.clamp(8, 24);
        let mut prefetched_until_idx = author_cursor_idx;

        while author_cursor_idx < sorted_authors.len()
            && !stopping.load(Ordering::SeqCst)
            && deadline.is_none_or(|d| Instant::now() < d)
        {
            let (pubkey, distance) = sorted_authors[author_cursor_idx].clone();
            if let Some(prev) = author_backfill_map.get(&pubkey) {
                if prev.hit_cap
                    || prev.events_found > 0
                    || now_sec.saturating_sub(prev.scanned_at) < EMPTY_AUTHOR_RECHECK_SECS
                {
                    author_cursor_idx += 1;
                    continue;
                }
            }

            if author_cursor_idx >= prefetched_until_idx {
                let mut window_pks = Vec::with_capacity(author_prefetch_window);
                let mut scan_idx = author_cursor_idx;
                while scan_idx < sorted_authors.len() && window_pks.len() < author_prefetch_window {
                    let pk = &sorted_authors[scan_idx].0;
                    let skip = author_backfill_map.get(pk).is_some_and(|prev| {
                        prev.hit_cap
                            || prev.events_found > 0
                            || now_sec.saturating_sub(prev.scanned_at) < EMPTY_AUTHOR_RECHECK_SECS
                    });
                    if !skip {
                        window_pks.push(pk.clone());
                    }
                    scan_idx += 1;
                }
                prefetched_until_idx = scan_idx;
                if window_pks.len() > 1 {
                    snapshot_reader
                        .prefetch_author_window(
                            manifest,
                            &window_pks,
                            db.seen_set(),
                            author_prefetch_window,
                        )
                        .await;
                }
            }

            let total_cap = author_cap_for_distance(Some(distance));
            let non_kind1_cap = non_kind1_cap_for_distance(Some(distance));
            let kind1_primary = if total_cap == u64::MAX {
                u64::MAX
            } else {
                total_cap.saturating_sub(non_kind1_cap)
            };

            let (db_total, db_other) = db.author_counts(&pubkey)?;
            let mut cur_total = db_total + pending_author_adds.get(&pubkey).copied().unwrap_or(0);
            let mut cur_other =
                db_other + pending_author_other_adds.get(&pubkey).copied().unwrap_or(0);

            let mut author_events_found = 0u64;
            let mut phase_a_cursor: Option<(u64, String)> = None;
            let mut kind1_exhausted = true;
            let mut interrupted = false;

            // Phase A: Priority kind-1 notes streamed in 512-key pages up to kind1_primary.
            if cur_total < kind1_primary {
                let total_scan_cap = if kind1_primary == u64::MAX {
                    100_000usize
                } else {
                    (kind1_primary.saturating_mul(3)).min(100_000) as usize
                };
                let mut phase_scanned = 0usize;
                while cur_total < kind1_primary && phase_scanned < total_scan_cap && !interrupted {
                    let want_more = kind1_primary.saturating_sub(cur_total);
                    let page_cap = (want_more.saturating_mul(2).clamp(64, 512) as usize)
                        .min(total_scan_cap - phase_scanned);
                    let (cands, scanned, last_c) = snapshot_reader
                        .fetch_author_kind(
                            manifest,
                            &pubkey,
                            1,
                            phase_a_cursor.as_ref().map(|(ts, id)| (*ts, id.as_str())),
                            page_cap,
                            |id| pending_seen_ids.contains(id) || db.is_seen(id).unwrap_or(false),
                        )
                        .await?;
                    author_events_found += scanned as u64;
                    phase_scanned += scanned;
                    if let Some(c) = last_c {
                        phase_a_cursor = Some(c);
                    }
                    let verified = verify_and_filter_events(cands, &db, &pending_seen_ids)?;
                    for ev in verified {
                        if cur_total >= kind1_primary {
                            kind1_exhausted = false;
                            break;
                        }
                        if admit_verified_event(
                            ev,
                            &mut db,
                            &local_store,
                            &profiles,
                            &graph_distances,
                            &mut run_state,
                            &mut pending_batch,
                            &mut pending_tokens,
                            &mut pending_seen_ids,
                            &mut pending_author_adds,
                            &mut pending_author_other_adds,
                            &mut unpublished_docs,
                            &mut unpublished_runs,
                            &mut last_batch_at,
                            batch_size,
                            None,
                        )
                        .await?
                        {
                            backfill_added += 1;
                            cur_total += 1;
                        }
                        if stopping.load(Ordering::SeqCst)
                            || (args.continuous
                                && should_publish(
                                    unpublished_docs,
                                    last_published_at,
                                    args.publish_every_docs,
                                    args.publish_interval_secs,
                                ))
                            || (!args.continuous
                                && (backfill_added >= args.max_backfill
                                    || deadline.is_some_and(|d| Instant::now() >= d)))
                        {
                            interrupted = true;
                            break;
                        }
                    }
                    if scanned < page_cap {
                        break;
                    }
                    if cur_total >= kind1_primary || phase_scanned >= total_scan_cap {
                        kind1_exhausted = false;
                        break;
                    }
                }
            }

            // Phase B: All other non-noise kinds streamed in 512-key pages up to non_kind1_cap.
            if !interrupted && cur_other < non_kind1_cap && cur_total < total_cap {
                let total_scan_cap = if non_kind1_cap == u64::MAX {
                    100_000usize
                } else {
                    (non_kind1_cap.saturating_mul(4)).min(100_000) as usize
                };
                let mut phase_scanned = 0usize;
                let mut other_cursor: Option<String> = None;
                while cur_other < non_kind1_cap
                    && cur_total < total_cap
                    && phase_scanned < total_scan_cap
                    && !interrupted
                {
                    let want_more = non_kind1_cap
                        .saturating_sub(cur_other)
                        .min(total_cap.saturating_sub(cur_total));
                    let page_cap = (want_more.saturating_mul(2).clamp(64, 512) as usize)
                        .min(total_scan_cap - phase_scanned);
                    let (cands, scanned, next_c, exhausted) = snapshot_reader
                        .fetch_author_other_kinds_page(
                            manifest,
                            &pubkey,
                            other_cursor.as_deref(),
                            page_cap,
                            |id| pending_seen_ids.contains(id) || db.is_seen(id).unwrap_or(false),
                        )
                        .await?;
                    author_events_found += scanned as u64;
                    phase_scanned += scanned;
                    other_cursor = next_c;
                    let verified = verify_and_filter_events(cands, &db, &pending_seen_ids)?;
                    for ev in verified {
                        if cur_other >= non_kind1_cap || cur_total >= total_cap {
                            break;
                        }
                        if admit_verified_event(
                            ev,
                            &mut db,
                            &local_store,
                            &profiles,
                            &graph_distances,
                            &mut run_state,
                            &mut pending_batch,
                            &mut pending_tokens,
                            &mut pending_seen_ids,
                            &mut pending_author_adds,
                            &mut pending_author_other_adds,
                            &mut unpublished_docs,
                            &mut unpublished_runs,
                            &mut last_batch_at,
                            batch_size,
                            None,
                        )
                        .await?
                        {
                            backfill_added += 1;
                            cur_total += 1;
                            cur_other += 1;
                        }
                        if stopping.load(Ordering::SeqCst)
                            || (args.continuous
                                && should_publish(
                                    unpublished_docs,
                                    last_published_at,
                                    args.publish_every_docs,
                                    args.publish_interval_secs,
                                ))
                            || (!args.continuous
                                && (backfill_added >= args.max_backfill
                                    || deadline.is_some_and(|d| Instant::now() >= d)))
                        {
                            interrupted = true;
                            break;
                        }
                    }
                    if exhausted || other_cursor.is_none() {
                        break;
                    }
                }
            }

            // Phase C: Fill unused non-kind-1 budget with additional kind-1 notes up to total_cap.
            if !interrupted && !kind1_exhausted && cur_total < total_cap {
                let remaining = total_cap.saturating_sub(cur_total);
                let total_scan_cap = (remaining.saturating_mul(3)).min(100_000) as usize;
                let mut phase_scanned = 0usize;
                let mut phase_c_cursor = phase_a_cursor;
                while cur_total < total_cap && phase_scanned < total_scan_cap && !interrupted {
                    let want_more = total_cap.saturating_sub(cur_total);
                    let page_cap = (want_more.saturating_mul(2).clamp(64, 512) as usize)
                        .min(total_scan_cap - phase_scanned);
                    let (cands, scanned, last_c) = snapshot_reader
                        .fetch_author_kind(
                            manifest,
                            &pubkey,
                            1,
                            phase_c_cursor.as_ref().map(|(ts, id)| (*ts, id.as_str())),
                            page_cap,
                            |id| pending_seen_ids.contains(id) || db.is_seen(id).unwrap_or(false),
                        )
                        .await?;
                    author_events_found += scanned as u64;
                    phase_scanned += scanned;
                    if let Some(c) = last_c {
                        phase_c_cursor = Some(c);
                    }
                    let verified = verify_and_filter_events(cands, &db, &pending_seen_ids)?;
                    for ev in verified {
                        if cur_total >= total_cap {
                            break;
                        }
                        if admit_verified_event(
                            ev,
                            &mut db,
                            &local_store,
                            &profiles,
                            &graph_distances,
                            &mut run_state,
                            &mut pending_batch,
                            &mut pending_tokens,
                            &mut pending_seen_ids,
                            &mut pending_author_adds,
                            &mut pending_author_other_adds,
                            &mut unpublished_docs,
                            &mut unpublished_runs,
                            &mut last_batch_at,
                            batch_size,
                            None,
                        )
                        .await?
                        {
                            backfill_added += 1;
                            cur_total += 1;
                        }
                        if stopping.load(Ordering::SeqCst)
                            || (args.continuous
                                && should_publish(
                                    unpublished_docs,
                                    last_published_at,
                                    args.publish_every_docs,
                                    args.publish_interval_secs,
                                ))
                            || (!args.continuous
                                && (backfill_added >= args.max_backfill
                                    || deadline.is_some_and(|d| Instant::now() >= d)))
                        {
                            interrupted = true;
                            break;
                        }
                    }
                    if scanned < page_cap {
                        break;
                    }
                }
            }

            if interrupted {
                db.save_author_backfill_batch(&pending_backfill_saves)?;
                pending_backfill_saves.clear();
                flush_pending_batch(
                    &mut db,
                    &local_store,
                    &profiles,
                    &mut run_state,
                    &mut pending_batch,
                    &mut pending_tokens,
                    &mut pending_seen_ids,
                    &mut pending_author_adds,
                    &mut pending_author_other_adds,
                    &mut unpublished_docs,
                    &mut unpublished_runs,
                    &mut last_batch_at,
                    batch_size,
                    None,
                )
                .await?;
                if args.continuous
                    && should_publish(
                        unpublished_docs,
                        last_published_at,
                        args.publish_every_docs,
                        args.publish_interval_secs,
                    )
                {
                    publish_updated_catalog(
                        &args,
                        &mut db,
                        &local_store,
                        &remote_store,
                        &run_state,
                        &publisher_keys,
                        &publisher_id,
                        &relays,
                        &last_snapshot_root_str,
                        &public_source_event_root,
                        unpublished_docs,
                        unpublished_runs,
                        del_added_since_publish,
                        false,
                    )
                    .await?;
                    unpublished_docs = 0;
                    unpublished_runs = 0;
                    del_added_since_publish = 0;
                    last_published_at = Instant::now();
                }
                author_pass_done = false;
                break;
            }

            let rec = AuthorBackfillRecord {
                scanned_at: unix_now_secs(),
                events_found: author_events_found,
                hit_cap: cur_total >= total_cap,
            };
            pending_backfill_saves.push((pubkey.clone(), rec));
            if pending_backfill_saves.len() >= 250 {
                db.save_author_backfill_batch(&pending_backfill_saves)?;
                pending_backfill_saves.clear();
            }
            author_backfill_map.insert(pubkey, rec);
            author_cursor_idx += 1;
            authors_visited += 1;
        }

        if author_pass_done && author_cursor_idx >= sorted_authors.len() {
            author_cursor_idx = 0;
        }
        db.save_author_backfill_batch(&pending_backfill_saves)?;
        pending_backfill_saves.clear();
        flush_pending_batch(
            &mut db,
            &local_store,
            &profiles,
            &mut run_state,
            &mut pending_batch,
            &mut pending_tokens,
            &mut pending_seen_ids,
            &mut pending_author_adds,
            &mut pending_author_other_adds,
            &mut unpublished_docs,
            &mut unpublished_runs,
            &mut last_batch_at,
            batch_size,
            None,
        )
        .await?;
        println!(
            "{}",
            json!({
                "event": "author-backfill-pass-done",
                "authorsVisited": authors_visited,
                "authorCursorIdx": author_cursor_idx,
                "totalAuthors": sorted_authors.len(),
                "added": backfill_added,
                "passComplete": author_pass_done,
            })
        );

        if !args.continuous || force_publish || (author_pass_done && unpublished_docs > 0) {
            publish_updated_catalog(
                &args,
                &mut db,
                &local_store,
                &remote_store,
                &run_state,
                &publisher_keys,
                &publisher_id,
                &relays,
                &last_snapshot_root_str,
                &public_source_event_root,
                unpublished_docs,
                unpublished_runs,
                del_added_since_publish,
                force_publish,
            )
            .await?;
            force_publish = false;
            unpublished_docs = 0;
            unpublished_runs = 0;
            del_added_since_publish = 0;
            last_published_at = Instant::now();
        }

        if !args.continuous || stopping.load(Ordering::SeqCst) {
            break;
        }
        if author_pass_done {
            let sleep_until = Instant::now() + Duration::from_secs(args.idle_sleep_secs);
            while !stopping.load(Ordering::SeqCst) && Instant::now() < sleep_until {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }

    Ok(())
}

fn should_publish(
    unpublished_docs: u64,
    last_published_at: Instant,
    publish_every_docs: u64,
    publish_interval_secs: u64,
) -> bool {
    unpublished_docs >= publish_every_docs
        || (unpublished_docs > 0
            && last_published_at.elapsed() >= Duration::from_secs(publish_interval_secs))
}

fn verify_and_filter_events(
    events: Vec<StoredNostrEvent>,
    db: &StateDb,
    pending_seen: &HashSet<String>,
) -> Result<Vec<StoredNostrEvent>> {
    // 1. Cheap SQLite + content usefulness pre-filter before cryptographic verification.
    let mut candidates = Vec::with_capacity(events.len());
    for ev in events {
        let id = ev.id.to_lowercase();
        let pk = ev.pubkey.to_lowercase();
        if pending_seen.contains(&id) || db.is_seen(&id)? {
            continue;
        }
        if db.is_deleted(&format!("{id}:{pk}"))? {
            continue;
        }
        if !is_useful_search_event(&ev) {
            continue;
        }
        candidates.push(ev);
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    // 2. Parallel C libsecp256k1 Schnorr signature verification across all CPU cores!
    let valid_flags = par_map(&candidates, verify_stored_event);
    Ok(candidates
        .into_iter()
        .zip(valid_flags)
        .filter_map(|(ev, valid)| valid.then_some(ev))
        .collect())
}

fn par_map<T: Sync, R: Send, F: Fn(&T) -> R + Sync>(items: &[T], f: F) -> Vec<R> {
    if items.len() <= 1 {
        return items.iter().map(f).collect();
    }
    let threads = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let chunk_size = items.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(|| chunk.iter().map(&f).collect::<Vec<R>>()))
            .collect();
        let mut out = Vec::with_capacity(items.len());
        for handle in handles {
            match handle.join() {
                Ok(mut part) => out.append(&mut part),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        out
    })
}

#[allow(clippy::too_many_arguments)]
async fn admit_verified_event(
    ev: StoredNostrEvent,
    db: &mut StateDb,
    local_store: &Arc<ShardedFsStore>,
    profiles: &HashMap<String, Vec<String>>,
    graph_distances: &HashMap<String, u32>,
    run_state: &mut LeveledRunState,
    pending_batch: &mut Vec<StoredNostrEvent>,
    pending_tokens: &mut usize,
    pending_seen_ids: &mut HashSet<String>,
    pending_author_adds: &mut HashMap<String, u64>,
    pending_author_other_adds: &mut HashMap<String, u64>,
    unpublished_docs: &mut u64,
    unpublished_runs: &mut u64,
    last_batch_at: &mut Instant,
    batch_size: usize,
    cursor: Option<&state_db::KindCursorRow>,
) -> Result<bool> {
    let id = ev.id.to_lowercase();
    let pk = ev.pubkey.to_lowercase();
    if !graph_distances.is_empty() && !graph_distances.contains_key(&pk) {
        return Ok(false);
    }
    if pending_seen_ids.contains(&id) || db.is_seen(&id)? {
        return Ok(false);
    }
    let (db_total, db_other) = db.author_counts(&pk)?;
    let total_author = db_total + pending_author_adds.get(&pk).copied().unwrap_or(0);
    let other_author = if ev.kind == 1 {
        0
    } else {
        db_other + pending_author_other_adds.get(&pk).copied().unwrap_or(0)
    };
    if !can_admit_author_event(
        ev.kind,
        total_author,
        other_author,
        graph_distances.get(&pk).copied(),
    ) {
        return Ok(false);
    }

    let est = estimate_event_tokens(&ev);
    if !pending_batch.is_empty()
        && (pending_batch.len() >= batch_size || *pending_tokens + est > MAX_BATCH_TOKEN_ESTIMATE)
    {
        flush_pending_batch(
            db,
            local_store,
            profiles,
            run_state,
            pending_batch,
            pending_tokens,
            pending_seen_ids,
            pending_author_adds,
            pending_author_other_adds,
            unpublished_docs,
            unpublished_runs,
            last_batch_at,
            batch_size,
            cursor,
        )
        .await?;
    }

    pending_seen_ids.insert(id);
    *pending_author_adds.entry(pk.clone()).or_insert(0) += 1;
    if ev.kind != 1 {
        *pending_author_other_adds.entry(pk).or_insert(0) += 1;
    }
    pending_batch.push(ev);
    *pending_tokens += est;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn flush_pending_batch(
    db: &mut StateDb,
    local_store: &Arc<ShardedFsStore>,
    profiles: &HashMap<String, Vec<String>>,
    run_state: &mut LeveledRunState,
    pending_batch: &mut Vec<StoredNostrEvent>,
    pending_tokens: &mut usize,
    pending_seen_ids: &mut HashSet<String>,
    pending_author_adds: &mut HashMap<String, u64>,
    pending_author_other_adds: &mut HashMap<String, u64>,
    unpublished_docs: &mut u64,
    unpublished_runs: &mut u64,
    last_batch_at: &mut Instant,
    batch_size: usize,
    cursor: Option<&state_db::KindCursorRow>,
) -> Result<()> {
    if pending_batch.is_empty() {
        if let Some(c) = cursor {
            db.save_kind_cursor(c)?;
        }
        return Ok(());
    }
    let batch_events = std::mem::take(pending_batch);
    *pending_tokens = 0;

    // Parallel document enrichment (stemming + topic classification) across all CPU cores!
    let mut docs: Vec<SearchDocument> = Vec::with_capacity(batch_events.len());
    let mut kept_events: Vec<StoredNostrEvent> = Vec::with_capacity(batch_events.len());
    let enriched: Vec<SearchDocument> = par_map(&batch_events, |ev| {
        let pk = ev.pubkey.to_lowercase();
        let names = profiles.get(&pk).map(Vec::as_slice).unwrap_or(&[]);
        create_enriched_post_search_document(ev, names)
    });
    for (ev, doc) in batch_events.into_iter().zip(enriched) {
        let too_large = doc.value.as_ref().is_some_and(|v| {
            serde_json::to_string(v).map_or(true, |escaped| {
                escaped.len() + 1_024 > hashtree_index::routed::PACKED_PAGE_MAX_VALUE_BYTES
            })
        });
        if too_large {
            println!(
                "{}",
                json!({
                    "event": "skipped-oversized-doc",
                    "id": ev.id,
                    "kind": ev.kind,
                    "contentBytes": ev.content.len(),
                })
            );
            continue;
        }
        kept_events.push(ev);
        docs.push(doc);
    }
    let batch_events = kept_events;
    if batch_events.is_empty() {
        pending_seen_ids.clear();
        pending_author_adds.clear();
        pending_author_other_adds.clear();
        if let Some(c) = cursor {
            db.save_kind_cursor(c)?;
        }
        return Ok(());
    }

    let build_opts = RoutedBaseRunBuildOptions {
        max_documents: batch_size,
        fields: enriched_search_fields(),
        document_target_page_bytes: DOC_TARGET_PAGE_BYTES,
        posting_target_page_bytes: POSTING_TARGET_PAGE_BYTES,
        term_target_page_bytes: TERM_TARGET_PAGE_BYTES,
        ..Default::default()
    };
    let built = build_routed_base_run(Arc::clone(local_store), docs, &build_opts)
        .await
        .map_err(|e| anyhow!("build routed base run failed: {e}"))?;

    let mut kinds_set: BTreeSet<u32> = BTreeSet::new();
    let mut min_ts = u64::MAX;
    let mut max_ts = 0u64;
    for ev in &batch_events {
        kinds_set.insert(ev.kind);
        min_ts = min_ts.min(ev.created_at);
        max_ts = max_ts.max(ev.created_at);
    }
    let kinds: Vec<u32> = kinds_set.into_iter().collect();
    let batch_index = run_state.next_batch;
    let root_nhash = nhash_encode(&built.root)?;
    *run_state = append_batch_run(
        run_state,
        batch_index,
        &root_nhash,
        built.manifest.document_count,
    )
    .map_err(|e| anyhow!("append_batch_run failed: {e}"))?;

    let compact_opts = RoutedCompactionOptions {
        max_output_reachable_node_count: Some(POST_SEARCH_ROUTED_CATALOG_PIN_PLANNING_LIMIT),
        document_target_page_bytes: DOC_TARGET_PAGE_BYTES,
        posting_target_page_bytes: POSTING_TARGET_PAGE_BYTES,
        term_target_page_bytes: TERM_TARGET_PAGE_BYTES,
    };
    loop {
        let plan = plan_publication(run_state);
        let Some(task) = plan.runnable_tasks.first().cloned() else {
            break;
        };
        let left_hash = nhash_decode(&task.input_roots[0])?.hash;
        let right_hash = nhash_decode(&task.input_roots[1])?.hash;
        let merged = compact_routed_runs(
            Arc::clone(local_store),
            left_hash,
            right_hash,
            &compact_opts,
        )
        .await
        .map_err(|e| anyhow!("compact_routed_runs failed: {e}"))?;
        let merged_nhash = nhash_encode(&merged.root)?;
        *run_state = complete_compaction(run_state, &task, &merged_nhash)
            .map_err(|e| anyhow!("complete_compaction failed: {e}"))?
            .state;
    }

    db.commit_batch(
        &batch_events,
        batch_index,
        &kinds,
        min_ts,
        max_ts,
        run_state,
        cursor,
    )?;

    *unpublished_docs += batch_events.len() as u64;
    *unpublished_runs += 1;
    pending_seen_ids.clear();
    pending_author_adds.clear();
    pending_author_other_adds.clear();

    let elapsed = last_batch_at.elapsed().as_secs_f64().max(0.05);
    *last_batch_at = Instant::now();
    let docs_per_sec = ((batch_events.len() as f64 / elapsed) * 10.0).round() / 10.0;
    let total_catalog_docs: u64 = run_state.runs.iter().map(|r| r.document_count).sum();
    println!(
        "{}",
        json!({
            "event": "batch-committed",
            "batchIndex": batch_index,
            "batchDocs": batch_events.len(),
            "kinds": kinds,
            "docsPerSec": docs_per_sec,
            "unpublishedDocs": *unpublished_docs,
            "activeRuns": run_state.runs.len(),
            "totalCatalogDocs": total_catalog_docs,
        })
    );
    Ok(())
}

#[derive(serde::Deserialize)]
struct StoredEventAuthorEnvelope<'a> {
    #[serde(borrow)]
    event: StoredEventAuthorOnly<'a>,
}

#[derive(serde::Deserialize)]
struct StoredEventAuthorOnly<'a> {
    pubkey: &'a str,
}

fn extract_stored_event_pubkey(doc: &StoredDocument) -> Option<String> {
    let raw = doc.value.as_deref()?;
    serde_json::from_str::<StoredEventAuthorEnvelope<'_>>(raw)
        .ok()
        .map(|env| env.event.pubkey.to_ascii_lowercase())
}

fn load_pubkey_filter_set(path: &Path) -> Result<HashSet<String>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("read pubkey filter file {}", path.display()))?;
    let mut set = HashSet::new();
    for (line_no, raw_line) in text.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let token = trimmed
            .split(|c: char| c.is_whitespace() || c == '\t' || c == ',')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(anyhow!(
                "{}:{}: expected 64-char hex pubkey, got {:?}",
                path.display(),
                line_no + 1,
                token
            ));
        }
        set.insert(token);
    }
    Ok(set)
}

pub(crate) async fn run_post_search_prune(args: PostSearchPruneArgs) -> Result<()> {
    if args.exclude_authors_file.is_none() && args.keep_authors_file.is_none() {
        return Err(anyhow!(
            "specify at least one of --exclude-authors-file or --keep-authors-file"
        ));
    }

    let exclude_set = match args.exclude_authors_file.as_deref() {
        Some(path) => load_pubkey_filter_set(path)?,
        None => HashSet::new(),
    };
    let keep_set = match args.keep_authors_file.as_deref() {
        Some(path) => Some(load_pubkey_filter_set(path)?),
        None => None,
    };

    let started = Instant::now();
    let blocks_dir = args.work_dir.join("blocks");
    let local_store = Arc::new(ShardedFsStore::new(blocks_dir)?);
    let db_path = args.work_dir.join("state.sqlite");
    let _lock = ExclusiveWorkLock::acquire(&db_path)?;
    let mut db = StateDb::open(&db_path)?;

    let mut run_state: LeveledRunState = db
        .get_meta_json("leveled_runs")?
        .ok_or_else(|| anyhow!("no leveled_runs state found in {}", db_path.display()))?;

    let is_excluded = |pk: &str| -> bool {
        if exclude_set.contains(pk) {
            return true;
        }
        if let Some(keep) = keep_set.as_ref() {
            return !keep.contains(pk);
        }
        false
    };

    if args.dry_run {
        let mut scanned_docs = 0u64;
        let mut matched_docs = 0u64;
        let mut matched_authors: HashSet<String> = HashSet::new();
        for run in &run_state.runs {
            let run_hash = nhash_decode(&run.root)?.hash;
            let opened = open_routed_run(Arc::clone(&local_store), run_hash)
                .await
                .map_err(|e| anyhow!("open_routed_run failed for {}: {e}", run.id))?;
            let page_hashes = opened
                .documents
                .collect_page_hashes()
                .await
                .map_err(|e| anyhow!("collect document pages for {}: {e}", run.id))?;
            for page_hash in page_hashes {
                let page = opened
                    .documents
                    .read_page(&page_hash)
                    .await
                    .map_err(|e| anyhow!("read document page for {}: {e}", run.id))?;
                for (_, raw) in page.entries {
                    scanned_docs += 1;
                    let doc: StoredDocument = serde_json::from_str(&raw)?;
                    if let Some(pk) = extract_stored_event_pubkey(&doc) {
                        if is_excluded(&pk) {
                            matched_docs += 1;
                            matched_authors.insert(pk);
                        }
                    }
                }
            }
        }
        println!(
            "{}",
            json!({
                "event": "post-search-prune-dry-run",
                "activeRuns": run_state.runs.len(),
                "scannedDocuments": scanned_docs,
                "documentsToPrune": matched_docs,
                "authorsToPrune": matched_authors.len(),
                "elapsedSec": started.elapsed().as_secs(),
            })
        );
        return Ok(());
    }

    let opts = RoutedCompactionOptions {
        max_output_reachable_node_count: Some(POST_SEARCH_ROUTED_CATALOG_PIN_PLANNING_LIMIT),
        document_target_page_bytes: DOC_TARGET_PAGE_BYTES,
        posting_target_page_bytes: POSTING_TARGET_PAGE_BYTES,
        term_target_page_bytes: TERM_TARGET_PAGE_BYTES,
    };

    let mut new_runs = Vec::with_capacity(run_state.runs.len());
    let mut dropped_doc_ids: Vec<String> = Vec::new();
    let mut dropped_authors_set: HashSet<String> = HashSet::new();
    let mut pruned_any_run = false;

    for mut run in run_state.runs.drain(..) {
        let run_started = Instant::now();
        let run_hash = nhash_decode(&run.root)?.hash;
        let run_id = run.id.clone();
        let before_docs = run.document_count;
        let outcome = prune_routed_run(Arc::clone(&local_store), run_hash, &opts, |_id, doc| {
            let Some(pk) = extract_stored_event_pubkey(doc) else {
                return false;
            };
            if is_excluded(&pk) {
                dropped_authors_set.insert(pk);
                true
            } else {
                false
            }
        })
        .await
        .map_err(|e| anyhow!("prune_routed_run failed for {run_id}: {e}"))?;

        match outcome {
            RoutedRunPruneOutcome::Unchanged { .. } => {
                new_runs.push(run);
            }
            RoutedRunPruneOutcome::Empty { dropped_ids } => {
                pruned_any_run = true;
                println!(
                    "{}",
                    json!({
                        "event": "post-search-run-pruned",
                        "runId": run_id,
                        "beforeDocuments": before_docs,
                        "afterDocuments": 0,
                        "droppedDocuments": dropped_ids.len(),
                        "elapsedSec": run_started.elapsed().as_secs(),
                    })
                );
                dropped_doc_ids.extend(dropped_ids);
            }
            RoutedRunPruneOutcome::Pruned { build, dropped_ids } => {
                pruned_any_run = true;
                let new_root = nhash_encode(&build.root)?;
                let after_docs = build.manifest.document_count;
                run.root = new_root.clone();
                run.document_count = after_docs;
                run.compacted_from_roots = None;
                println!(
                    "{}",
                    json!({
                        "event": "post-search-run-pruned",
                        "runId": run_id,
                        "beforeDocuments": before_docs,
                        "afterDocuments": after_docs,
                        "droppedDocuments": dropped_ids.len(),
                        "newRoot": new_root,
                        "elapsedSec": run_started.elapsed().as_secs(),
                    })
                );
                dropped_doc_ids.extend(dropped_ids);
                new_runs.push(run);
            }
        }
    }

    run_state.runs = new_runs;

    // Also drop any stale SQLite author rows (counts/backfill) for excluded authors.
    for pk in db.list_tracked_authors()? {
        if is_excluded(&pk) {
            dropped_authors_set.insert(pk);
        }
    }
    for pk in &exclude_set {
        dropped_authors_set.insert(pk.clone());
    }
    let dropped_authors: Vec<String> = dropped_authors_set.into_iter().collect();

    if !pruned_any_run && dropped_authors.is_empty() {
        println!(
            "{}",
            json!({
                "event": "post-search-prune-complete",
                "changed": false,
                "droppedDocuments": 0,
                "droppedAuthors": 0,
                "activeRuns": run_state.runs.len(),
                "totalDocuments": run_state.runs.iter().map(|r| r.document_count).sum::<u64>(),
                "elapsedSec": started.elapsed().as_secs(),
            })
        );
        return Ok(());
    }

    db.commit_prune(&dropped_doc_ids, &dropped_authors, &run_state)?;

    if !run_state.runs.is_empty() {
        let auth_raw = fs::read_to_string(&args.daemon_auth_file).with_context(|| {
            format!("read daemon auth file {}", args.daemon_auth_file.display())
        })?;
        let creds = DaemonCredentials::parse(&auth_raw)?;
        let remote_store = Arc::new(HttpDaemonStore::new(
            args.daemon_url.clone(),
            &creds,
            65_536,
        )?);
        let publisher_keys = parse_publisher_keys(args.identity_key_file.as_deref())?;
        let publisher_id = publisher_keys.public_key().to_hex();
        let relays = parse_relays(args.relays.as_deref());
        let snapshot_root_str = read_snapshot_root(&args.checkpoint_file)?;
        let decoded_src = nhash_decode(&snapshot_root_str)?;
        let public_source_event_root = nhash_encode(&decoded_src.hash)?;

        let publish_args = PostSearchSyncArgs {
            work_dir: args.work_dir.clone(),
            daemon_url: args.daemon_url.clone(),
            daemon_auth_file: args.daemon_auth_file.clone(),
            checkpoint_file: args.checkpoint_file.clone(),
            identity_key_file: args.identity_key_file.clone(),
            tree_name: args.tree_name.clone(),
            profiles_file: None,
            graph_authors_file: None,
            relays: args.relays.clone(),
            batch_size: run_state.batch_size as usize,
            max_backfill: 0,
            max_runtime_secs: 0,
            read_concurrency: 1,
            upload_concurrency: 1,
            publish_every_docs: 1,
            publish_interval_secs: 1,
            idle_sleep_secs: 1,
            continuous: false,
            skip_publish: args.skip_publish,
        };
        publish_updated_catalog(
            &publish_args,
            &mut db,
            &local_store,
            &remote_store,
            &run_state,
            &publisher_keys,
            &publisher_id,
            &relays,
            &snapshot_root_str,
            &public_source_event_root,
            0,
            0,
            dropped_doc_ids.len(),
            true,
        )
        .await?;
    }

    println!(
        "{}",
        json!({
            "event": "post-search-prune-complete",
            "changed": true,
            "droppedDocuments": dropped_doc_ids.len(),
            "droppedAuthors": dropped_authors.len(),
            "activeRuns": run_state.runs.len(),
            "totalDocuments": run_state.runs.iter().map(|r| r.document_count).sum::<u64>(),
            "elapsedSec": started.elapsed().as_secs(),
        })
    );

    Ok(())
}

#[derive(serde::Deserialize)]
struct StoredEventTimestampEnvelope {
    event: StoredEventTimestampOnly,
}

#[derive(serde::Deserialize)]
struct StoredEventTimestampOnly {
    created_at: u64,
}

fn extract_stored_event_created_at(doc: &StoredDocument) -> Option<u64> {
    let raw = doc.value.as_deref()?;
    serde_json::from_str::<StoredEventTimestampEnvelope>(raw)
        .ok()
        .map(|env| env.event.created_at)
}

async fn upgrade_legacy_run_timestamps(
    db: &mut StateDb,
    local_store: &Arc<ShardedFsStore>,
    run_state: &mut LeveledRunState,
) -> Result<bool> {
    if run_state.runs.is_empty() {
        return Ok(false);
    }
    let opts = RoutedCompactionOptions {
        max_output_reachable_node_count: Some(POST_SEARCH_ROUTED_CATALOG_PIN_PLANNING_LIMIT),
        document_target_page_bytes: DOC_TARGET_PAGE_BYTES,
        posting_target_page_bytes: POSTING_TARGET_PAGE_BYTES,
        term_target_page_bytes: TERM_TARGET_PAGE_BYTES,
    };
    let mut upgraded_any = false;
    for idx in 0..run_state.runs.len() {
        let run_id = run_state.runs[idx].id.clone();
        let run_docs = run_state.runs[idx].document_count;
        let run_hash = nhash_decode(&run_state.runs[idx].root)?.hash;
        let started = Instant::now();
        if let Some(rebuilt) = backfill_routed_run_timestamps(
            Arc::clone(local_store),
            run_hash,
            &opts,
            extract_stored_event_created_at,
        )
        .await
        .map_err(|e| anyhow!("backfill_routed_run_timestamps failed for {run_id}: {e}"))?
        {
            let new_root = nhash_encode(&rebuilt.root)?;
            run_state.runs[idx].root = new_root.clone();
            db.set_meta_json("leveled_runs", run_state)?;
            upgraded_any = true;
            println!(
                "{}",
                json!({
                    "event": "run-timestamps-backfilled",
                    "runId": run_id,
                    "documentCount": run_docs,
                    "newRoot": new_root,
                    "elapsedSec": started.elapsed().as_secs(),
                })
            );
        }
    }
    Ok(upgraded_any)
}

#[allow(clippy::too_many_arguments)]
async fn publish_updated_catalog(
    args: &PostSearchSyncArgs,
    db: &mut StateDb,
    local_store: &Arc<ShardedFsStore>,
    remote_store: &Arc<HttpDaemonStore>,
    run_state: &LeveledRunState,
    publisher_keys: &Keys,
    publisher_id: &str,
    relays: &[String],
    snapshot_root_str: &str,
    public_source_event_root: &str,
    total_new_docs: u64,
    total_new_runs: u64,
    del_added: usize,
    force_publish: bool,
) -> Result<()> {
    let publish_started = Instant::now();
    let last_published_docs: u64 = db.get_meta_json("last_published_docs")?.unwrap_or(0);
    let current_total_docs: u64 = run_state.runs.iter().map(|r| r.document_count).sum();
    if run_state.runs.is_empty() {
        return Ok(());
    }
    if !force_publish && total_new_docs == 0 && last_published_docs == current_total_docs {
        return Ok(());
    }
    if !plan_publication(run_state).publishable {
        return Err(anyhow!(
            "unexpected non-publishable leveled run state before publish"
        ));
    }

    let mut runs_sorted = run_state.runs.clone();
    runs_sorted.sort_by_key(|r| r.oldest_batch);
    let mut run_inputs = Vec::with_capacity(runs_sorted.len());
    for run in &runs_sorted {
        let rows = db.batch_meta_range(run.oldest_batch, run.newest_batch_exclusive)?;
        let mut kinds_set: BTreeSet<u32> = BTreeSet::new();
        let mut min_since = u64::MAX;
        let mut max_until = 0u64;
        for row in &rows {
            for &k in &row.kinds {
                kinds_set.insert(k);
            }
            min_since = min_since.min(row.since);
            max_until = max_until.max(row.until);
        }
        if min_since == u64::MAX {
            min_since = 0;
        }
        let decoded = nhash_decode(&run.root)?;
        run_inputs.push(RoutedCatalogRunInput {
            root: decoded.hash,
            level: run.level,
            oldest_batch: run.oldest_batch,
            newest_batch_exclusive: run.newest_batch_exclusive,
            kinds: kinds_set.into_iter().collect(),
            since: min_since,
            until: max_until,
        });
    }

    let generated_at = unix_now_secs();
    let catalog = write_routed_catalog(
        Arc::clone(local_store),
        WriteRoutedCatalogInput {
            publisher_id: publisher_id.to_owned(),
            generated_at,
            batch_size: run_state.batch_size,
            source_event_root: public_source_event_root.to_owned(),
            runs: run_inputs,
            max_reachable_node_count: Some(POST_SEARCH_ROUTED_CATALOG_PIN_PLANNING_LIMIT),
        },
    )
    .await
    .map_err(|e| anyhow!("write_routed_catalog failed: {e}"))?;
    let catalog_root_nhash = nhash_encode(&catalog.root)?;

    let reachable = db.collect_reachable_hashes(local_store, catalog.root)?;
    let (uploaded, uploaded_bytes) =
        upload_missing_blocks(db, local_store, remote_store, &reachable).await?;
    println!(
        "{}",
        json!({
            "event": "blocks-uploaded",
            "catalogRoot": catalog_root_nhash,
            "total": reachable.len(),
            "uploaded": uploaded,
            "bytes": uploaded_bytes,
        })
    );

    let mut pin_result = None;
    let mut event_id: Option<String> = None;
    let mut confirmed_relays: Vec<String> = Vec::new();
    if !args.skip_publish {
        let pin_ref_key = format!("post-search/{publisher_id}/{}", args.tree_name);
        let pin = remote_store
            .pin_tree(&catalog_root_nhash, Some(&pin_ref_key))
            .await?;
        let content = serde_json::to_string(&json!({
            "format": POST_SEARCH_POINTER_CONTENT_FORMAT,
            "catalogRoot": catalog_root_nhash,
            "sourceEventRoot": public_source_event_root,
        }))?;
        let tags = vec![
            Tag::parse(["d", args.tree_name.as_str()])?,
            Tag::parse(["hash", &to_hex(&catalog.root)])?,
            Tag::parse(["l", HASHTREE_LABEL])?,
            Tag::parse(["l", "iris-social-post-search"])?,
            Tag::parse(["source", public_source_event_root])?,
        ];
        let signed = EventBuilder::new(Kind::from(HASHTREE_ROOT_KIND as u16), content.clone())
            .tags(tags)
            .custom_created_at(Timestamp::from(generated_at))
            .sign_with_keys(publisher_keys)?;
        let handoff = json!({
            "format": "iris-social/post-search-pointer-handoff@1",
            "status": "signed-handoff",
            "publisherId": publisher_id,
            "treeName": args.tree_name,
            "catalogRoot": catalog_root_nhash,
            "sourceEventRoot": public_source_event_root,
            "generatedAt": generated_at,
            "unsignedEvent": {
                "kind": HASHTREE_ROOT_KIND,
                "created_at": generated_at,
                "tags": [
                    ["d", args.tree_name],
                    ["hash", to_hex(&catalog.root)],
                    ["l", HASHTREE_LABEL],
                    ["l", "iris-social-post-search"],
                    ["source", public_source_event_root],
                ],
                "content": content,
            },
            "signedEvent": signed,
        });
        write_json_atomic(&args.work_dir.join("handoff.json"), &handoff)?;
        remote_store.publish_nostr_event(&signed).await?;
        confirmed_relays = broadcast_event_to_relays(&signed, relays).await;
        event_id = Some(signed.id.to_hex());
        pin_result = Some(pin);
    }

    let pruned = local_store.prune_unreachable(&reachable);
    db.set_meta_json("last_published_docs", &current_total_docs)?;
    db.set_meta_json("last_catalog_root", &catalog_root_nhash)?;
    db.set_meta_json("last_published_at", &generated_at)?;

    let status = json!({
        "event": "sync-complete",
        "engine": "rust-native",
        "catalogRoot": catalog_root_nhash,
        "sourceRoot": snapshot_root_str,
        "publisherId": publisher_id,
        "treeName": args.tree_name,
        "eventId": event_id,
        "totalDocuments": current_total_docs,
        "newDocuments": total_new_docs,
        "newBatches": total_new_runs,
        "activeRuns": run_state.runs.len(),
        "kinds": catalog.manifest.source.coverage.kinds,
        "deletionsAdded": del_added,
        "upload": { "total": reachable.len(), "uploaded": uploaded, "bytes": uploaded_bytes },
        "prunedLocalBlocks": pruned,
        "pin": pin_result.map(|p| json!({
            "indexedHashes": p.indexed_hashes,
            "totalSize": p.total_size,
            "alreadyPinned": p.already_pinned,
        })),
        "confirmedRelays": confirmed_relays,
        "elapsedSec": publish_started.elapsed().as_secs(),
    });
    write_json_atomic(&args.work_dir.join("status.json"), &status)?;
    println!("{status}");
    Ok(())
}

async fn upload_missing_blocks(
    db: &mut StateDb,
    local_store: &ShardedFsStore,
    remote_store: &HttpDaemonStore,
    reachable: &[Hash],
) -> Result<(usize, usize)> {
    let pending = db.filter_unuploaded(reachable)?;
    if pending.is_empty() {
        return Ok((0, 0));
    }

    let mut present_flags = Vec::with_capacity(pending.len());
    for chunk in pending.chunks(CHECK_CHUNK_SIZE) {
        present_flags.extend(remote_store.check_many(chunk).await?);
    }

    let mut already_present = Vec::new();
    let mut to_upload = Vec::new();
    for (&hash, present) in pending.iter().zip(present_flags) {
        if present {
            already_present.push(hash);
        } else {
            to_upload.push(hash);
        }
    }
    let skipped = already_present.len();
    db.mark_uploaded(&already_present)?;

    let mut uploaded = 0usize;
    let mut bytes = 0usize;
    let mut done = skipped;
    let mut batch: Vec<(Hash, Vec<u8>)> = Vec::new();
    let mut batch_bytes = 0usize;

    for hash in to_upload {
        let data = local_store
            .get_sync(&hash)?
            .ok_or_else(|| anyhow!("missing local block {}", to_hex(&hash)))?;
        if sha256(&data) != hash {
            return Err(anyhow!("local block integrity mismatch {}", to_hex(&hash)));
        }
        let len = data.len();
        if !batch.is_empty()
            && (batch.len() >= BATCH_MAX_ITEMS || batch_bytes + len > BATCH_MAX_BYTES)
        {
            let sent_hashes: Vec<Hash> = batch.iter().map(|(h, _)| *h).collect();
            let sent_bytes: usize = batch.iter().map(|(_, d)| d.len()).sum();
            let (u, _s) = remote_store.put_batch(&batch).await?;
            db.mark_uploaded(&sent_hashes)?;
            uploaded += u;
            bytes += sent_bytes;
            done += sent_hashes.len();
            println!(
                "{}",
                json!({
                    "event": "upload-progress",
                    "done": done,
                    "pending": pending.len(),
                    "uploaded": uploaded,
                    "skipped": skipped,
                    "mode": "batch",
                })
            );
            batch.clear();
            batch_bytes = 0;
        }
        batch.push((hash, data));
        batch_bytes += len;
    }

    if !batch.is_empty() {
        let sent_hashes: Vec<Hash> = batch.iter().map(|(h, _)| *h).collect();
        let sent_bytes: usize = batch.iter().map(|(_, d)| d.len()).sum();
        let (u, _s) = remote_store.put_batch(&batch).await?;
        db.mark_uploaded(&sent_hashes)?;
        uploaded += u;
        bytes += sent_bytes;
        done += sent_hashes.len();
        println!(
            "{}",
            json!({
                "event": "upload-progress",
                "done": done,
                "pending": pending.len(),
                "uploaded": uploaded,
                "skipped": skipped,
                "mode": "batch",
            })
        );
    }

    Ok((uploaded, bytes))
}

#[cfg(test)]
mod tests;
