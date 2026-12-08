//! Local, closed-writer author pruning for `nostr-event-index`.
//!
//! Removes all indexed entries authored by excluded pubkeys across all 9
//! projections (`by-id`, `by-author-time`, `by-author-kind-time`, `by-kind-time`,
//! `by-kind-time-author`, `by-time`, `by-tag`, `replaceable`, and
//! `parameterized-replaceable`) without recrawling relays or deleting blobs
//! referenced by the previous immutable root.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, bail, ensure, Context, Result};
use hashtree_cli::{Config, HashtreeStore};
use hashtree_nostr::catchup::CatchupState;
use hashtree_nostr::{NostrEventStore, NostrEventStoreOptions};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::catchup::read_cache::{CatchupBackingStore, CatchupReadCache};
use super::sync::publisher::{
    load_publisher_keys, publish_root_pointer, PublishConfig, PublishedHead,
};
use super::{
    cid_to_nhash, parse_root_text, persist_json_atomic, CrawlStateLock, INDEX_DIR, LATEST_ROOT_FILE,
};

const LIVE_SYNC_STATE_FILE: &str = "live-sync-state.json";

#[derive(clap::Args, Debug, Clone)]
pub(crate) struct PruneAuthorsArgs {
    /// Existing archive root (nhash or raw CID). If omitted, reads `live-sync-state.json`,
    /// `--outbox-current-file`, or `catchup-state.json`.
    #[arg(long)]
    pub(crate) root: Option<String>,
    /// File of pubkeys to remove (64-hex or `<pubkey>\t<distance>` TSV, comments/blanks ignored).
    #[arg(long)]
    pub(crate) exclude_authors_file: Option<PathBuf>,
    /// File of pubkeys to KEEP (64-hex or `<pubkey>\t<distance>` TSV). Any indexed author NOT
    /// present in this file is pruned. Can be combined with `--exclude-authors-file`.
    #[arg(long)]
    pub(crate) keep_authors_file: Option<PathBuf>,
    /// Batch size for flushing B-tree deletions across the 9 projections.
    #[arg(long, default_value_t = 16_384)]
    pub(crate) batch_size: usize,
    /// Physical free-space floor checked before local writes.
    #[arg(long, default_value_t = 10 * 1024 * 1024 * 1024u64)]
    pub(crate) min_free_bytes: u64,
    /// Optional path to `live-sync-state.json` whose `root` is updated atomically after prune.
    #[arg(long)]
    pub(crate) update_live_sync_state: Option<PathBuf>,
    /// Optional path to `outbox/current.json` to update atomically after publishing.
    #[arg(long)]
    pub(crate) outbox_current_file: Option<PathBuf>,
    /// Optional path to write pruned event IDs (one lowercase 64-hex ID per line).
    #[arg(long)]
    pub(crate) pruned_ids_out: Option<PathBuf>,
    /// Publish the pruned root as a signed kind-30064 pointer for this tree name.
    #[arg(long)]
    pub(crate) tree_name: Option<String>,
    /// Nostr secret key file (`nsec1...` or 64-hex) for publishing `--tree-name`.
    #[arg(long)]
    pub(crate) keys_file: Option<PathBuf>,
    /// Relay URL(s) to publish the updated kind-30064 root pointer (repeatable).
    #[arg(long = "publish-relay")]
    pub(crate) publish_relays: Vec<String>,
    /// Minimum relays that must confirm readback of the published root pointer.
    #[arg(long, default_value_t = 2)]
    pub(crate) min_confirmed_relays: usize,
    /// Compute exact prune scope without writing a new manifest, updating state, or publishing.
    #[arg(long, default_value_t = false)]
    pub(crate) dry_run: bool,
    /// Optional NVMe tree-blob cache directory (reuses catch-up NVMe cache when set).
    #[arg(long, env = "HTREE_NVME_BLOB_CACHE_DIR")]
    pub(crate) nvme_blob_cache_dir: Option<PathBuf>,
    /// Maximum size of the NVMe tree-blob cache in GiB.
    #[arg(long, env = "HTREE_NVME_BLOB_CACHE_GIB", default_value_t = 96, value_parser = clap::value_parser!(u16).range(1..=2048))]
    pub(crate) nvme_blob_cache_gib: u16,
    /// In-memory positive read cache size in MiB.
    #[arg(long, default_value_t = 2048)]
    pub(crate) read_cache_mib: u16,
    /// Index write buffer size in MiB.
    #[arg(long, default_value_t = 512)]
    pub(crate) index_write_buffer_mib: u16,
}

