//! Native single-binary continuous backfill + live relay sync + sampled `/blob/batch`
//! verification + competing-head-guarded kind-30064 root publication for `catch-up`.

use std::collections::{BTreeSet, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::sync::watch;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use hashtree_cli::HashtreeStore;
use hashtree_core::{Cid, Store};
use hashtree_nostr::catchup::{CatchupPolicy, CatchupState};
use hashtree_nostr::{NostrEventStore, StoredNostrEvent};
use nostr::Keys;
use sha2::{Digest, Sha256};

pub(super) const LIVE_SYNC_STATE_FILE: &str = "live-sync-state.json";

use super::super::sync::live_buffer::{
    unix_now_secs, AuthorAllowlist, IntakeSignal, LiveRelayIntake, LiveSubscriptionConfig,
};
use super::super::sync::publisher::{
    load_publisher_keys, publish_root_pointer, PublishConfig, PublishedHead,
};
use super::super::sync::verifier::{verify_published_root, HttpVerifyStore};
use super::super::{cid_to_nhash, persist_json_atomic, LATEST_ROOT_FILE};

#[derive(clap::Args, Debug, Clone, Default)]
pub(crate) struct ContinuousPublishArgs {
    /// Run continuously across batches of N authors in one long-lived process,
    /// keeping caches warm and verifying/publishing after each window.
    #[arg(long)]
    pub(crate) publish_every_authors: Option<usize>,
    /// Live Nostr relay to keep an open subscription on during & after backfill (repeatable).
    #[arg(long = "live-relay")]
    pub(crate) live_relays: Vec<String>,
    /// Optional author allowlist for `--live-relay` (plain 64-hex or `<pubkey>\t<distance>`).
    #[arg(long)]
    pub(crate) live_authors_file: Option<PathBuf>,
    /// Initial `since` floor (Unix seconds) for `--live-relay` intake (defaults to `now - 3600`).
    #[arg(long)]
    pub(crate) live_since: Option<u64>,
    /// Live commit interval (seconds) once historical backfill completes.
    #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub(crate) live_commit_interval_secs: u64,
    /// Maximum live events merged into one commit batch.
    #[arg(long, default_value_t = 1024)]
    pub(crate) live_commit_max_events: usize,
    /// Optional public HTTP endpoint (e.g. `https://cdn.iris.to`) for sampled
    /// `POST /blob/batch` verification before publishing.
    #[arg(long)]
    pub(crate) verify_endpoint: Option<String>,
    /// Deterministic sample size of committed events verified via `--verify-endpoint`.
    #[arg(long, default_value_t = 64)]
    pub(crate) verify_sample_events: usize,
    /// Fixed canary event IDs (64-hex, repeatable) verified via `--verify-endpoint`.
    #[arg(long = "verify-canary-id")]
    pub(crate) verify_canary_ids: Vec<String>,
    /// Optional newline-delimited 64-hex canary event IDs file (ignores empty lines & `#`).
    #[arg(long)]
    pub(crate) verify_canaries_file: Option<PathBuf>,
    /// Optional Nostr tree name (`d` tag) for signed kind-30064 root publication.
    #[arg(long)]
    pub(crate) tree_name: Option<String>,
    /// Relays for kind-30064 publication (repeatable; defaults to `--relay`).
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
    /// Optional path to atomically maintain a compatible publication JSON pointer
    /// (e.g. `outbox/current.json`) for downstream readers and restart continuity.
    #[arg(long)]
    pub(crate) outbox_current_file: Option<PathBuf>,
}

impl ContinuousPublishArgs {
    pub(super) fn is_enabled(&self) -> bool {
        self.publish_every_authors.is_some()
            || !self.live_relays.is_empty()
            || self.verify_endpoint.is_some()
            || self.tree_name.is_some()
    }

    pub(super) fn has_live_relays(&self) -> bool {
        !self.live_relays.is_empty()
    }
}

/// Load and validate `live-sync-state.json` written by post-backfill live sync
/// commits so restarts resume cleanly from the latest live root without
/// re-crawling historical authors or losing post-backfill live commits.
/// Fails closed if the file exists but is corrupt or incompatible with `saved`.
pub(super) fn load_live_sync_state(
    index_dir: &Path,
    saved: &CatchupState,
    policy: &CatchupPolicy,
) -> Result<Option<CatchupState>> {
    let path = index_dir.join(LIVE_SYNC_STATE_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("read live sync state {}", path.display()))
        }
    };
    let live: CatchupState = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse live sync state {}", path.display()))?;
    if live.version != 2
        || !live.complete()
        || live.next_author != policy.author_count
        || live.coverage_head != saved.coverage_head
        || live.policy.base_root != policy.base_root
        || live.policy.authors_sha256 != policy.authors_sha256
        || live.events_received < saved.events_received
    {
        bail!(
            "live sync state {} is incompatible with catchup checkpoint",
            path.display()
        );
    }
    Ok(Some(live))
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