fn load_pubkey_set(path: &Path) -> Result<BTreeSet<String>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read pubkey file {}", path.display()))?;
    let mut set = BTreeSet::new();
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
        ensure!(
            token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()),
            "{}:{}: expected 64-char hex pubkey, got {:?}",
            path.display(),
            line_no + 1,
            token
        );
        set.insert(token);
    }
    Ok(set)
}

fn load_existing_published_head(path: &Path) -> Option<PublishedHead> {
    let bytes = std::fs::read(path).ok()?;
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let event = val.get("event")?;
    let event_id = event.get("id")?.as_str()?.to_owned();
    let created_at = event.get("created_at")?.as_u64()?;
    let root = val
        .pointer("/candidate/state/root")
        .and_then(|v| v.as_str())
        .or_else(|| val.get("root").and_then(|v| v.as_str()))?
        .to_owned();
    let confirmed_relays = val
        .get("confirmedRelays")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Some(PublishedHead {
        event_id,
        root,
        created_at,
        confirmed_relays,
        signed_event: serde_json::from_value(event.clone()).ok(),
    })
}

fn resolve_input_root(args: &PruneAuthorsArgs, index_dir: &Path) -> Result<String> {
    if let Some(root) = args.root.as_deref() {
        return Ok(root.to_owned());
    }
    let live_path = args
        .update_live_sync_state
        .clone()
        .unwrap_or_else(|| index_dir.join(LIVE_SYNC_STATE_FILE));
    if let Ok(bytes) = std::fs::read(&live_path) {
        if let Ok(state) = serde_json::from_slice::<CatchupState>(&bytes) {
            return Ok(state.root);
        }
    }
    if let Some(outbox) = args.outbox_current_file.as_deref() {
        if let Some(head) = load_existing_published_head(outbox) {
            return Ok(head.root);
        }
    }
    let catchup_path = index_dir.join("catchup-state.json");
    if let Ok(bytes) = std::fs::read(&catchup_path) {
        let state: CatchupState = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse {}", catchup_path.display()))?;
        return Ok(state.root);
    }
    bail!("--root is required when no live-sync-state.json, outbox current, or catchup-state.json exists");
}

fn verify_dir_writable(path: &Path, label: &str) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)
        .with_context(|| format!("create parent directory for {label}: {}", dir.display()))?;
    let probe = dir.join(format!(".prune-write-probe.{}", std::process::id()));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .with_context(|| format!("verify {label} directory writable: {}", dir.display()))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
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