fn load_canaries(inline: &[String], file: Option<&Path>) -> Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut push_id = |raw: &str| -> Result<()> {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() || lower.starts_with('#') {
            return Ok(());
        }
        if lower.len() != 64
            || lower
                .bytes()
                .any(|b| !b.is_ascii_digit() && !(b'a'..=b'f').contains(&b))
        {
            bail!("canary ID must be 64-character hex: {lower}");
        }
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
        Ok(())
    };
    for id in inline {
        push_id(id)?;
    }
    if let Some(path) = file {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read verify canaries file {}", path.display()))?;
        for line in text.lines() {
            push_id(line)?;
        }
    }
    Ok(out)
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

fn write_latest_root_atomic(index_dir: &Path, root_text: &str) -> Result<()> {
    let target = index_dir.join(LATEST_ROOT_FILE);
    let tmp = index_dir.join(format!("{LATEST_ROOT_FILE}.tmp.{}", std::process::id()));
    std::fs::write(&tmp, format!("{root_text}\n"))
        .with_context(|| format!("write temporary latest root {}", tmp.display()))?;
    std::fs::rename(&tmp, &target)
        .with_context(|| format!("replace latest root {}", target.display()))?;
    Ok(())
}

pub(super) struct ContinuousRuntime {
    publish_every_authors: Option<usize>,
    live_intake: Option<LiveRelayIntake>,
    live_authors: Option<AuthorAllowlist>,
    live_commit_interval_secs: u64,
    live_commit_max_events: usize,
    verify_endpoint: Option<String>,
    verify_sample_events: usize,
    canary_ids: Vec<String>,
    publish_setup: Option<(Keys, PublishConfig)>,
    outbox_current_file: Option<PathBuf>,
    last_published: Option<PublishedHead>,
}