pub(crate) async fn run(data_dir: PathBuf, args: PruneAuthorsArgs) -> Result<()> {
    ensure!(
        args.exclude_authors_file.is_some() || args.keep_authors_file.is_some(),
        "specify at least one of --exclude-authors-file or --keep-authors-file"
    );

    let index_dir = data_dir.join(INDEX_DIR);
    ensure!(
        index_dir.is_dir(),
        "nostr index directory does not exist: {}",
        index_dir.display()
    );
    let _lock = CrawlStateLock::acquire(&data_dir)?;

    let root_text_before = resolve_input_root(&args, &index_dir)?;
    let root_before = parse_root_text(&root_text_before).context("parse input root")?;

    let config = Config::load()?;
    let store = Arc::new(
        HashtreeStore::with_catchup_physical_space(
            &data_dir,
            config.storage.s3.as_ref(),
            config
                .storage
                .max_size_gb
                .saturating_mul(1024 * 1024 * 1024),
            args.min_free_bytes,
        )
        .with_context(|| format!("open storage at {}", data_dir.display()))?,
    );
    let backing_store = Arc::new(
        CatchupBackingStore::open(
            store.store_arc(),
            args.nvme_blob_cache_dir.as_deref(),
            args.nvme_blob_cache_gib,
        )
        .context("open prune NVMe blob cache")?,
    );
    let read_cache = Arc::new(CatchupReadCache::new(
        Arc::clone(&backing_store),
        usize::from(args.read_cache_mib) * 1024 * 1024,
    ));
    let local_only = config.storage.s3.is_none();
    let event_store = NostrEventStore::with_options(
        read_cache.clone(),
        NostrEventStoreOptions {
            index_commit_batch_size: Some(args.batch_size.max(1)),
            btree_update_concurrency: Some(if local_only { 64 } else { 4 }),
            ..Default::default()
        },
    )
    .with_index_read_concurrency(if local_only { 64 } else { 1 })
    .with_index_write_buffer_bytes(usize::from(args.index_write_buffer_mib) * 1024 * 1024);
    event_store.validate_index_root(Some(&root_before)).await?;

    let started = Instant::now();
    let mut excluded: BTreeSet<String> = BTreeSet::new();
    if let Some(exclude_path) = args.exclude_authors_file.as_deref() {
        excluded.extend(load_pubkey_set(exclude_path)?);
    }
    if let Some(keep_path) = args.keep_authors_file.as_deref() {
        let keep = load_pubkey_set(keep_path)?;
        let scan_started = Instant::now();
        let indexed = event_store.list_indexed_authors(&root_before).await?;
        let mut outside_keep = 0usize;
        for pk in indexed {
            if !keep.contains(&pk) {
                excluded.insert(pk);
                outside_keep += 1;
            }
        }
        let (cache_hits, cache_misses, cache_bytes, cache_entries) = read_cache.read_stats();
        eprintln!(
            "Enumerated indexed authors in {:.2}s: keep_list={} outside_keep={} total_excluded={} cache_hits={} cache_misses={} cache_mib={} cache_entries={}",
            scan_started.elapsed().as_secs_f64(),
            keep.len(),
            outside_keep,
            excluded.len(),
            cache_hits,
            cache_misses,
            cache_bytes / (1024 * 1024),
            cache_entries,
        );
    }

    let excluded_vec: Vec<String> = excluded.into_iter().collect();

    if args.dry_run {
        println!(
            "{}",
            json!({
                "event": "prune-authors-dry-run",
                "beforeRoot": root_text_before,
                "authorsToExclude": excluded_vec.len(),
                "elapsedSec": started.elapsed().as_secs(),
            })
        );
        return Ok(());
    }

    // Fail fast BEFORE pruning if publisher keys or any output path is unreadable/unwritable.
    let publisher_keys = if args.tree_name.is_some() {
        ensure!(
            !args.publish_relays.is_empty(),
            "--tree-name requires at least one --publish-relay"
        );
        Some(load_publisher_keys(args.keys_file.as_deref())?)
    } else {
        None
    };
    if let Some(ids_path) = args.pruned_ids_out.as_deref() {
        verify_dir_writable(ids_path, "--pruned-ids-out")?;
    }
    if let Some(live_state_path) = args.update_live_sync_state.as_deref() {
        let bytes = std::fs::read(live_state_path)
            .with_context(|| format!("read {}", live_state_path.display()))?;
        let _: CatchupState = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse {}", live_state_path.display()))?;
        verify_dir_writable(live_state_path, "--update-live-sync-state")?;
    }
    if let Some(outbox_path) = args.outbox_current_file.as_deref() {
        verify_dir_writable(outbox_path, "--outbox-current-file")?;
    }

    let report = event_store
        .prune_authors(&root_before, &excluded_vec, args.batch_size.max(1))
        .await
        .context("prune authors from nostr-event-index")?;

    let new_root = report
        .root
        .clone()
        .ok_or_else(|| anyhow!("pruning removed all events from the index; refusing empty root"))?;
    let root_text_after = cid_to_nhash(&new_root)?;
    let changed = new_root != root_before;
    eprintln!(
        "Prune computed in {:.2}s: changed={} afterRoot={} authors_with_events={} events_removed={}",
        started.elapsed().as_secs_f64(),
        changed,
        root_text_after,
        report.authors_with_events,
        report.events_removed,
    );

    if let Some(ids_path) = args.pruned_ids_out.as_deref() {
        if let Some(parent) = ids_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(ids_path)
            .with_context(|| format!("create {}", ids_path.display()))?;
        for id in &report.pruned_event_ids {
            writeln!(file, "{id}")?;
        }
        file.sync_all()?;
    }

    // Update live-sync-state.json atomically if requested and root changed.
    let mut updated_state: Option<CatchupState> = None;
    if changed {
        if let Some(live_state_path) = args.update_live_sync_state.as_deref() {
            let bytes = std::fs::read(live_state_path)
                .with_context(|| format!("read {}", live_state_path.display()))?;
            let mut state: CatchupState = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse {}", live_state_path.display()))?;
            state.root = root_text_after.clone();
            persist_json_atomic(live_state_path, &state, "live sync state")?;
            updated_state = Some(state);
        }
        write_latest_root_atomic(&index_dir, &root_text_after)?;
    }

    let mut published_event_id: Option<String> = None;
    let mut confirmed_relays: Vec<String> = Vec::new();
    if changed {
        if let Some(tree_name) = args.tree_name.as_deref() {
            let keys = publisher_keys
                .as_ref()
                .ok_or_else(|| anyhow!("missing preloaded publisher keys"))?;
            let pub_cfg = PublishConfig {
                tree_name: tree_name.to_owned(),
                relays: args.publish_relays.clone(),
                min_confirmed_relays: args.min_confirmed_relays,
                check_competing_head: true,
            };
            let prev_head = args
                .outbox_current_file
                .as_deref()
                .and_then(load_existing_published_head);
            let head = publish_root_pointer(
                keys,
                &pub_cfg,
                &new_root,
                &root_text_after,
                prev_head.as_ref(),
            )
            .await
            .context("publish pruned kind-30064 root pointer")?;

            if let Some(outbox_path) = args.outbox_current_file.as_deref() {
                let state_for_outbox = match updated_state.clone() {
                    Some(s) => Some(s),
                    None => std::fs::read(index_dir.join(LIVE_SYNC_STATE_FILE))
                        .ok()
                        .and_then(|b| serde_json::from_slice::<CatchupState>(&b).ok())
                        .map(|mut s| {
                            s.root = root_text_after.clone();
                            s
                        }),
                };
                let checkpoint_sha256 = state_for_outbox
                    .as_ref()
                    .and_then(|s| serde_json::to_vec(s).ok())
                    .map(|b| hex::encode(Sha256::digest(&b)))
                    .unwrap_or_else(|| hex::encode(new_root.hash));
                let record = json!({
                    "format": "hashtree/nostr-index-publication@1",
                    "root": root_text_after,
                    "candidate": {
                        "state": state_for_outbox,
                        "checkpointSha256": checkpoint_sha256,
                    },
                    "event": head.signed_event,
                    "confirmedRelays": head.confirmed_relays,
                });
                if let Some(parent) = outbox_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                persist_json_atomic(outbox_path, &record, "publication outbox current")?;
            }

            published_event_id = Some(head.event_id);
            confirmed_relays = head.confirmed_relays;
        }
    }

    println!(
        "{}",
        json!({
            "event": "prune-authors-complete",
            "changed": changed,
            "beforeRoot": root_text_before,
            "afterRoot": root_text_after,
            "authorsRequested": report.authors_requested,
            "authorsWithEvents": report.authors_with_events,
            "eventsRemoved": report.events_removed,
            "byIdRemoved": report.by_id_removed,
            "byAuthorTimeRemoved": report.by_author_time_removed,
            "byAuthorKindTimeRemoved": report.by_author_kind_time_removed,
            "byKindTimeRemoved": report.by_kind_time_removed,
            "byKindTimeAuthorRemoved": report.by_kind_time_author_removed,
            "byTimeRemoved": report.by_time_removed,
            "byTagRemoved": report.by_tag_removed,
            "replaceableRemoved": report.replaceable_removed,
            "parameterizedReplaceableRemoved": report.parameterized_replaceable_removed,
            "publishedEventId": published_event_id,
            "confirmedRelays": confirmed_relays,
            "elapsedSec": started.elapsed().as_secs(),
        })
    );

    Ok(())
}