impl ContinuousRuntime {
    pub(super) async fn start(
        args: &ContinuousPublishArgs,
        fallback_relays: &[String],
        kinds: &[u16],
        live_since_override: Option<u64>,
        enable_author_rate_limit: bool,
    ) -> Result<Option<Self>> {
        if !args.is_enabled() {
            return Ok(None);
        }
        if args.publish_every_authors == Some(0) {
            bail!("--publish-every-authors must be greater than zero");
        }
        if !(1..=65_536).contains(&args.live_commit_max_events) {
            bail!("--live-commit-max-events must be in 1..=65536");
        }
        if !(1..=4_096).contains(&args.verify_sample_events) {
            bail!("--verify-sample-events must be in 1..=4096");
        }
        if !(1..=16).contains(&args.min_confirmed_relays) {
            bail!("--min-confirmed-relays must be in 1..=16");
        }
        if let Some(endpoint) = &args.verify_endpoint {
            let _ = HttpVerifyStore::new(endpoint)?;
        }
        let canary_ids = load_canaries(&args.verify_canary_ids, args.verify_canaries_file.as_deref())?;

        let publish_setup = if let Some(tree_name) = &args.tree_name {
            if tree_name.trim().is_empty() {
                bail!("--tree-name cannot be empty");
            }
            let pub_relays = if args.publish_relays.is_empty() {
                normalize_ws_relays(fallback_relays.to_vec(), "publish relay")?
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

        let last_published = args
            .outbox_current_file
            .as_deref()
            .and_then(load_existing_published_head);

        let loaded_live_authors = args
            .live_authors_file
            .as_deref()
            .map(AuthorAllowlist::load)
            .transpose()?;
        let live_intake = if !args.live_relays.is_empty() {
            let live_relays = normalize_ws_relays(args.live_relays.clone(), "live relay")?;
            let since = args
                .live_since
                .or(live_since_override)
                .unwrap_or_else(|| unix_now_secs().saturating_sub(3600));
            let intake = LiveRelayIntake::start(LiveSubscriptionConfig {
                relays: live_relays,
                authors: loaded_live_authors.clone(),
                kinds: kinds.to_vec(),
                since,
                channel_capacity: args.live_commit_max_events.saturating_mul(8).max(4096),
                enable_author_rate_limit,
            })
            .await?;
            Some(intake)
        } else {
            None
        };

        Ok(Some(Self {
            publish_every_authors: args.publish_every_authors,
            live_intake,
            live_authors: loaded_live_authors,
            live_commit_interval_secs: args.live_commit_interval_secs,
            live_commit_max_events: args.live_commit_max_events,
            verify_endpoint: args.verify_endpoint.clone(),
            verify_sample_events: args.verify_sample_events,
            canary_ids,
            publish_setup,
            outbox_current_file: args.outbox_current_file.clone(),
            last_published,
        }))
    }

    pub(super) fn author_distances_for(&self, authors: &[String]) -> Option<Vec<Option<u32>>> {
        let allowlist = self.live_authors.as_ref()?;
        if allowlist.distances.is_empty() {
            return None;
        }
        Some(
            authors
                .iter()
                .map(|pk| allowlist.distance_hex(pk))
                .collect(),
        )
    }

    pub(super) fn publish_window(&self) -> Option<usize> {
        self.publish_every_authors
    }

    pub(super) fn has_live_intake(&self) -> bool {
        self.live_intake.is_some()
    }

    pub(super) fn has_unpublished_root(&self, root_text: &str) -> bool {
        self.publish_setup.is_some()
            && self
                .last_published
                .as_ref()
                .is_none_or(|prev| prev.root != root_text)
    }

    pub(super) fn drain_live_events(&mut self) -> Vec<StoredNostrEvent> {
        let Some(intake) = self.live_intake.as_mut() else {
            return Vec::new();
        };
        let mut events = Vec::new();
        let mut seen = HashSet::new();
        while events.len() < self.live_commit_max_events {
            match intake.rx.try_recv() {
                Ok(IntakeSignal::Event(ev)) => {
                    if seen.insert(ev.id.clone()) {
                        events.push(ev);
                    }
                }
                Ok(IntakeSignal::RelayEose(_)) => {}
                Err(_) => break,
            }
        }
        events
    }

    pub(super) async fn verify_and_publish<S: Store>(
        &mut self,
        event_store: &NostrEventStore<S>,
        index_dir: &Path,
        state_file: &Path,
        state: &CatchupState,
        root: &Cid,
        batch_events: &[StoredNostrEvent],
    ) -> Result<()> {
        let root_text = cid_to_nhash(root)?;
        let checkpoint_bytes = std::fs::read(state_file)
            .unwrap_or_else(|_| serde_json::to_vec(state).unwrap_or_default());
        let checkpoint_sha256 = hex::encode(Sha256::digest(&checkpoint_bytes));

        if let Some(endpoint) = self.verify_endpoint.as_deref() {
            let report = verify_published_root(
                event_store,
                endpoint,
                root,
                &root_text,
                batch_events,
                &self.canary_ids,
                self.verify_sample_events,
            )
            .await
            .context("public HTTP verification failed; holding root publication")?;
            eprintln!(
                "{}",
                serde_json::json!({
                    "type": "archive-verification",
                    "phase": "complete",
                    "elapsedMs": report.elapsed_ms,
                    "sampledEvents": report.sampled_events,
                    "canariesChecked": report.canaries_checked,
                    "requests": report.http_requests,
                    "batchRequests": report.batch_requests,
                    "bytes": report.bytes_read,
                })
            );
        }

        if let Some((keys, pub_cfg)) = self.publish_setup.as_ref() {
            let head = publish_root_pointer(
                keys,
                pub_cfg,
                root,
                &root_text,
                self.last_published.as_ref(),
            )
            .await
            .context("publish kind-30064 root pointer")?;

            let record = serde_json::json!({
                "format": "hashtree/nostr-index-publication@1",
                "root": root_text,
                "candidate": {
                    "state": state,
                    "checkpointSha256": checkpoint_sha256,
                },
                "event": head.signed_event,
                "confirmedRelays": head.confirmed_relays,
            });
            if let Some(outbox_path) = self.outbox_current_file.as_deref() {
                if let Some(parent) = outbox_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                persist_json_atomic(outbox_path, &record, "publication outbox current")?;
            }
            write_latest_root_atomic(index_dir, &root_text)?;

            // Healthcheck-compatible single-line acknowledgement on stdout.
            let ack = serde_json::json!({
                "eventId": head.event_id,
                "checkpointSha256": checkpoint_sha256,
                "nextAuthor": state.next_author,
                "confirmedRelays": head.confirmed_relays,
            });
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "{ack}")?;
            stdout.flush()?;

            self.last_published = Some(head);
        }

        Ok(())
    }

    /// Post-backfill steady-state live sync loop using the already-warm store & caches.
    pub(super) async fn run_live_loop<S: Store>(
        &mut self,
        store: &HashtreeStore,
        event_store: &NostrEventStore<S>,
        index_dir: &Path,
        state_file: &Path,
        mut root: Cid,
        mut state: CatchupState,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(Cid, CatchupState)> {
        let Some(mut intake) = self.live_intake.take() else {
            return Ok((root, state));
        };
        let mut buffered: Vec<StoredNostrEvent> = Vec::new();
        let mut buffered_ids: HashSet<String> = HashSet::new();
        let mut ticker = tokio::time::interval(Duration::from_secs(self.live_commit_interval_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;

        eprintln!(
            "Nostr catchup backfill complete (authors={}/{}); entering continuous live sync (interval={}s)",
            state.next_author,
            state.policy.author_count,
            self.live_commit_interval_secs
        );

        let loop_res: Result<()> = async {
            while !*shutdown_rx.borrow() {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {}
                    sig = intake.rx.recv() => {
                        match sig {
                            Some(IntakeSignal::Event(ev)) => {
                                if buffered_ids.insert(ev.id.clone()) {
                                    buffered.push(ev);
                                }
                                if buffered.len() < self.live_commit_max_events {
                                    continue;
                                }
                            }
                            Some(IntakeSignal::RelayEose(_)) => continue,
                            None => break,
                        }
                    }
                }

                if buffered.is_empty() {
                    continue;
                }
                let batch = std::mem::take(&mut buffered);
                buffered_ids.clear();
                let started = Instant::now();
                let report = event_store
                    .build_with_superseded_nodes(Some(&root), batch.clone())
                    .await
                    .context("append live events in post-backfill sync")?;
                let Some(next_root) = report.root else {
                    continue;
                };
                event_store.validate_index_root(Some(&next_root)).await?;
                store.force_sync().context("force-sync live sync blocks")?;
                state.root = cid_to_nhash(&next_root)?;
                state.events_received = state.events_received.saturating_add(batch.len() as u64);
                state.pass_until = unix_now_secs().max(state.pass_until);
                root = next_root;

                let live_state_file = index_dir.join(LIVE_SYNC_STATE_FILE);
                store.admit_checkpoint_write(
                    &live_state_file,
                    serde_json::to_vec(&state)?.len() + 1,
                )?;
                persist_json_atomic(&live_state_file, &state, "Nostr live sync state")?;
                self.verify_and_publish(
                    event_store,
                    index_dir,
                    if live_state_file.exists() {
                        &live_state_file
                    } else {
                        state_file
                    },
                    &state,
                    &root,
                    &batch,
                )
                .await?;
                eprintln!(
                    "Nostr live sync commit: events={} elapsed_ms={}",
                    batch.len(),
                    started.elapsed().as_millis()
                );
            }
            Ok(())
        }
        .await;

        self.live_intake = Some(intake);
        loop_res?;
        Ok((root, state))
    }

    pub(super) async fn shutdown(self) {
        if let Some(intake) = self.live_intake {
            intake.shutdown().await;
        }
    }
}

pub(super) fn install_shutdown_signal() -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    let ctrl_c_tx = tx.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = ctrl_c_tx.send(true);
    });
    #[cfg(unix)]
    {
        let term_tx = tx;
        tokio::spawn(async move {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                let _ = sig.recv().await;
                let _ = term_tx.send(true);
            }
        });
    }
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_nostr::catchup::CatchupSourceMode;
    use tempfile::TempDir;

    fn sample_policy() -> CatchupPolicy {
        CatchupPolicy {
            base_root: "nhash1base".to_owned(),
            source_mode: CatchupSourceMode::BestEffort,
            authors_sha256: "a".repeat(64),
            author_count: 100,
            initial_since: 1_000,
            overlap_secs: 60,
            relays: vec!["wss://relay.example".to_owned()],
            kinds: vec![],
            page_size: 1000,
            max_pages_per_author: 100,
            max_events_per_author: 1000,
            max_bytes_per_author: 1_000_000,
            fetch_timeout_secs: 30,
            index_commit_batch_size: 1024,
        }
    }

    fn completed_state(policy: &CatchupPolicy, root: &str, events: u64) -> CatchupState {
        CatchupState {
            version: 2,
            policy: policy.clone(),
            root: root.to_owned(),
            pass_since: 1_000,
            pass_until: 2_000,
            next_author: policy.author_count,
            events_received: events,
            coverage_head: Some("b".repeat(64)),
        }
    }

    #[test]
    fn load_live_sync_state_resumes_valid_and_rejects_corrupt_or_mismatched() {
        let dir = TempDir::new().unwrap();
        let policy = sample_policy();
        let saved = completed_state(&policy, "nhash1backfill", 500);

        // Missing file -> None
        assert!(load_live_sync_state(dir.path(), &saved, &policy)
            .unwrap()
            .is_none());

        // Valid live state -> Some(live)
        let mut live = completed_state(&policy, "nhash1live", 620);
        live.pass_until = 2_500;
        persist_json_atomic(&dir.path().join(LIVE_SYNC_STATE_FILE), &live, "live").unwrap();
        let loaded = load_live_sync_state(dir.path(), &saved, &policy)
            .unwrap()
            .expect("valid live state");
        assert_eq!(loaded.root, "nhash1live");
        assert_eq!(loaded.events_received, 620);

        // Mismatched coverage_head -> fail closed
        let mut bad_cov = live.clone();
        bad_cov.coverage_head = Some("c".repeat(64));
        persist_json_atomic(&dir.path().join(LIVE_SYNC_STATE_FILE), &bad_cov, "live").unwrap();
        assert!(load_live_sync_state(dir.path(), &saved, &policy).is_err());

        // Regressed event count -> fail closed
        let mut regressed = live.clone();
        regressed.events_received = 499;
        persist_json_atomic(&dir.path().join(LIVE_SYNC_STATE_FILE), &regressed, "live").unwrap();
        assert!(load_live_sync_state(dir.path(), &saved, &policy).is_err());

        // Corrupt JSON -> fail closed
        std::fs::write(dir.path().join(LIVE_SYNC_STATE_FILE), b"{bad json").unwrap();
        assert!(load_live_sync_state(dir.path(), &saved, &policy).is_err());
    }
}
