use super::progress::{emit_upload_progress, UploadProgress};
use super::storage_support::{build_repo_viewer_url, get_hashtree_data_dir};
use super::{fetch_progress_interval, AncestorCheck, PeriodicReporter, PushSpec, RemoteHelper};
use crate::git::progress::RepoTreeBuildProgress;
use crate::git::refs::Ref;
use crate::nostr_client::{
    resolve_identity, BlossomResult, ConcurrentRemoteUpdate, ExpectedBaseRoot,
    PullRequestStateFilter, RepoAnnouncementOptions,
};
use crate::runtime::block_on_result;
use anyhow::{bail, Context, Result};
use flate2::{write::ZlibEncoder, Compression};
use hashtree_core::{HashTree, LinkType, Store};
use nostr_sdk::prelude::{FromBech32, Nip19Coordinate, PublicKey, ToBech32};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Condvar, Mutex,
};
use std::thread;
use std::time::Duration;
use tracing::{debug, info, warn};

const MAX_CONCURRENT_PUSH_RETRIES: usize = 8;
const PENDING_UPLOAD_FLUSH_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_GIT_BATCH_UPLOAD_TARGET_BYTES: usize = 4 * 1024 * 1024;
const GIT_BATCH_UPLOAD_TARGET_BYTES_ENV: &str = "HTREE_GIT_BATCH_UPLOAD_TARGET_BYTES";
const BATCH_UPLOAD_RETRIES: u32 = 4;
const BATCH_UPLOAD_RETRIES_BEFORE_SPLIT: u32 = 2;
const DEFAULT_GIT_PACK_CHECKPOINT_MIN_OBJECTS: usize = 4_096;
pub(super) const GIT_PACK_CHECKPOINT_MIN_OBJECTS_ENV: &str =
    "HTREE_GIT_PACK_CHECKPOINT_MIN_OBJECTS";
const DEFAULT_GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS: usize = 256;
pub(super) const GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS_ENV: &str =
    "HTREE_GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS";
const DEFAULT_GIT_COMMIT_GRAPH_MIN_COMMITS: usize = 16;
pub(super) const GIT_COMMIT_GRAPH_MIN_COMMITS_ENV: &str = "HTREE_GIT_COMMIT_GRAPH_MIN_COMMITS";

pub(super) fn push_error_status(dst: &str, error: &impl std::fmt::Display) -> String {
    eprintln!("  Push to {dst} failed: {error}");
    let reason = error.to_string().replace(['\r', '\n'], " ");
    format!("error {dst} {reason}")
}

pub(super) fn is_visibility_access_error(error: &anyhow::Error) -> bool {
    error.is::<crate::nostr_client::RestrictedRootAccess>()
}

#[cfg(test)]
fn symbolic_head_target_is_deleted(
    refs: &HashMap<String, String>,
    push_specs: &[PushSpec],
) -> bool {
    refs.get("HEAD")
        .and_then(|head| head.strip_prefix("ref: "))
        .is_some_and(|target| {
            push_specs
                .iter()
                .any(|spec| spec.src.is_empty() && spec.dst == target)
        })
}

/// Detect Git directory/file ref conflicts such as `refs/heads/pr` vs `refs/heads/pr/1`.
fn ref_path_conflict(existing_refs: &HashMap<String, String>, candidate: &str) -> Option<String> {
    if !candidate.starts_with("refs/") {
        return None;
    }
    for existing in existing_refs.keys() {
        if !existing.starts_with("refs/") || existing == candidate {
            continue;
        }
        if existing
            .strip_prefix(candidate)
            .is_some_and(|rest| rest.starts_with('/'))
            || candidate
                .strip_prefix(existing)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            return Some(existing.clone());
        }
    }
    None
}

#[cfg(not(target_os = "android"))]
fn try_lock_exclusive(file: &File) -> std::result::Result<(), TryLockError> {
    file.try_lock()
}

#[cfg(not(target_os = "android"))]
fn lock_exclusive(file: &File) -> std::io::Result<()> {
    file.lock()
}

#[cfg(not(target_os = "android"))]
fn unlock_file(file: &File) -> std::io::Result<()> {
    file.unlock()
}

#[cfg(target_os = "android")]
fn try_lock_exclusive(file: &File) -> std::result::Result<(), TryLockError> {
    android_flock(file, libc::LOCK_EX | libc::LOCK_NB).map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            TryLockError::WouldBlock
        } else {
            TryLockError::Error(error)
        }
    })
}

#[cfg(target_os = "android")]
fn lock_exclusive(file: &File) -> std::io::Result<()> {
    android_flock(file, libc::LOCK_EX)
}

#[cfg(target_os = "android")]
fn unlock_file(file: &File) -> std::io::Result<()> {
    android_flock(file, libc::LOCK_UN)
}

#[cfg(target_os = "android")]
fn android_flock(file: &File, operation: libc::c_int) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    if unsafe { libc::flock(file.as_raw_fd(), operation) } == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Advisory per-repository push lock that serializes concurrent pushes from the
/// same host/data-dir and records the last published root hash so waiting pushes
/// know to reload stale ref advertisements.
struct RepoPushLock {
    file: File,
    waited: bool,
    last_published_root: Option<String>,
}

impl RepoPushLock {
    fn acquire(pubkey: &str, repo_name: &str) -> Result<Self> {
        let lock_dir = get_hashtree_data_dir().join("git-push-locks");
        std::fs::create_dir_all(&lock_dir)
            .with_context(|| format!("create {}", lock_dir.display()))?;
        let key_material = format!("{pubkey}\0{repo_name}");
        let lock_id = hex::encode(hashtree_core::sha256(key_material.as_bytes()));
        let lock_path = lock_dir.join(format!("{lock_id}.lock"));
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open {}", lock_path.display()))?;

        let waited = match try_lock_exclusive(&file) {
            Ok(()) => false,
            Err(TryLockError::WouldBlock) => {
                eprintln!(
                    "  Waiting for concurrent push to '{}' to finish...",
                    repo_name
                );
                lock_exclusive(&file).with_context(|| format!("lock {}", lock_path.display()))?;
                true
            }
            Err(TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("try_lock {}", lock_path.display()));
            }
        };

        let mut content = String::new();
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.read_to_string(&mut content);
        let trimmed = content.trim();
        let last_published_root = (trimmed.len() == 64
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| trimmed.to_string());

        Ok(Self {
            file,
            waited,
            last_published_root,
        })
    }

    fn record_published_root(&mut self, root_hash_hex: &str) {
        if self.file.seek(SeekFrom::Start(0)).is_ok()
            && self.file.set_len(0).is_ok()
            && self.file.write_all(root_hash_hex.as_bytes()).is_ok()
        {
            let _ = self.file.flush();
            self.last_published_root = Some(root_hash_hex.to_string());
        }
    }
}

impl Drop for RepoPushLock {
    fn drop(&mut self) {
        let _ = unlock_file(&self.file);
    }
}

struct PublishedRootInfo {
    root_cid: hashtree_core::Cid,
    created_at: u64,
}

enum PushAttemptOutcome {
    Finished {
        results: Vec<String>,
        published: Option<PublishedRootInfo>,
        pushed_refs: Vec<(String, String)>,
        pre_push_remote_refs: HashMap<String, String>,
    },
    ConcurrentUpdate(anyhow::Error),
}

#[derive(Default)]
struct ByteCountWriter {
    bytes: usize,
}

impl Write for ByteCountWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
struct PendingUpload {
    hash: [u8; 32],
    data: Vec<u8>,
}

enum BatchUploadOutcome {
    Uploaded,
    Unsupported(Vec<PendingUpload>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnnounceMode {
    /// Default: publish for pure-htree repos, skip when ngit/GRASP manages the repo
    /// or an existing 30617 announcement includes external (non-htree) clone URLs.
    Auto,
    /// Explicitly disabled (`HTREE_ANNOUNCE=false` or `git config htree.announce false`).
    Disabled,
    /// Explicitly enabled (`HTREE_ANNOUNCE=true` or `git config htree.announce true`):
    /// publish/merge non-destructively even when nostr:// remotes or external clones exist.
    Enabled,
}

fn parse_announce_mode(raw: &str) -> Option<AnnounceMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(AnnounceMode::Auto),
        "0" | "false" | "no" | "off" => Some(AnnounceMode::Disabled),
        "1" | "true" | "yes" | "on" => Some(AnnounceMode::Enabled),
        _ => None,
    }
}

fn resolve_announce_mode() -> AnnounceMode {
    if let Ok(raw) = std::env::var("HTREE_ANNOUNCE") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if let Some(mode) = parse_announce_mode(trimmed) {
                return mode;
            }
            warn!(
                "Ignoring invalid HTREE_ANNOUNCE value '{}'; expected auto, true, or false",
                trimmed
            );
        }
    }

    if let Ok(output) = Command::new("git")
        .args(["config", "--get", "htree.announce"])
        .output()
    {
        if output.status.success() {
            let raw = String::from_utf8_lossy(&output.stdout);
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if let Some(mode) = parse_announce_mode(trimmed) {
                    return mode;
                }
                warn!(
                    "Ignoring invalid git config htree.announce value '{}'; expected auto, true, or false",
                    trimmed
                );
            }
        }
    }

    AnnounceMode::Auto
}

fn strip_optional_git_suffix(value: &str) -> &str {
    value
        .strip_suffix(".git")
        .or_else(|| value.strip_suffix(".GIT"))
        .unwrap_or(value)
}

fn repo_path_matches(path: &str, repo_name: &str) -> bool {
    let cleaned_path = strip_optional_git_suffix(path.trim().trim_matches('/'));
    let cleaned_repo = strip_optional_git_suffix(repo_name.trim().trim_matches('/'));
    if cleaned_path.is_empty() || cleaned_repo.is_empty() {
        return false;
    }
    cleaned_path == cleaned_repo || cleaned_path.ends_with(&format!("/{cleaned_repo}"))
}

pub(super) fn nostr_coordinate_matches_self_repo(
    raw: &str,
    self_pubkey_hex: &str,
    repo_name: &str,
) -> bool {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix("nostr:").unwrap_or(trimmed).trim();
    if trimmed.is_empty() {
        return false;
    }

    if trimmed.to_ascii_lowercase().starts_with("naddr1") {
        return match Nip19Coordinate::from_bech32(trimmed) {
            Ok(coord) => {
                coord
                    .coordinate
                    .public_key
                    .to_hex()
                    .eq_ignore_ascii_case(self_pubkey_hex)
                    && (coord.coordinate.identifier.is_empty()
                        || coord.coordinate.identifier == repo_name)
            }
            Err(_) => true,
        };
    }

    if let Some((owner, name)) = crate::nostr_client::nip34::parse_repo_address(trimmed) {
        return owner.eq_ignore_ascii_case(self_pubkey_hex) && name == repo_name;
    }

    true
}

pub(super) fn remote_url_matches_self_nostr_or_grasp(
    url: &str,
    self_pubkey_hex: &str,
    repo_name: &str,
) -> bool {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    let prefix_len = if lower.starts_with("nostr://") {
        "nostr://".len()
    } else if lower.starts_with("grasp://") {
        "grasp://".len()
    } else {
        return false;
    };

    let without_scheme = &trimmed[prefix_len..];
    let without_fragment = without_scheme.split(['#', '?']).next().unwrap_or("");
    let rest = without_fragment.trim_matches('/');
    if rest.is_empty() {
        return false;
    }

    let rest = rest
        .strip_prefix("ssh/")
        .or_else(|| rest.strip_prefix("SSH/"))
        .unwrap_or(rest);
    let (first, tail) = rest.split_once('/').unwrap_or((rest, ""));

    if first.to_ascii_lowercase().starts_with("naddr1") {
        return nostr_coordinate_matches_self_repo(first, self_pubkey_hex, repo_name);
    }

    if first.to_ascii_lowercase().starts_with("npub1") {
        if let Ok(pk) = PublicKey::parse(first) {
            if !pk.to_hex().eq_ignore_ascii_case(self_pubkey_hex) {
                return false;
            }
            return tail.is_empty() || repo_path_matches(tail, repo_name);
        }
    }

    for segment in rest.split('/') {
        if segment.to_ascii_lowercase().starts_with("npub1") {
            if let Ok(pk) = PublicKey::parse(segment) {
                if !pk.to_hex().eq_ignore_ascii_case(self_pubkey_hex) {
                    return false;
                }
                return repo_path_matches(rest, repo_name);
            }
        }
    }

    repo_path_matches(rest, repo_name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ForkSourceRepo {
    pubkey_hex: String,
    repo_name: String,
    canonical_url: String,
}

#[derive(Clone, Default)]
struct UploadCounters {
    uploaded: Arc<AtomicUsize>,
    skipped_diff: Arc<AtomicUsize>,
    skipped_server: Arc<AtomicUsize>,
    failed: Arc<AtomicUsize>,
    completed: Arc<AtomicUsize>,
    discovered_total: Arc<AtomicUsize>,
}

pub(super) struct GitPackCheckpointPlan {
    pub(super) packs: Vec<GitPackCheckpointPackPlan>,
    pub(super) covered_objects: HashSet<String>,
    pub(super) require_byte_savings: bool,
}

pub(super) struct GitPackCheckpointPackPlan {
    pub(super) tip: String,
    pub(super) exclude_tip: Option<String>,
}

struct RepoTreeProgressReporter {
    stop: Arc<(Mutex<bool>, Condvar)>,
    printed: Arc<AtomicBool>,
    handle: thread::JoinHandle<()>,
}

impl RepoTreeProgressReporter {
    fn start(label: &str, progress: RepoTreeBuildProgress) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let printed = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_printed = Arc::clone(&printed);
        let label = label.to_string();

        let handle = thread::spawn(move || {
            let interval = fetch_progress_interval();
            let (lock, cvar) = &*thread_stop;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*stopped {
                let (guard, timeout) = cvar
                    .wait_timeout(stopped, interval)
                    .unwrap_or_else(|e| e.into_inner());
                stopped = guard;
                if *stopped {
                    return;
                }
                if timeout.timed_out() {
                    eprintln!("{}", progress.snapshot().format_for_label(&label));
                    thread_printed.store(true, Ordering::Relaxed);
                }
            }
        });

        Self {
            stop,
            printed,
            handle,
        }
    }

    fn finish<E: std::fmt::Display>(
        self,
        label: &str,
        progress: &RepoTreeBuildProgress,
        error: Option<&E>,
    ) {
        let (lock, cvar) = &*self.stop;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
        let _ = self.handle.join();

        if !self.printed.load(Ordering::Relaxed) {
            return;
        }

        match error {
            Some(err) => {
                eprintln!("  {}: failed ({})", label, err);
            }
            None => {
                eprintln!("{}", progress.snapshot().format_for_label(label));
            }
        }
    }
}

fn effective_upload_concurrency(server_count: usize, configured: usize) -> usize {
    let configured = configured.max(1);
    if server_count == 0 {
        1
    } else {
        configured
    }
}

fn git_batch_upload_target_bytes() -> usize {
    std::env::var(GIT_BATCH_UPLOAD_TARGET_BYTES_ENV)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_GIT_BATCH_UPLOAD_TARGET_BYTES)
        .clamp(1, hashtree_blossom::BATCH_UPLOAD_MAX_BYTES)
}

fn batch_upload_retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(1 << attempt.min(3))
}

pub(super) fn ensure_blossom_publish_ready(result: &BlossomResult) -> Result<()> {
    if !result.local_complete {
        bail!(
            "Failed to prepare complete repo tree in local hashtree store; not publishing incomplete root"
        );
    }

    if result.degraded || result.succeeded.is_empty() {
        let failed = if result.failed.is_empty() {
            "unknown write server(s)".to_string()
        } else {
            result.failed.join(", ")
        };
        bail!(
            "no Blossom write server accepted the complete repository ({}); not publishing root",
            failed
        );
    }

    Ok(())
}

fn git_pack_checkpoint_min_objects() -> usize {
    std::env::var(GIT_PACK_CHECKPOINT_MIN_OBJECTS_ENV)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_GIT_PACK_CHECKPOINT_MIN_OBJECTS)
}

fn git_pack_checkpoint_underfull_min_objects() -> usize {
    std::env::var(GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS_ENV)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS)
}

fn git_commit_graph_min_commits() -> usize {
    std::env::var(GIT_COMMIT_GRAPH_MIN_COMMITS_ENV)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_GIT_COMMIT_GRAPH_MIN_COMMITS)
}

pub(super) async fn collect_complete_hashes<S: Store>(
    tree: &HashTree<S>,
    root: &hashtree_core::Cid,
    concurrency: usize,
) -> Result<HashSet<[u8; 32]>, hashtree_core::HashTreeError> {
    use futures::stream::{self, StreamExt};

    let hashes = hashtree_core::collect_hashes(tree, root, concurrency).await?;
    let store = tree.get_store();
    let check_concurrency = concurrency.max(1);
    {
        let mut checks = stream::iter(hashes.iter().copied().map(|hash| {
            let store = store.clone();
            async move {
                match store.has(&hash).await {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(hashtree_core::HashTreeError::MissingChunk(hex::encode(
                        hash,
                    ))),
                    Err(err) => Err(hashtree_core::HashTreeError::Store(err.to_string())),
                }
            }
        }))
        .buffer_unordered(check_concurrency);
        while let Some(result) = checks.next().await {
            result?;
        }
    }
    Ok(hashes)
}

fn record_batch_upload_result(counters: &UploadCounters, attempted: usize, uploaded: usize) {
    let uploaded = uploaded.min(attempted);
    let existing = attempted.saturating_sub(uploaded);
    counters.uploaded.fetch_add(uploaded, Ordering::Relaxed);
    counters
        .skipped_server
        .fetch_add(existing, Ordering::Relaxed);

    counters.completed.fetch_add(attempted, Ordering::Relaxed);
}

fn upload_progress_from_counters(
    counters: &UploadCounters,
    discovery_complete: &AtomicBool,
    has_old_tree: bool,
) -> super::progress::UploadProgress {
    let discovered = counters.discovered_total.load(Ordering::Relaxed);
    UploadProgress {
        processed: counters.completed.load(Ordering::Relaxed),
        discovered,
        total: discovery_complete
            .load(Ordering::Relaxed)
            .then_some(discovered),
        uploaded: counters.uploaded.load(Ordering::Relaxed),
        skipped_diff: counters.skipped_diff.load(Ordering::Relaxed),
        skipped_server: counters.skipped_server.load(Ordering::Relaxed),
        failed: counters.failed.load(Ordering::Relaxed),
        has_old_tree,
    }
}

fn spawn_periodic_upload_progress(
    counters: UploadCounters,
    discovery_complete: Arc<AtomicBool>,
    has_old_tree: bool,
) -> PeriodicReporter {
    PeriodicReporter::spawn(fetch_progress_interval(), move || {
        emit_upload_progress(upload_progress_from_counters(
            &counters,
            &discovery_complete,
            has_old_tree,
        ));
    })
}

async fn upload_one_pending_batch_to_server(
    batch: &[PendingUpload],
    blossom: &hashtree_blossom::BlossomClient,
    server: &str,
    counters: &UploadCounters,
) -> Result<Option<()>> {
    upload_one_pending_batch_to_server_with_retries(
        batch,
        blossom,
        server,
        counters,
        BATCH_UPLOAD_RETRIES,
    )
    .await
}

async fn upload_one_pending_batch_to_server_with_retries(
    batch: &[PendingUpload],
    blossom: &hashtree_blossom::BlossomClient,
    server: &str,
    counters: &UploadCounters,
    max_attempts: u32,
) -> Result<Option<()>> {
    let mut last_error = String::new();
    let max_attempts = max_attempts.max(1);
    for attempt in 0..max_attempts {
        if attempt > 0 {
            tokio::time::sleep(batch_upload_retry_delay(attempt - 1)).await;
        }

        match upload_one_pending_batch_attempt_to_server(batch, blossom, server, counters).await {
            Ok(result) => return Ok(result),
            Err(err) => {
                last_error = err.to_string();
                debug!(
                    "Blossom batch upload attempt {}/{} failed on {}: {}",
                    attempt + 1,
                    max_attempts,
                    server,
                    last_error
                );
            }
        }
    }

    Err(anyhow::anyhow!(
        "Blossom batch upload failed on {} after {} attempts: {}",
        server,
        max_attempts,
        last_error
    ))
}

async fn upload_one_pending_batch_attempt_to_server(
    batch: &[PendingUpload],
    blossom: &hashtree_blossom::BlossomClient,
    server: &str,
    counters: &UploadCounters,
) -> Result<Option<()>> {
    let items: Vec<_> = batch
        .iter()
        .map(|item| {
            hashtree_blossom::BatchUploadItem::new(hex::encode(item.hash), item.data.clone())
        })
        .collect();

    match blossom.upload_batch_to_server(server, &items).await {
        Ok(Some(result)) => {
            record_batch_upload_result(counters, batch.len(), result.uploaded);
            Ok(Some(()))
        }
        Ok(None) => Ok(None),
        Err(err) => Err(anyhow::anyhow!("{}", err)),
    }
}

async fn upload_pending_batch_adaptive_to_server(
    batch: Vec<PendingUpload>,
    blossom: &hashtree_blossom::BlossomClient,
    server: &str,
    counters: &UploadCounters,
) -> Result<BatchUploadOutcome> {
    let mut stack = vec![batch];
    let mut unsupported = Vec::new();

    while let Some(mut batch) = stack.pop() {
        if batch.len() <= 1 {
            match upload_one_pending_batch_to_server(&batch, blossom, server, counters).await {
                Ok(Some(())) => {}
                Ok(None) => unsupported.append(&mut batch),
                Err(err) => return Err(err),
            }
            continue;
        }

        match upload_one_pending_batch_to_server_with_retries(
            &batch,
            blossom,
            server,
            counters,
            BATCH_UPLOAD_RETRIES_BEFORE_SPLIT,
        )
        .await
        {
            Ok(Some(())) => {}
            Ok(None) => unsupported.append(&mut batch),
            Err(err) => {
                let mid = batch.len() / 2;
                let right = batch.split_off(mid);
                debug!(
                    "Splitting failed Blossom batch upload on {} from {} blobs into {} + {} blobs: {}",
                    server,
                    mid + right.len(),
                    mid,
                    right.len(),
                    err
                );
                stack.push(right);
                stack.push(batch);
            }
        }
    }

    if unsupported.is_empty() {
        Ok(BatchUploadOutcome::Uploaded)
    } else {
        Ok(BatchUploadOutcome::Unsupported(unsupported))
    }
}

fn split_pending_upload_batches(
    items: Vec<PendingUpload>,
    batch_target_bytes: usize,
) -> Vec<Vec<PendingUpload>> {
    let mut batches = Vec::new();
    let mut batch = Vec::new();
    let mut batch_bytes = 0usize;

    for item in items {
        let item_len = item.data.len();
        let would_overflow = !batch.is_empty()
            && (batch.len() >= hashtree_blossom::BATCH_UPLOAD_MAX_BLOBS
                || batch_bytes.saturating_add(item_len) > batch_target_bytes);
        if would_overflow {
            batches.push(std::mem::take(&mut batch));
            batch_bytes = 0;
        }

        batch_bytes = batch_bytes.saturating_add(item_len);
        batch.push(item);
    }

    if !batch.is_empty() {
        batches.push(batch);
    }

    batches
}

async fn archive_hashes(
    tree: &HashTree<super::cached_store::CachedStore>,
    root: hashtree_core::Cid,
    concurrency: usize,
) -> Result<HashSet<[u8; 32]>> {
    use hashtree_core::tree_walk::{child_cid, WalkContext};
    use std::borrow::Cow;

    const ARCHIVE_PREFETCH_WAVE: usize = 2048;
    const ARCHIVE_DECODE_CHUNK: usize = 256;

    let store = tree.get_store();
    let prefetch_concurrency = concurrency.max(16);
    let mut hashes = HashSet::new();
    let mut visited = HashSet::new();
    let mut frontier = vec![(root, WalkContext::Directory)];
    let verified_count = Arc::new(AtomicUsize::new(0));
    let progress_counter = Arc::clone(&verified_count);
    let progress = PeriodicReporter::spawn(fetch_progress_interval(), move || {
        eprintln!(
            "  Verifying archive: {} blocks...",
            progress_counter.load(Ordering::Relaxed)
        );
    });

    let walk_result: Result<HashSet<[u8; 32]>> = async {
        while !frontier.is_empty() {
            let mut level = Vec::with_capacity(frontier.len());
            for (cid, context) in std::mem::take(&mut frontier) {
                if visited.insert((cid.hash, cid.key, context)) {
                    level.push((cid, context));
                }
            }
            if level.is_empty() {
                break;
            }

            let mut next_frontier = Vec::new();
            for wave in level.chunks(ARCHIVE_PREFETCH_WAVE) {
                let wave_hashes: Vec<[u8; 32]> = wave.iter().map(|(cid, _)| cid.hash).collect();
                store
                    .prefetch_missing(&wave_hashes, prefetch_concurrency)
                    .await;

                for chunk in wave.chunks(ARCHIVE_DECODE_CHUNK) {
                    let chunk_hashes: Vec<[u8; 32]> =
                        chunk.iter().map(|(cid, _)| cid.hash).collect();
                    let blobs = store.get_many(&chunk_hashes).await?;
                    let mut present_blobs = Vec::with_capacity(chunk.len());
                    for ((cid, _), blob) in chunk.iter().zip(blobs) {
                        let data = blob.with_context(|| {
                            format!(
                                "required archive block {} is unavailable",
                                hex::encode(cid.hash)
                            )
                        })?;
                        hashes.insert(cid.hash);
                        present_blobs.push(data);
                    }
                    verified_count.store(hashes.len(), Ordering::Relaxed);

                    let decoded: Vec<Result<Option<hashtree_core::TreeNode>>> = if chunk.len() >= 16
                    {
                        let threads = std::thread::available_parallelism()
                            .map(|n| n.get())
                            .unwrap_or(4)
                            .clamp(2, 8)
                            .min(chunk.len());
                        let part_size = chunk.len().div_ceil(threads);
                        std::thread::scope(|scope| {
                            let handles: Vec<_> = chunk
                                .chunks(part_size)
                                .zip(present_blobs.chunks(part_size))
                                .map(|(meta_part, data_part)| {
                                    scope.spawn(move || {
                                        meta_part
                                            .iter()
                                            .zip(data_part.iter())
                                            .map(|((cid, context), data)| {
                                                context
                                                    .decode(cid, Cow::Borrowed(data.as_slice()))
                                                    .map_err(anyhow::Error::from)
                                            })
                                            .collect::<Vec<_>>()
                                    })
                                })
                                .collect();
                            let mut out = Vec::with_capacity(chunk.len());
                            for handle in handles {
                                out.extend(
                                    handle
                                        .join()
                                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                                );
                            }
                            out
                        })
                    } else {
                        chunk
                            .iter()
                            .zip(present_blobs.iter())
                            .map(|((cid, context), data)| {
                                context
                                    .decode(cid, Cow::Borrowed(data.as_slice()))
                                    .map_err(anyhow::Error::from)
                            })
                            .collect()
                    };

                    drop(present_blobs);

                    for ((cid, context), maybe_node) in chunk.iter().zip(decoded) {
                        if let Some(node) = maybe_node? {
                            let inner = if context.is_wrapped_directory(&node) {
                                Some(tree.read_wrapped_directory(cid, &node).await?)
                            } else {
                                None
                            };
                            for node in std::iter::once(node).chain(inner) {
                                for link in &node.links {
                                    next_frontier.push((
                                        child_cid(cid, link),
                                        WalkContext::for_link(node.node_type, link),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            frontier = next_frontier;
        }
        Ok(hashes)
    }
    .await;

    progress.finish().await;
    walk_result
}

const GIT_BATCH_MAX_PACK_SIZE: &str = "16m";
type PackCheckpointBundle = (BTreeMap<String, Vec<u8>>, HashSet<String>);

// Public mirrors can opt into a full integrity check on the writer itself.
fn allow_public_readback(private: bool, link: bool) -> bool {
    !private
        && !link
        && Command::new("git")
            .args([
                "config",
                "--local",
                "--bool",
                "--get",
                "htree.verifyReadback",
            ])
            .output()
            .is_ok_and(|o| o.status.success() && o.stdout == b"true\n")
}

pub(super) async fn verify_archive_readback(
    blossom: &hashtree_blossom::BlossomClient,
    server: &str,
    hashes: &HashSet<[u8; 32]>,
    concurrency: usize,
) -> Result<()> {
    use futures::{stream, StreamExt, TryStreamExt};
    let reader = blossom.clone().with_read_servers(vec![server.to_owned()]);
    let required = hashes.iter().copied().collect::<Vec<_>>();
    let mut batch = true;
    for chunk in required.chunks(32) {
        let mut missing: HashSet<_> = chunk.iter().copied().collect();
        if batch {
            let ids = chunk.iter().map(hex::encode).collect::<Vec<_>>();
            match reader.download_batch_from_server(server, &ids).await? {
                Some(items) => {
                    for (hash, data) in items {
                        anyhow::ensure!(
                            hashtree_core::sha256(&data) == hash && missing.remove(&hash),
                            "unexpected or corrupt Git archive block"
                        );
                    }
                }
                None => batch = false,
            }
        }
        // Plain BUD-01 writers and size-limited batches use bounded GETs.
        stream::iter(missing.into_iter())
            .map(|hash| {
                let reader = &reader;
                async move {
                    let key = hex::encode(hash);
                    reader
                        .download(&key)
                        .await
                        .with_context(|| format!("Git archive block {key} failed readback"))?;
                    Ok::<_, anyhow::Error>(())
                }
            })
            .buffer_unordered(concurrency.clamp(1, 8))
            .try_collect::<()>()
            .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn upload_archive_to_writer(
    store: &super::cached_store::CachedStore,
    hashes: &HashSet<[u8; 32]>,
    root_hash: &str,
    blossom: &hashtree_blossom::BlossomClient,
    server: &str,
    counters: &UploadCounters,
    concurrency: usize,
    force_upload: bool,
    readback: bool,
) -> Result<()> {
    // Inventory is only an optimization. Plain BUD-02 writers get all blocks.
    let mut to_upload: Vec<_> = hashes.iter().copied().collect();
    if !force_upload {
        let ids = to_upload.iter().map(hex::encode).collect::<Vec<_>>();
        if let Some(present) = blossom.check_uploads_on_server(&ids, server).await {
            to_upload.retain(|hash| !present.contains(&hex::encode(hash)));
            record_batch_upload_result(counters, hashes.len() - to_upload.len(), 0);
        }
    }
    to_upload.sort_unstable();
    let mut batch_supported = true;
    let mut window = Vec::new();
    let mut bytes = 0usize;
    for chunk in to_upload.chunks(256) {
        let blobs = store.get_many(chunk).await?;
        for (&hash, blob) in chunk.iter().zip(blobs) {
            let data = blob.with_context(|| {
                format!(
                    "required archive block {} disappeared before upload",
                    hex::encode(hash)
                )
            })?;
            bytes = bytes.saturating_add(data.len());
            window.push(PendingUpload { hash, data });
            if bytes >= PENDING_UPLOAD_FLUSH_BYTES
                || window.len() >= hashtree_blossom::BATCH_UPLOAD_MAX_BLOBS
            {
                upload_window_to_writer(
                    std::mem::take(&mut window),
                    blossom,
                    server,
                    counters,
                    concurrency,
                    &mut batch_supported,
                )
                .await?;
                bytes = 0;
            }
        }
    }
    upload_window_to_writer(
        window,
        blossom,
        server,
        counters,
        concurrency,
        &mut batch_supported,
    )
    .await?;
    if blossom.check_on_server(root_hash, server).await
        != hashtree_blossom::BlobAvailability::Present
    {
        anyhow::bail!("repository root is not readable on its writer");
    }
    if readback {
        verify_archive_readback(blossom, server, hashes, concurrency).await?;
        eprintln!(
            "  Verified all {} public Git blocks by readback.",
            hashes.len()
        );
    }
    Ok(())
}

async fn upload_window_to_writer(
    items: Vec<PendingUpload>,
    blossom: &hashtree_blossom::BlossomClient,
    server: &str,
    counters: &UploadCounters,
    concurrency: usize,
    batch_supported: &mut bool,
) -> Result<()> {
    use futures::stream::{self, StreamExt, TryStreamExt};

    let (batchable, mut singles): (Vec<_>, Vec<_>) = items.into_iter().partition(|item| {
        *batch_supported && item.data.len() <= hashtree_blossom::BATCH_UPLOAD_MAX_BYTES
    });
    let batches = split_pending_upload_batches(batchable, git_batch_upload_target_bytes());
    let mut uploads =
        stream::iter(batches.into_iter().map(|batch| {
            upload_pending_batch_adaptive_to_server(batch, blossom, server, counters)
        }))
        .buffer_unordered(concurrency);
    while let Some(result) = uploads.next().await {
        if let BatchUploadOutcome::Unsupported(mut fallback) = result? {
            *batch_supported = false;
            singles.append(&mut fallback);
        }
    }

    stream::iter(singles.into_iter().map(Ok::<_, anyhow::Error>))
        .try_for_each_concurrent(concurrency, |item| async move {
            let (_, inserted) = blossom.upload_if_missing(&item.data).await?;
            record_batch_upload_result(counters, 1, usize::from(inserted));
            Ok(())
        })
        .await
}

impl RemoteHelper {
    fn upload_concurrency(&self, server_count: usize) -> usize {
        effective_upload_concurrency(server_count, self.config.blossom.upload_concurrency)
    }

    pub(super) fn reupload_cached_remote_root_after_missing_download(
        &self,
        error_message: &str,
    ) -> Result<bool> {
        if !Self::is_missing_root_download_error(error_message) {
            return Ok(false);
        }

        let Some(root_hash) = self.nostr.get_cached_root_hash(&self.repo_name).cloned() else {
            return Ok(false);
        };
        let encryption_key = self
            .nostr
            .get_cached_encryption_key(&self.repo_name)
            .copied();
        let short_root = &root_hash[..12.min(root_hash.len())];
        eprintln!(
            "  Existing htree root {} is missing from Blossom; reuploading from local store...",
            short_root
        );

        let result = self.push_to_file_servers(&root_hash, encryption_key.as_ref());
        ensure_blossom_publish_ready(&result)?;
        eprintln!("  Reuploaded existing htree root {}", short_root);

        Ok(true)
    }

    fn load_existing_remote_refs_with_missing_root_repair(
        &mut self,
        force_refresh: bool,
        allow_local_daemon: bool,
    ) -> Result<Option<String>> {
        match self.load_existing_remote_refs(force_refresh, allow_local_daemon) {
            Ok(root_hash) => Ok(root_hash),
            Err(err) => {
                let err_message = err.to_string();
                if !Self::is_missing_root_download_error(&err_message) {
                    return Err(err);
                }

                match self.reupload_cached_remote_root_after_missing_download(&err_message) {
                    Ok(true) => self.load_existing_remote_refs(force_refresh, allow_local_daemon),
                    Ok(false) => Err(err),
                    Err(repair_err) => {
                        eprintln!(
                            "  Warning: Could not reupload missing htree root from local store: {}",
                            repair_err
                        );
                        Err(err)
                    }
                }
            }
        }
    }

    fn populate_storage_peeled_tag_targets(&self) {
        let Ok(refs) = self.storage.list_refs() else {
            return;
        };
        let tag_oids: Vec<String> = refs
            .into_iter()
            .filter_map(|(name, value)| {
                name.starts_with("refs/tags/")
                    .then(|| value.trim().to_string())
            })
            .collect();
        if tag_oids.is_empty() {
            let _ = self.storage.set_peeled_tag_targets(HashMap::new());
            return;
        }
        match Self::peel_local_tag_targets(&tag_oids) {
            Ok(peeled) => {
                let _ = self.storage.set_peeled_tag_targets(peeled);
            }
            Err(err) => {
                debug!("Local tag peeling skipped before tree build: {}", err);
            }
        }
    }

    pub(super) fn build_tree_with_progress(&self, label: &str) -> Result<hashtree_core::Cid> {
        self.populate_storage_peeled_tag_targets();
        let progress = RepoTreeBuildProgress::new();
        let reporter = RepoTreeProgressReporter::start(label, progress.clone());
        let result = self.storage.build_tree_with_progress(&progress);
        reporter.finish(label, &progress, result.as_ref().err());
        Ok(result?)
    }

    fn build_tree_with_base_progress<S: Store>(
        &self,
        label: &str,
        base_tree: Option<&HashTree<S>>,
        base_root: Option<&hashtree_core::Cid>,
        base_tree_sha: Option<&str>,
    ) -> Result<hashtree_core::Cid> {
        self.populate_storage_peeled_tag_targets();
        let progress = RepoTreeBuildProgress::new();
        let reporter = RepoTreeProgressReporter::start(label, progress.clone());
        let result = self.storage.build_tree_with_base_objects_with_progress(
            base_tree,
            base_root,
            base_tree_sha,
            &progress,
        );
        reporter.finish(label, &progress, result.as_ref().err());
        Ok(result?)
    }

    pub(super) fn build_tree_with_cached_remote_root(
        &self,
        label: &str,
        delta_base: Option<&str>,
    ) -> Result<Option<hashtree_core::Cid>> {
        #[cfg(test)]
        self.cached_root_build_attempts
            .fetch_add(1, Ordering::Relaxed);
        let Some(root_hash) = self.nostr.get_cached_root_hash(&self.repo_name).cloned() else {
            return Ok(None);
        };

        if self.is_slow() {
            eprintln!("  {label}...");
        }

        let encryption_key = self
            .nostr
            .get_cached_encryption_key(&self.repo_name)
            .copied();
        let (cached_tree, _) = self.build_cached_fetch_tree()?;
        let root_bytes = hex::decode(&root_hash).context("Invalid cached root hash hex")?;
        let root_arr: [u8; 32] = root_bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("Cached root hash must be 32 bytes"))?;
        let cached_root_cid = hashtree_core::Cid {
            hash: root_arr,
            key: encryption_key,
        };

        let base_tree_sha = delta_base
            .map(Self::resolve_tree_sha)
            .transpose()
            .context("resolve delta base tree")?;

        self.build_tree_with_base_progress(
            label,
            Some(&cached_tree),
            Some(&cached_root_cid),
            base_tree_sha.as_deref(),
        )
        .map(Some)
    }

    fn cached_remote_root_has_git_pack_checkpoint(&self) -> Result<Option<bool>> {
        let Some(root_hash) = self.nostr.get_cached_root_hash(&self.repo_name).cloned() else {
            return Ok(None);
        };
        let encryption_key = self
            .nostr
            .get_cached_encryption_key(&self.repo_name)
            .copied();
        let (cached_tree, _) = self.build_cached_fetch_tree()?;
        let root_bytes = hex::decode(&root_hash).context("Invalid cached root hash hex")?;
        let root_arr: [u8; 32] = root_bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("Cached root hash must be 32 bytes"))?;
        let cached_root_cid = hashtree_core::Cid {
            hash: root_arr,
            key: encryption_key,
        };

        self.storage
            .tree_root_has_git_pack_checkpoint(&cached_tree, &cached_root_cid)
            .map(Some)
            .map_err(Into::into)
    }

    fn cached_remote_root_pack_checkpoint_available(&self) -> bool {
        match self.cached_remote_root_has_git_pack_checkpoint() {
            Ok(Some(has_checkpoint)) => has_checkpoint,
            Ok(None) => false,
            Err(err) => {
                warn!(
                    "Could not inspect cached remote git pack checkpoint; rebuilding checkpoint: {}",
                    err
                );
                false
            }
        }
    }

    fn cached_remote_root_commit_graph_files(&self) -> BTreeMap<String, Vec<u8>> {
        let Some(root_hash) = self.nostr.get_cached_root_hash(&self.repo_name).cloned() else {
            return BTreeMap::new();
        };
        let encryption_key = self
            .nostr
            .get_cached_encryption_key(&self.repo_name)
            .copied();
        let Ok((cached_tree, _)) = self.build_cached_fetch_tree() else {
            return BTreeMap::new();
        };
        let Ok(root_bytes) = hex::decode(&root_hash) else {
            return BTreeMap::new();
        };
        let Ok(root_arr) = <[u8; 32]>::try_from(root_bytes) else {
            return BTreeMap::new();
        };
        let cached_root_cid = hashtree_core::Cid {
            hash: root_arr,
            key: encryption_key,
        };

        match self
            .storage
            .read_tree_commit_graph_files(&cached_tree, &cached_root_cid)
        {
            Ok(files) => files,
            Err(err) => {
                warn!(
                    "Could not read cached remote commit-graph; rebuilding base layer: {}",
                    err
                );
                BTreeMap::new()
            }
        }
    }

    pub(super) fn delta_base_for_push(
        &self,
        sha: &str,
        force_push: bool,
        remote_tip_sha: Option<&str>,
    ) -> Option<String> {
        // Content repair needs full history even when the published tip is unchanged.
        if force_push || self.config.blossom.force_upload {
            return None;
        }

        if let Some(remote_tip) = remote_tip_sha {
            return Some(remote_tip.to_string());
        }

        self.find_existing_remote_delta_base(sha)
    }

    fn find_existing_remote_delta_base(&self, sha: &str) -> Option<String> {
        let default_branch = self.storage.default_branch().ok().flatten();
        let mut default_tip = None;
        let mut heads = Vec::new();
        let mut other_refs = Vec::new();
        for (ref_name, ref_sha) in &self.remote_refs {
            if ref_sha == sha {
                return Some(ref_sha.clone());
            }
            if default_branch.as_deref() == Some(ref_name.as_str()) {
                default_tip = Some(ref_sha.clone());
            } else if ref_name.starts_with("refs/heads/") {
                heads.push(ref_sha.clone());
            } else {
                other_refs.push(ref_sha.clone());
            }
        }

        heads.sort();
        heads.dedup();
        other_refs.sort();
        other_refs.dedup();

        let mut candidates = Vec::new();
        if let Some(tip) = default_tip {
            candidates.push(tip);
        }
        for sha_cand in heads.into_iter().chain(other_refs) {
            if !candidates.contains(&sha_cand) {
                candidates.push(sha_cand);
            }
        }
        if candidates.is_empty() {
            return None;
        }

        // First check if a remote ref is a direct ancestor (fast path for linear
        // branches off HEAD or another remote branch).
        for candidate in candidates.iter().take(64) {
            match self.check_ancestor(candidate, sha) {
                AncestorCheck::Ancestor => return Some(candidate.clone()),
                AncestorCheck::NotAncestor | AncestorCheck::Unknown(_) => {}
            }
        }

        // Otherwise find the closest merge-base with any locally available remote
        // commit so forked release branches and tags only push & pack their delta
        // past the fork point instead of re-listing/re-packing full history.
        let target_commit = Self::peel_local_commit_tips(&[sha.to_string()])
            .ok()?
            .into_iter()
            .next()?;
        let peeled_remote = Self::peel_local_commit_tips(&candidates).ok()?;
        if peeled_remote.is_empty() {
            return None;
        }
        Self::find_best_merge_base(&target_commit, &peeled_remote)
    }

    fn find_best_merge_base(target_commit: &str, remote_commits: &[String]) -> Option<String> {
        const CHUNK_SIZE: usize = 256;
        let mut chunk_bases = Vec::new();
        for chunk in remote_commits.chunks(CHUNK_SIZE) {
            let mut cmd = Command::new("git");
            cmd.arg("merge-base").arg(target_commit);
            for commit in chunk {
                cmd.arg(commit);
            }
            let Ok(output) = cmd.output() else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            if let Some(base) = String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .find(|line| Self::is_hex_object_id(line))
            {
                if base == target_commit {
                    return Some(base.to_string());
                }
                chunk_bases.push(base.to_string());
            }
        }
        chunk_bases.sort();
        chunk_bases.dedup();
        match chunk_bases.len() {
            0 => None,
            1 => chunk_bases.into_iter().next(),
            _ => {
                let mut cmd = Command::new("git");
                cmd.arg("merge-base").arg(target_commit);
                for base in &chunk_bases {
                    cmd.arg(base);
                }
                let output = cmd.output().ok()?;
                if !output.status.success() {
                    return chunk_bases.into_iter().next();
                }
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .map(str::trim)
                    .find(|line| Self::is_hex_object_id(line))
                    .map(str::to_string)
                    .or_else(|| chunk_bases.into_iter().next())
            }
        }
    }

    #[cfg(test)]
    pub(super) fn repair_delta_tree_build(
        &mut self,
        sha: &str,
        dst_ref: &str,
        base: &str,
        reason_label: &str,
        reason: String,
    ) -> Result<hashtree_core::Cid> {
        self.repair_delta_tree_build_opt(sha, dst_ref, Some(base), reason_label, reason)
    }

    fn repair_delta_tree_build_opt(
        &mut self,
        sha: &str,
        dst_ref: &str,
        worktree_base: Option<&str>,
        reason_label: &str,
        reason: String,
    ) -> Result<hashtree_core::Cid> {
        eprintln!("  {reason_label} ({reason}); repairing from verified local history");
        self.hydrate_cached_root_repair(sha)?;
        // Retry once after hydrating the closure, rather than rebuilding the
        // entire tree for each missing object. Keep the inherited packs/refs.
        let local_base = worktree_base.filter(|tip| Self::commit_available_locally(tip));
        self.build_tree_with_cached_remote_root("Merging repaired cached root", local_base)
            .with_context(|| {
                format!("cached-root repair failed for {dst_ref}; source was not published")
            })?
            .context("cached remote root disappeared during repair")
    }

    /// Queue a push operation
    pub(super) fn queue_push(&mut self, arg: &str) -> Result<()> {
        if self.immutable_root.is_some() {
            bail!("Cannot push to an immutable nhash remote; use htree://<npub>/<repo> for pushes");
        }
        // Format: [+]<src>:<dst>
        let force = arg.starts_with('+');
        let arg = if force { &arg[1..] } else { arg };

        let parts: Vec<&str> = arg.splitn(2, ':').collect();
        if parts.len() != 2 {
            bail!("Invalid push spec: {}", arg);
        }

        self.push_specs.push(PushSpec {
            src: parts[0].to_string(),
            dst: parts[1].to_string(),
            force,
        });
        Ok(())
    }

    /// Whether a pushed branch should become HEAD: only when the repository
    /// has no HEAD yet, its HEAD names a branch that no longer exists, or its
    /// HEAD is detached. Pushing another branch keeps the default branch.
    fn head_needs_target(&self) -> Result<bool> {
        Ok(match self.storage.read_ref("HEAD")? {
            Some(Ref::Symbolic(target)) => self.storage.read_ref(&target)?.is_none(),
            Some(Ref::Direct(_)) | None => true,
        })
    }

    /// The pusher's checked-out branch, preferred as HEAD of a repository
    /// that needs one.
    fn local_current_branch() -> Option<String> {
        let output = Command::new("git")
            .args(["symbolic-ref", "-q", "HEAD"])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Point HEAD at the pushed branch when it needs a target, and return the
    /// commit whose files the root will show. When HEAD keeps another branch,
    /// preserve it whenever its working tree can be kept (available locally,
    /// inherited from the cached remote root, or imported from remote objects);
    /// only replace HEAD with the pushed branch if the old HEAD's state cannot
    /// be preserved at all.
    fn update_head_for_push(
        &self,
        dst_ref: &str,
        sha: &str,
        can_preserve_remote_head: bool,
    ) -> Result<String> {
        let is_branch = dst_ref.starts_with("refs/heads/");
        if !self.head_needs_target()? {
            let head_tip = match self.storage.default_branch()? {
                Some(branch) if branch != dst_ref => match self.storage.read_ref(&branch)? {
                    Some(Ref::Direct(oid)) => Some((branch, oid.to_hex())),
                    _ => None,
                },
                _ => None,
            };
            match head_tip {
                None => return Ok(sha.to_string()),
                Some((_, tip))
                    if Self::commit_available_locally(&tip)
                        || can_preserve_remote_head
                        || self.storage.has_imported_object(&tip) =>
                {
                    return Ok(tip);
                }
                Some((branch, tip)) if is_branch => eprintln!(
                    "  Warning: HEAD's branch {} is at {}, which is not in this repository; {} becomes HEAD",
                    branch,
                    &tip[..12.min(tip.len())],
                    dst_ref
                ),
                Some(_) => return Ok(sha.to_string()),
            }
        }
        if is_branch {
            self.storage
                .write_ref("HEAD", &Ref::Symbolic(dst_ref.to_string()))?;
            debug!("Set HEAD -> {}", dst_ref);
        }
        Ok(sha.to_string())
    }

    fn commit_available_locally(sha: &str) -> bool {
        Command::new("git")
            .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    /// Execute queued push operations
    pub(super) fn execute_push(&mut self) -> Result<Option<Vec<String>>> {
        if self.immutable_root.is_some() {
            bail!("Cannot push to an immutable nhash remote; use htree://<npub>/<repo> for pushes");
        }
        let local_object_format = Self::detect_local_git_object_format()?;
        self.storage.set_object_format(local_object_format)?;
        self.validate_push_publisher()?;
        let rebuild = Self::local_rebuild_requested();
        if rebuild {
            self.validate_local_rebuild_mode()?;
        }
        self.start_op(); // Start timing for conditional verbose logging
        debug!(refs_count = self.push_specs.len(), "execute_push called");
        info!("Pushing {} refs", self.push_specs.len());

        let mut push_lock = match RepoPushLock::acquire(&self.pubkey, &self.repo_name) {
            Ok(lock) => Some(lock),
            Err(err) => {
                warn!("Could not acquire local repo push lock: {}", err);
                None
            }
        };

        let mut force_refresh = false;
        if let Some(ref lock) = push_lock {
            let cached_differs_from_lock = lock.last_published_root.is_some()
                && self.nostr.has_cached_refs(&self.repo_name)
                && self.nostr.get_cached_root_hash(&self.repo_name)
                    != lock.last_published_root.as_ref();
            if lock.waited || cached_differs_from_lock {
                if self.nostr.has_cached_refs(&self.repo_name) {
                    self.nostr.clear_cached_remote_state(&self.repo_name);
                }
                force_refresh = true;
            }
        }

        let specs: Vec<_> = std::mem::take(&mut self.push_specs);
        let mut allow_local_daemon = true;

        for attempt in 0..=MAX_CONCURRENT_PUSH_RETRIES {
            if attempt > 0 {
                eprintln!(
                    "  Remote repository updated concurrently; reloading and retrying push ({}/{})...",
                    attempt, MAX_CONCURRENT_PUSH_RETRIES
                );
                self.storage.clear()?;
                self.storage.set_object_format(local_object_format)?;
                self.remote_refs.clear();
                self.nostr.clear_cached_remote_state(&self.repo_name);
                force_refresh = true;
                // On retry after a relay CAS conflict, query relays directly unless
                // local-daemon-only mode is enabled so a stale daemon cache cannot
                // hide the newly observed remote root.
                allow_local_daemon = self.nostr.local_daemon_only();
                let mut jitter_bytes = [0u8; 1];
                nostr_sdk::nostr::secp256k1::rand::RngCore::fill_bytes(
                    &mut nostr_sdk::nostr::secp256k1::rand::rngs::OsRng,
                    &mut jitter_bytes,
                );
                let backoff_ms = (50 * (attempt as u64)).min(400) + u64::from(jitter_bytes[0]);
                std::thread::sleep(Duration::from_millis(backoff_ms));
            }

            match self.execute_push_attempt(
                &specs,
                local_object_format,
                rebuild,
                force_refresh,
                allow_local_daemon,
            )? {
                PushAttemptOutcome::Finished {
                    results,
                    published,
                    pushed_refs,
                    pre_push_remote_refs,
                } => {
                    if let Some(published) = published {
                        let published_root_hex = hex::encode(published.root_cid.hash);
                        if let Some(ref mut lock) = push_lock {
                            lock.record_published_root(&published_root_hex);
                        }
                        if self.nostr.can_sign() && !pushed_refs.is_empty() {
                            self.detect_and_mark_merged_prs_with_base(
                                &pushed_refs,
                                &pre_push_remote_refs,
                            );
                        }
                        if let Ok(final_refs) = self.storage.list_refs() {
                            self.remote_refs.clear();
                            for (name, value) in &final_refs {
                                if name.starts_with("refs/") && !value.starts_with("ref: ") {
                                    self.remote_refs.insert(name.clone(), value.clone());
                                }
                            }
                            self.nostr.record_published_remote_state(
                                &self.repo_name,
                                final_refs,
                                published_root_hex,
                                published.root_cid.key,
                                Some(published.created_at),
                            );
                        }
                    } else if self.nostr.can_sign() && !pushed_refs.is_empty() {
                        self.detect_and_mark_merged_prs_with_base(
                            &pushed_refs,
                            &pre_push_remote_refs,
                        );
                    }
                    return Ok(Some(results));
                }
                PushAttemptOutcome::ConcurrentUpdate(err) => {
                    if attempt == MAX_CONCURRENT_PUSH_RETRIES {
                        let mut results = specs
                            .iter()
                            .map(|spec| push_error_status(&spec.dst, &err))
                            .collect::<Vec<_>>();
                        results.push(String::new());
                        return Ok(Some(results));
                    }
                }
            }
        }

        unreachable!("push attempt loop returns on terminal outcome")
    }

    fn execute_push_attempt(
        &mut self,
        specs: &[PushSpec],
        local_object_format: crate::git::object::ObjectFormat,
        rebuild: bool,
        force_refresh: bool,
        allow_local_daemon: bool,
    ) -> Result<PushAttemptOutcome> {
        // First, load existing refs from remote to preserve other branches.
        // An earlier quiet ref advertisement is not evidence that a remote is absent.
        // Reobserve before writing so later roots and read failures cannot be skipped.
        let has_force_push = specs.iter().any(|s| s.force);
        debug!(
            force = has_force_push,
            force_refresh, "About to call load_existing_remote_refs"
        );

        let loaded = if rebuild {
            self.load_existing_remote_refs(force_refresh, allow_local_daemon)
                .context("local rebuild requires readable existing remote state")
        } else {
            self.load_existing_remote_refs_with_missing_root_repair(
                force_refresh,
                allow_local_daemon,
            )
        };
        let mut loaded_root_hash: Option<String> = None;
        let expected_base: Option<ExpectedBaseRoot> = if rebuild {
            loaded_root_hash = loaded?;
            Some(ExpectedBaseRoot {
                root_hash: loaded_root_hash.clone(),
                event_created_at: self.nostr.get_cached_root_created_at(&self.repo_name),
            })
        } else {
            match loaded {
                Ok(root_hash) => {
                    loaded_root_hash = root_hash.clone();
                    Some(ExpectedBaseRoot {
                        root_hash,
                        event_created_at: self.nostr.get_cached_root_created_at(&self.repo_name),
                    })
                }
                Err(e) => {
                    let err_str = e.to_string();
                    let is_likely_new_repo =
                        err_str.contains("No root hash") || Self::is_repo_unobserved_error(&e);

                    if is_visibility_access_error(&e) {
                        return Err(e).context("refusing to push over a restricted repository");
                    }
                    if has_force_push && e.is::<crate::nostr_client::RootObservationIncomplete>() {
                        return Err(e)
                            .context("refusing to force push with unknown repository visibility");
                    }
                    if has_force_push {
                        eprintln!("  Warning: Could not load existing remote state: {}", e);
                        eprintln!("  Proceeding with force push (may overwrite other branches)");
                        None
                    } else if is_likely_new_repo {
                        debug!("Error loading remote state (likely new repo): {}", e);
                        info!(
                            "Could not load existing remote state: {} (likely new repo)",
                            e
                        );
                        Some(ExpectedBaseRoot {
                            root_hash: None,
                            event_created_at: None,
                        })
                    } else if Self::is_missing_root_download_error(&err_str) {
                        eprintln!(
                            "  Warning: Published htree root is missing; rebuilding it from this checkout."
                        );
                        None
                    } else {
                        eprintln!("  Rejected: Could not load existing htree remote state.");
                        eprintln!("  {}", err_str);
                        eprintln!(
                            "  Use 'git push --force' only if this local checkout should repair/replace the published htree root."
                        );

                        let mut results = specs
                            .iter()
                            .map(|spec| {
                                format!(
                                    "error {} remote-state-unreadable (use --force to repair htree root)",
                                    spec.dst
                                )
                            })
                            .collect::<Vec<_>>();
                        results.push(String::new());
                        return Ok(PushAttemptOutcome::Finished {
                            results,
                            published: None,
                            pushed_refs: Vec::new(),
                            pre_push_remote_refs: HashMap::new(),
                        });
                    }
                }
            }
        };

        if let Some(remote_format) = self.nostr.get_cached_object_format(&self.repo_name) {
            if remote_format != local_object_format && !has_force_push {
                bail!(
                    "Cannot push {} repository to existing {} remote (use a separate repository name or --force to replace)",
                    local_object_format,
                    remote_format
                );
            }
        }

        let mut results = Vec::new();
        let mut pushed_refs: Vec<(String, String)> = Vec::new();
        let pre_push_remote_refs = self.remote_refs.clone();
        let initial_head_tip = self
            .storage
            .default_branch()?
            .and_then(|branch| self.remote_refs.get(&branch).cloned())
            .or_else(|| {
                self.storage
                    .read_ref("HEAD")
                    .ok()
                    .flatten()
                    .and_then(|r| match r {
                        Ref::Direct(oid) => Some(oid.to_hex()),
                        Ref::Symbolic(_) => None,
                    })
            });

        // Resolve all non-empty push sources up front before mutating storage refs.
        let mut resolved_specs: Vec<(&PushSpec, String)> = Vec::with_capacity(specs.len());
        for spec in specs {
            debug!(
                "Pushing {} -> {} (force={})",
                spec.src, spec.dst, spec.force
            );
            let sha = if spec.src.is_empty() {
                String::new()
            } else {
                self.resolve_ref(&spec.src)?
            };
            resolved_specs.push((spec, sha));
        }

        struct PendingRefUpdate {
            dst: String,
            sha: String,
            force: bool,
            remote_tip: Option<String>,
        }
        let mut updates: Vec<PendingRefUpdate> = Vec::new();
        let mut pending_deletes: Vec<(String, bool)> = Vec::new();

        // Process deletions first so deleting `refs/heads/foo` and creating
        // `refs/heads/foo/bar` in the same push does not trigger a false conflict.
        for (spec, sha) in &resolved_specs {
            if !sha.is_empty() {
                continue;
            }
            let existed_remotely = self.remote_refs.contains_key(&spec.dst);
            match self.storage.delete_ref(&spec.dst) {
                Ok(removed) => {
                    if self.storage.default_branch()?.as_deref() == Some(spec.dst.as_str()) {
                        let _ = self.storage.delete_ref("HEAD");
                    }
                    self.nostr.delete_ref(&self.repo_name, &spec.dst)?;
                    self.remote_refs.remove(&spec.dst);
                    pending_deletes.push((spec.dst.clone(), existed_remotely || removed));
                }
                Err(e) => results.push(push_error_status(&spec.dst, &e)),
            }
        }

        // All existing (non-deleted) remote refs remain in `self.storage`, so any
        // ref skipped as up-to-date or rejected (non-ff / conflict) is preserved.
        let mut active_refs = self.storage.list_refs()?;
        let mut planned_update_targets: HashMap<String, String> = HashMap::new();

        for (spec, sha) in resolved_specs {
            if sha.is_empty() {
                continue;
            }

            if let Some(prev_sha) = planned_update_targets.get(&spec.dst) {
                if prev_sha == &sha {
                    results.push(format!("ok {}", spec.dst));
                } else {
                    results.push(format!(
                        "error {} duplicate-refspec (conflicting targets for {})",
                        spec.dst, spec.dst
                    ));
                }
                continue;
            }

            if let Some(conflicting) = ref_path_conflict(&active_refs, &spec.dst) {
                results.push(format!(
                    "error {} ref-conflict (conflicts with {})",
                    spec.dst, conflicting
                ));
                eprintln!(
                    "  Rejected: {} conflicts with existing ref {}.",
                    spec.dst, conflicting
                );
                continue;
            }

            if !spec.force {
                if let Some(remote_sha) = self.remote_refs.get(&spec.dst) {
                    match self.check_ancestor(remote_sha, &sha) {
                        AncestorCheck::Ancestor => {}
                        AncestorCheck::NotAncestor => {
                            results.push(format!(
                                "error {} non-fast-forward (use --force to override)",
                                spec.dst
                            ));
                            eprintln!(
                                "  Rejected: {} has commits you don't have. Pull first or use --force.",
                                spec.dst
                            );
                            eprintln!("  remote: {}", remote_sha);
                            eprintln!("  local : {}", sha);
                            continue;
                        }
                        AncestorCheck::Unknown(reason) => {
                            results.push(format!(
                                "error {} fast-forward-check-failed (use --force to override)",
                                spec.dst
                            ));
                            eprintln!("  Rejected: {} fast-forward check failed.", spec.dst);
                            eprintln!("  Could not verify ancestry between:");
                            eprintln!("    remote: {}", remote_sha);
                            eprintln!("    local : {}", sha);
                            eprintln!("  merge-base error: {}", reason);
                            continue;
                        }
                    }
                }
            }

            let remote_tip = self.remote_refs.get(&spec.dst).cloned();
            if !spec.force
                && !self.config.blossom.force_upload
                && remote_tip.as_deref() == Some(sha.as_str())
            {
                debug!(
                    "Skipping push for {} because remote tip already equals {}",
                    spec.dst, sha
                );
                results.push(format!("ok {}", spec.dst));
                pushed_refs.push((spec.dst.clone(), sha));
                continue;
            }

            active_refs.insert(spec.dst.clone(), sha.clone());
            planned_update_targets.insert(spec.dst.clone(), sha.clone());
            updates.push(PendingRefUpdate {
                dst: spec.dst.clone(),
                sha,
                force: spec.force,
                remote_tip,
            });
        }

        // Preserve objects for untouched, skipped (up-to-date), and rejected refs
        // whenever we are not reusing the cached remote root directly.
        let any_force = updates.iter().any(|u| u.force);
        let can_merge_cached_base = !any_force
            && !self.config.blossom.force_upload
            && self.nostr.get_cached_root_hash(&self.repo_name).is_some();
        let mut preserve_remote_packs_from_base = false;
        if !updates.is_empty() && !rebuild && !can_merge_cached_base {
            let updated_dsts: HashSet<&str> = updates.iter().map(|u| u.dst.as_str()).collect();
            let deleted_dsts: HashSet<&str> = pending_deletes
                .iter()
                .map(|(dst, _)| dst.as_str())
                .collect();
            let preserved_refs: Vec<(String, String)> = pre_push_remote_refs
                .iter()
                .filter(|(ref_name, _)| {
                    !updated_dsts.contains(ref_name.as_str())
                        && !deleted_dsts.contains(ref_name.as_str())
                })
                .map(|(ref_name, sha)| (ref_name.clone(), sha.clone()))
                .collect();
            if !preserved_refs.is_empty() {
                let mut update_shas: Vec<String> = updates.iter().map(|u| u.sha.clone()).collect();
                update_shas.sort();
                update_shas.dedup();
                let preserved_from_local = self.load_preserved_remote_objects(
                    &preserved_refs,
                    &update_shas,
                    loaded_root_hash.as_deref(),
                )?;
                if !preserved_from_local
                    && !self.config.blossom.force_upload
                    && self.nostr.get_cached_root_hash(&self.repo_name).is_some()
                    && self.cached_remote_root_pack_checkpoint_available()
                {
                    preserve_remote_packs_from_base = true;
                }
            }
        }

        let mut published = None;

        if updates.len() == 1 {
            let u = updates.pop().unwrap();
            match self.push_objects_inner(
                &u.sha,
                &u.dst,
                u.force,
                u.remote_tip.as_deref(),
                initial_head_tip.as_deref(),
                expected_base.as_ref(),
                preserve_remote_packs_from_base,
            ) {
                Ok(info) => {
                    published = info;
                    results.push(format!("ok {}", u.dst));
                    pushed_refs.push((u.dst, u.sha));
                    for (dst, _) in pending_deletes {
                        results.push(format!("ok {}", dst));
                    }
                }
                Err(e) if e.downcast_ref::<ConcurrentRemoteUpdate>().is_some() => {
                    return Ok(PushAttemptOutcome::ConcurrentUpdate(e));
                }
                Err(e) => {
                    results.push(push_error_status(&u.dst, &e));
                    for (dst, _) in pending_deletes {
                        results.push(push_error_status(&dst, &e));
                    }
                }
            }
        } else if !updates.is_empty() {
            // Batch multi-ref pushes (`git push --all` / `--tags`) into a single
            // tree build, Blossom diff upload, and Nostr publication.
            let batch_args: Vec<(&str, &str, bool)> = updates
                .iter()
                .map(|u| (u.sha.as_str(), u.dst.as_str(), u.force))
                .collect();
            match self.push_ref_updates_batch(
                &batch_args,
                initial_head_tip.as_deref(),
                expected_base.as_ref(),
                preserve_remote_packs_from_base,
            ) {
                Ok(info) => {
                    published = Some(info);
                    for u in updates {
                        results.push(format!("ok {}", u.dst));
                        pushed_refs.push((u.dst, u.sha));
                    }
                    for (dst, _) in pending_deletes {
                        results.push(format!("ok {}", dst));
                    }
                }
                Err(e) if e.downcast_ref::<ConcurrentRemoteUpdate>().is_some() => {
                    return Ok(PushAttemptOutcome::ConcurrentUpdate(e));
                }
                Err(e) => {
                    for u in updates {
                        results.push(push_error_status(&u.dst, &e));
                    }
                    for (dst, _) in pending_deletes {
                        results.push(push_error_status(&dst, &e));
                    }
                }
            }
        } else if !pending_deletes.is_empty() {
            let any_existed = pending_deletes.iter().any(|(_, existed)| *existed);
            if !any_existed {
                for (dst, _) in pending_deletes {
                    results.push(format!("ok {}", dst));
                }
            } else {
                match self
                    .publish_ref_deletions(initial_head_tip.as_deref(), expected_base.as_ref())
                {
                    Ok(info) => {
                        published = Some(info);
                        for (dst, _) in pending_deletes {
                            results.push(format!("ok {}", dst));
                        }
                    }
                    Err(e) if e.downcast_ref::<ConcurrentRemoteUpdate>().is_some() => {
                        return Ok(PushAttemptOutcome::ConcurrentUpdate(e));
                    }
                    Err(e) => {
                        for (dst, _) in pending_deletes {
                            results.push(push_error_status(&dst, &e));
                        }
                    }
                }
            }
        }

        results.push(String::new());
        Ok(PushAttemptOutcome::Finished {
            results,
            published,
            pushed_refs,
            pre_push_remote_refs,
        })
    }

    fn publish_ref_deletions(
        &mut self,
        prev_head_tip: Option<&str>,
        expected_base: Option<&ExpectedBaseRoot>,
    ) -> Result<PublishedRootInfo> {
        self.ensure_push_signing_key()?;

        let mut head_changed = false;
        if self.head_needs_target()? {
            let remaining_refs = self.storage.list_refs()?;
            let mut branches: Vec<(String, String)> = remaining_refs
                .into_iter()
                .filter(|(name, value)| {
                    name.starts_with("refs/heads/") && !value.starts_with("ref: ")
                })
                .collect();
            branches.sort_by(|a, b| a.0.cmp(&b.0));
            let next_head = branches
                .iter()
                .find(|(name, _)| name == "refs/heads/main")
                .or_else(|| {
                    branches
                        .iter()
                        .find(|(name, _)| name == "refs/heads/master")
                })
                .or_else(|| branches.first())
                .cloned();
            if let Some((branch, tip)) = next_head {
                self.storage.write_ref("HEAD", &Ref::Symbolic(branch))?;
                head_changed = true;
                if Self::commit_available_locally(&tip) {
                    let mut needed = vec![tip.clone()];
                    if let Ok(tree_objs) = Self::worktree_object_ids(&tip) {
                        needed.extend(tree_objs);
                    }
                    let objects_with_content = self.read_git_objects_batch(&needed)?;
                    Self::write_objects_to_local_store(&self.storage, objects_with_content)?;
                }
            }
        }

        let head_sha = match self.storage.default_branch()? {
            Some(branch) => match self.storage.read_ref(&branch)? {
                Some(Ref::Direct(oid)) => Some(oid.to_hex()),
                _ => None,
            },
            None => None,
        };
        let has_remaining_refs = self.storage.list_refs()?.keys().any(|name| name != "HEAD");

        let delta_base = if head_changed {
            None
        } else {
            prev_head_tip.filter(|tip| Self::commit_available_locally(tip))
        };
        let root_cid = match self
            .build_tree_with_cached_remote_root("Publishing ref deletions", delta_base)?
        {
            Some(cid) => cid,
            None if !has_remaining_refs => {
                self.build_tree_with_progress("Building empty repo tree")?
            }
            None => {
                bail!(
                    "cannot publish ref deletion without cached remote root; existing remote objects would be lost"
                );
            }
        };

        self.publish_built_root(root_cid, head_sha.as_deref().unwrap_or(""), expected_base)
    }

    /// Load existing refs from remote into `self.remote_refs` and `self.storage`.
    /// Every existing ref (including refs targeted by `push_specs`) is imported so
    /// untouched, skipped (up-to-date), or rejected refs are never dropped.
    fn load_existing_remote_refs(
        &mut self,
        force_refresh: bool,
        allow_local_daemon: bool,
    ) -> Result<Option<String>> {
        let data_dir = get_hashtree_data_dir();
        self.detail(&format!(
            "  Loading existing remote state... (data_dir: {:?})",
            data_dir
        ));

        let (refs, root_hash, _encryption_key) = if force_refresh {
            self.nostr
                .fetch_refs_with_root_fresh(&self.repo_name, allow_local_daemon)?
        } else {
            self.nostr.fetch_refs_with_root(&self.repo_name)?
        };
        if Self::local_rebuild_requested() {
            Self::require_local_rebuild_refs(&refs)?;
        }

        if refs.is_empty() {
            self.detail("  No existing refs found (new repository)");
            return Ok(root_hash);
        }

        self.detail(&format!("  Found {} existing refs", refs.len()));
        self.remote_refs.clear();
        for (ref_name, ref_value) in &refs {
            if ref_name.starts_with("refs/") && !ref_value.starts_with("ref: ") {
                self.remote_refs.insert(ref_name.clone(), ref_value.clone());
            }
        }

        for (ref_name, ref_value) in &refs {
            self.storage.import_ref(ref_name, ref_value)?;
            debug!(
                "Imported existing ref: {} -> {}",
                ref_name,
                &ref_value[..12.min(ref_value.len())]
            );
        }

        self.detail("  Remote state loaded");
        Ok(root_hash)
    }

    fn load_preserved_remote_objects(
        &self,
        preserved_refs: &[(String, String)],
        update_shas: &[String],
        root_hash: Option<&str>,
    ) -> Result<bool> {
        if preserved_refs.is_empty() {
            self.detail("  No untouched direct refs to preserve");
            return Ok(true);
        }

        if self
            .import_preserved_remote_objects_from_local_git_excluding(preserved_refs, update_shas)?
        {
            self.detail("  Reused preserved remote objects from local git");
            Ok(true)
        } else if let Some(root) = root_hash {
            self.detail(
                "  Falling back to remote object import for preserved refs not available locally",
            );
            let objects = self.fetch_all_git_objects(root)?;
            self.detail(&format!("  Importing {} existing objects", objects.len()));

            for (oid, content) in objects {
                self.storage.import_compressed_object(&oid, content)?;
            }
            Ok(false)
        } else {
            bail!("No root hash found for repository - cannot preserve untouched refs");
        }
    }

    #[cfg(test)]
    pub(super) fn import_preserved_remote_objects_from_local_git(
        &self,
        preserved_refs: &[(String, String)],
    ) -> Result<bool> {
        let exclude_shas = self.resolved_push_tip_shas();
        self.import_preserved_remote_objects_from_local_git_excluding(preserved_refs, &exclude_shas)
    }

    fn import_preserved_remote_objects_from_local_git_excluding(
        &self,
        preserved_refs: &[(String, String)],
        exclude_shas: &[String],
    ) -> Result<bool> {
        let mut include_shas: Vec<String> =
            preserved_refs.iter().map(|(_, sha)| sha.clone()).collect();
        include_shas.sort();
        include_shas.dedup();

        if include_shas.is_empty() {
            return Ok(true);
        }

        let existing = self.git_batch_check_objects(include_shas.iter().map(|sha| sha.as_str()))?;
        if existing.len() != include_shas.len() {
            let missing: Vec<String> = include_shas
                .iter()
                .filter(|sha| !existing.contains(*sha))
                .cloned()
                .collect();
            self.detail(&format!(
                "  Local git is missing {} preserved remote tip(s): {}",
                missing.len(),
                missing
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            return Ok(false);
        }

        let objects = match self.list_objects_for_shas(&include_shas, exclude_shas) {
            Ok(objects) => objects,
            Err(err) => {
                self.detail(&format!(
                    "  Could not enumerate preserved remote objects from local git: {}",
                    err
                ));
                return Ok(false);
            }
        };

        self.detail(&format!(
            "  Importing {} preserved object(s) from local git for {} untouched ref(s)",
            objects.len(),
            preserved_refs.len()
        ));

        let objects_with_content = match self.read_git_objects_batch(&objects) {
            Ok(objects_with_content) => objects_with_content,
            Err(err) => {
                self.detail(&format!(
                    "  Could not read preserved remote objects from local git: {}",
                    err
                ));
                return Ok(false);
            }
        };

        for (obj_type, content) in objects_with_content {
            self.storage.write_raw_object(obj_type, &content)?;
        }

        Ok(true)
    }

    #[cfg(test)]
    pub(super) fn resolved_push_tip_shas(&self) -> Vec<String> {
        let mut shas = Vec::new();
        for spec in &self.push_specs {
            if spec.src.is_empty() {
                continue;
            }
            if let Ok(sha) = self.resolve_ref(&spec.src) {
                shas.push(sha);
            }
        }
        shas.sort();
        shas.dedup();
        shas
    }

    /// Resolve a ref to its sha
    pub(super) fn resolve_ref(&self, refspec: &str) -> Result<String> {
        let output = Self::git_command_for_push()
            .args(["rev-parse", refspec])
            .output()?;

        if !output.status.success() {
            bail!("Failed to resolve ref: {}", refspec);
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn resolve_tree_sha(sha: &str) -> Result<String> {
        let treeish = format!("{sha}^{{tree}}");
        let output = Command::new("git")
            .args(["rev-parse", "--verify", &treeish])
            .output()
            .context("run git rev-parse for base tree")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "Failed to resolve tree for {}{}",
                sha,
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        let tree_sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !Self::is_hex_object_id(&tree_sha) {
            bail!("Resolved invalid tree id for {}", sha);
        }
        Ok(tree_sha)
    }

    /// Check if ancestor_sha is an ancestor of descendant_sha
    pub(super) fn check_ancestor(&self, ancestor_sha: &str, descendant_sha: &str) -> AncestorCheck {
        let output = Self::git_command_for_push()
            .args(["merge-base", "--is-ancestor", ancestor_sha, descendant_sha])
            .output();

        match output {
            Ok(o) => Self::classify_merge_base_result(o.status.code(), &o.stderr),
            Err(e) => AncestorCheck::Unknown(format!("failed to run git merge-base: {}", e)),
        }
    }

    pub(super) fn classify_merge_base_result(
        status_code: Option<i32>,
        stderr: &[u8],
    ) -> AncestorCheck {
        match status_code {
            Some(0) => AncestorCheck::Ancestor,
            Some(1) => AncestorCheck::NotAncestor,
            Some(code) => {
                let stderr = String::from_utf8_lossy(stderr).trim().to_string();
                if stderr.is_empty() {
                    AncestorCheck::Unknown(format!("git merge-base exited with exit code {}", code))
                } else {
                    AncestorCheck::Unknown(format!(
                        "git merge-base exited with exit code {}: {}",
                        code, stderr
                    ))
                }
            }
            None => {
                let stderr = String::from_utf8_lossy(stderr).trim().to_string();
                if stderr.is_empty() {
                    AncestorCheck::Unknown(
                        "git merge-base terminated with no exit code".to_string(),
                    )
                } else {
                    AncestorCheck::Unknown(format!(
                        "git merge-base terminated with no exit code: {}",
                        stderr
                    ))
                }
            }
        }
    }

    pub(super) fn has_external_nostr_repo_management(&self) -> bool {
        if let Ok(output) = Command::new("git")
            .args(["config", "--get", "nostr.repo"])
            .output()
        {
            if output.status.success() {
                let value = String::from_utf8_lossy(&output.stdout);
                if nostr_coordinate_matches_self_repo(&value, &self.pubkey, &self.repo_name) {
                    return true;
                }
            }
        }

        if let Ok(output) = Command::new("git")
            .args(["config", "--get-regexp", r"^remote\..*\.(url|pushurl)$"])
            .output()
        {
            if output.status.success() {
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    let Some(split_at) = line.find(char::is_whitespace) else {
                        continue;
                    };
                    let url = line[split_at..].trim();
                    if remote_url_matches_self_nostr_or_grasp(url, &self.pubkey, &self.repo_name) {
                        return true;
                    }
                }
            }
        }

        false
    }

    fn allow_publisher_mismatch() -> bool {
        if let Ok(raw) = std::env::var("HTREE_ALLOW_PUBLISHER_MISMATCH") {
            let trimmed = raw.trim().to_ascii_lowercase();
            if matches!(trimmed.as_str(), "1" | "true" | "yes" | "on") {
                return true;
            }
            if matches!(trimmed.as_str(), "0" | "false" | "no" | "off") {
                return false;
            }
        }
        Command::new("git")
            .args(["config", "--bool", "--get", "htree.allowPublisherMismatch"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .is_some_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "true")
    }

    fn validate_push_publisher(&self) -> Result<()> {
        let configured = super::repo_metadata::read_git_config_publisher()?;
        if !self.using_self_identifier || Self::allow_publisher_mismatch() {
            return Ok(());
        }
        let Some(expected_hex) = configured else {
            return Ok(());
        };
        if expected_hex == self.pubkey {
            return Ok(());
        }
        let expected_npub = PublicKey::from_hex(&expected_hex)
            .ok()
            .and_then(|pk| pk.to_bech32().ok())
            .unwrap_or_else(|| expected_hex.clone());
        let self_npub = PublicKey::from_hex(&self.pubkey)
            .ok()
            .and_then(|pk| pk.to_bech32().ok())
            .unwrap_or_else(|| self.pubkey.clone());
        bail!(
            "Refusing push to htree://self/{}: local `git config htree.publisher` is set to {}, while 'self' resolves to {}. Use htree://{}/{} or htree://project/{}, or set `git config htree.allowPublisherMismatch true` to push under 'self'.",
            self.repo_name,
            expected_npub,
            self_npub,
            expected_npub,
            self.repo_name,
            self.repo_name,
        );
    }

    fn repo_announcement_options_for_public_push(
        &self,
        sha: &str,
    ) -> Option<RepoAnnouncementOptions> {
        if self.is_private || self.url_secret.is_some() {
            return None;
        }

        let announce_mode = resolve_announce_mode();
        match announce_mode {
            AnnounceMode::Disabled => {
                debug!(
                    "Skipping NIP-34 repo announcement for '{}': disabled by htree.announce",
                    self.repo_name
                );
                return None;
            }
            AnnounceMode::Auto if self.has_external_nostr_repo_management() => {
                info!(
                    "Skipping NIP-34 repo announcement for '{}': repository has a matching nostr:// or grasp:// remote (set git config htree.announce true to merge)",
                    self.repo_name
                );
                return None;
            }
            AnnounceMode::Auto | AnnounceMode::Enabled => {}
        }

        let has_valid_sha = Self::is_hex_object_id(sha);
        let local_root_commit = if has_valid_sha {
            match self.git_root_commit_for_tip(sha) {
                Ok(root_commit) => root_commit,
                Err(err) => {
                    warn!("Could not determine root commit for NIP-34 euc: {}", err);
                    None
                }
            }
        } else {
            None
        };

        let fork_source = self.infer_htree_fork_source_repo();
        let source_euc = fork_source.as_ref().and_then(|source| {
            match self
                .nostr
                .fetch_repo_announcement_euc(&source.pubkey_hex, &source.repo_name)
            {
                Ok(euc) => euc,
                Err(err) => {
                    debug!(
                        "Could not fetch source NIP-34 euc for {}: {}",
                        source.canonical_url, err
                    );
                    None
                }
            }
        });

        let earliest_unique_commit = source_euc.or(local_root_commit);
        let (personal_fork, forked_from) = match fork_source {
            Some(source) => (true, Some(source.canonical_url)),
            None => (false, None),
        };
        let metadata = if has_valid_sha {
            super::repo_metadata::extract_repo_metadata_for_commit(sha)
        } else {
            Default::default()
        };

        Some(RepoAnnouncementOptions {
            name: None,
            earliest_unique_commit,
            personal_fork,
            forked_from,
            description: metadata.description,
            topics: metadata.topics,
            image: metadata.image,
            homepage: metadata.homepage,
            inferred_description: metadata.inferred_description,
            inferred_topics: metadata.inferred_topics,
            inferred_homepage: metadata.inferred_homepage,
            extra_web_urls: Vec::new(),
            maintainers: Vec::new(),
            extra_clone_urls: Vec::new(),
            extra_relays: Vec::new(),
            extra_tags: Vec::new(),
            content: String::new(),
            merge_external_announcement: announce_mode == AnnounceMode::Enabled,
        })
    }

    fn git_root_commit_for_tip(&self, sha: &str) -> Result<Option<String>> {
        let output = Command::new("git")
            .args(["rev-list", "--max-parents=0", "--reverse", sha])
            .output()
            .context("run git rev-list for NIP-34 euc")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git rev-list failed{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .find(|line| Self::is_hex_object_id(line))
            .map(ToString::to_string))
    }

    fn infer_htree_fork_source_repo(&self) -> Option<ForkSourceRepo> {
        let output = Command::new("git")
            .args(["config", "--get-regexp", r"^remote\..*\.url$"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }

        let mut candidates = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some(split_at) = line.find(char::is_whitespace) else {
                continue;
            };
            let key = &line[..split_at];
            let url = line[split_at..].trim();
            let remote_name = key
                .strip_prefix("remote.")
                .and_then(|value| value.strip_suffix(".url"))
                .unwrap_or_default();
            let Some((identifier, repo_name)) = Self::parse_htree_remote_url(url) else {
                continue;
            };
            let Ok((source_pubkey_hex, _)) = resolve_identity(&identifier) else {
                continue;
            };
            if source_pubkey_hex.eq_ignore_ascii_case(&self.pubkey) {
                continue;
            }

            let source_npub = Self::pubkey_hex_to_npub(&source_pubkey_hex)
                .unwrap_or_else(|| source_pubkey_hex.clone());
            let canonical_url = format!("htree://{}/{}", source_npub, repo_name);
            let priority = match remote_name {
                "origin" => 0,
                "upstream" => 1,
                _ => 2,
            };

            candidates.push((
                priority,
                canonical_url.clone(),
                ForkSourceRepo {
                    pubkey_hex: source_pubkey_hex,
                    repo_name,
                    canonical_url,
                },
            ));
        }

        candidates.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        candidates.into_iter().map(|(_, _, source)| source).next()
    }

    fn parse_htree_remote_url(url: &str) -> Option<(String, String)> {
        let raw = url.strip_prefix("htree://")?;
        let path = raw.split('#').next().unwrap_or(raw);
        let (identifier, repo_name) = path.split_once('/')?;
        if identifier.is_empty() || repo_name.is_empty() {
            return None;
        }
        Some((identifier.to_string(), repo_name.to_string()))
    }

    fn pubkey_hex_to_npub(pubkey_hex: &str) -> Option<String> {
        PublicKey::from_hex(pubkey_hex)
            .ok()
            .and_then(|pubkey| pubkey.to_bech32().ok())
    }

    fn ensure_push_signing_key(&self) -> Result<()> {
        if !self.nostr.can_sign() {
            bail!(
                "Cannot push: no secret key for {}. You can only push to your own repos.",
                self.nostr.npub()
            );
        }
        Ok(())
    }

    /// Push all objects reachable from sha
    #[cfg(test)]
    pub(super) fn push_objects(
        &mut self,
        sha: &str,
        dst_ref: &str,
        force_push: bool,
        remote_tip_sha: Option<&str>,
    ) -> Result<()> {
        let initial_head_tip = self
            .storage
            .default_branch()?
            .and_then(|branch| self.remote_refs.get(&branch).cloned());
        self.push_objects_inner(
            sha,
            dst_ref,
            force_push,
            remote_tip_sha,
            initial_head_tip.as_deref(),
            None,
            false,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn push_objects_inner(
        &mut self,
        sha: &str,
        dst_ref: &str,
        force_push: bool,
        remote_tip_sha: Option<&str>,
        initial_head_tip: Option<&str>,
        expected_base: Option<&ExpectedBaseRoot>,
        preserve_remote_packs_from_base: bool,
    ) -> Result<Option<PublishedRootInfo>> {
        if !force_push && !self.config.blossom.force_upload && remote_tip_sha == Some(sha) {
            debug!(
                "Skipping push for {} because remote tip already equals {}",
                dst_ref, sha
            );
            return Ok(None);
        }

        let rebuild = Self::local_rebuild_requested();
        // Ordinary listing must succeed before touching refs: a later push in
        // the same batch must not publish a ref whose enumeration failed.
        let (delta_base, objects) = if rebuild {
            (None, Vec::new())
        } else {
            eprintln!("  Listing objects...");
            let delta_base = self.delta_base_for_push(sha, force_push, remote_tip_sha);
            let objects = self.list_objects_for_push(sha, delta_base.as_deref())?;
            if let Some(base) = delta_base.as_deref() {
                eprintln!(
                    "  Listed {} object(s) (delta from {})",
                    objects.len(),
                    &base[..12.min(base.len())]
                );
            } else {
                eprintln!("  Listed {} object(s)", objects.len());
            }
            info!("Pushing {} objects for {}", objects.len(), sha);
            (delta_base, objects)
        };
        let oid = crate::git::object::ObjectId::from_hex(sha)
            .ok_or_else(|| anyhow::anyhow!("Invalid object id: {}", sha))?;
        self.storage.write_ref(dst_ref, &Ref::Direct(oid))?;

        let merge_with_cached_base = ((!force_push && !self.config.blossom.force_upload)
            || preserve_remote_packs_from_base)
            && self.nostr.get_cached_root_hash(&self.repo_name).is_some();
        let worktree_base = initial_head_tip.filter(|tip| Self::commit_available_locally(tip));
        let worktree_sha = if rebuild {
            sha.to_string()
        } else {
            self.update_head_for_push(dst_ref, sha, merge_with_cached_base)?
        };

        let mut root_cid = if rebuild {
            self.ensure_push_signing_key()?;
            self.build_local_rebuild()?
        } else {
            let base_has_pack_checkpoint =
                merge_with_cached_base && self.cached_remote_root_pack_checkpoint_available();
            let rebuild_checkpoint_from_first_bucket =
                delta_base.is_some() && !base_has_pack_checkpoint;
            let is_new_ref_delta =
                remote_tip_sha.is_none() && delta_base.is_some() && base_has_pack_checkpoint;
            let checkpoint_result = if is_new_ref_delta {
                let base = delta_base.as_deref().expect("checked is_some");
                self.prepare_git_pack_checkpoint_for_delta_revs(
                    &[sha.to_string()],
                    &[base.to_string()],
                    &objects,
                )
            } else {
                self.prepare_git_pack_checkpoint_with_listed(
                    sha,
                    &objects,
                    delta_base.as_deref(),
                    rebuild_checkpoint_from_first_bucket,
                )
            };
            let mut checkpoint_covered = match checkpoint_result {
                Ok(Some(covered)) => covered,
                Ok(None) => HashSet::new(),
                Err(err) => {
                    warn!("Git pack checkpoint skipped: {}", err);
                    if self.is_slow() {
                        eprintln!("  Warning: git pack checkpoint skipped: {}", err);
                    }
                    HashSet::new()
                }
            };
            let current_tree_trees = if base_has_pack_checkpoint {
                Some(Self::current_tree_tree_object_ids(&worktree_sha)?)
            } else {
                None
            };
            let inherited_pack_covered = if let Some(ref tree_ids) = current_tree_trees {
                self.inherited_pack_covered_imported_tree_ids_from_set(tree_ids, &objects)?
            } else {
                HashSet::new()
            };
            if !checkpoint_covered.is_empty() && !inherited_pack_covered.is_empty() {
                self.storage
                    .add_pack_covered_objects(inherited_pack_covered.clone())?;
                checkpoint_covered.extend(inherited_pack_covered.iter().cloned());
            }

            let mut objects_to_import = self.select_objects_to_import_for_push_with_trees(
                &worktree_sha,
                &objects,
                &checkpoint_covered,
                base_has_pack_checkpoint,
                current_tree_trees.as_ref(),
            )?;
            if !objects_to_import.iter().any(|oid| oid == &worktree_sha)
                && Self::commit_available_locally(&worktree_sha)
            {
                // The root takes its files from HEAD's commit. A delta push whose
                // target already exists on the remote (e.g. a lightweight tag on HEAD
                // or a pack-checkpointed commit) can list zero objects even when
                // worktree_sha == sha, so always ensure HEAD's commit object is present.
                objects_to_import.push(worktree_sha.clone());
            }
            if !merge_with_cached_base
                && worktree_sha != sha
                && Self::commit_available_locally(&worktree_sha)
            {
                // Building without a cached base root needs HEAD's tree and blobs
                // even when this push only updated a non-HEAD branch (e.g. force push).
                Self::extend_unique_objects(
                    &mut objects_to_import,
                    Self::worktree_object_ids(&worktree_sha)?,
                );
            }
            if checkpoint_covered.is_empty() && !inherited_pack_covered.is_empty() {
                self.storage
                    .set_pack_checkpoint_files(BTreeMap::new(), inherited_pack_covered)?;
            }
            if checkpoint_covered.is_empty() {
                eprintln!("  Reading objects...");
            } else {
                eprintln!(
                    "  Reading needed objects... {}/{} object(s)",
                    objects_to_import.len(),
                    objects.len()
                );
            }
            let objects_with_content = self.read_git_objects_batch(&objects_to_import)?;

            eprintln!("  Writing to local store...");
            Self::write_objects_to_local_store(&self.storage, objects_with_content)?;
            if let Err(err) = self.prepare_git_commit_graph(
                &[sha, worktree_sha.as_str()],
                merge_with_cached_base && !force_push,
            ) {
                warn!("Git commit-graph skipped: {}", err);
            }
            self.ensure_push_signing_key()?;

            if delta_base.is_some() {
                match self.build_tree_with_cached_remote_root(
                    "Merging delta with cached remote root",
                    worktree_base,
                ) {
                    Ok(Some(root_cid)) => root_cid,
                    Ok(None) => match self.build_tree_with_progress("Building repo tree") {
                        Ok(root_cid) => root_cid,
                        Err(err) => self.repair_delta_tree_build_opt(
                            sha,
                            dst_ref,
                            worktree_base,
                            "Cached remote root unavailable",
                            err.to_string(),
                        )?,
                    },
                    Err(err) => self.repair_delta_tree_build_opt(
                        sha,
                        dst_ref,
                        worktree_base,
                        "Cached-root merge incomplete",
                        err.to_string(),
                    )?,
                }
            } else if merge_with_cached_base {
                match self.build_tree_with_cached_remote_root(
                    "Merging with cached remote root",
                    worktree_base,
                ) {
                    Ok(Some(root_cid)) => root_cid,
                    Ok(None) => self.build_tree_with_progress("Building repo tree")?,
                    Err(err) => return Err(err),
                }
            } else {
                self.build_tree_with_progress("Building repo tree")?
            }
        };
        let validation_result = if merge_with_cached_base {
            let (cached_tree, _) = self.build_cached_fetch_tree()?;
            self.storage
                .validate_root_contains_direct_refs_with_tree(&cached_tree, &root_cid)
        } else {
            self.storage.validate_root_contains_direct_refs(&root_cid)
        };
        if let Err(validation_err) = validation_result {
            if rebuild {
                return Err(validation_err.into());
            }
            eprintln!(
                "  Built repo tree is missing ref object(s) ({}); rebuilding from full local import",
                validation_err
            );
            self.import_full_local_revision(sha)?;
            root_cid =
                self.build_tree_with_progress("Rebuilding repo tree after full local import")?;
            self.storage
                .validate_root_contains_direct_refs(&root_cid)
                .context("rebuilt repo tree is still missing ref objects")?;
        }
        self.publish_built_root(root_cid, sha, expected_base)
            .map(Some)
    }

    /// Push multiple updated refs in one tree build, one Blossom diff upload,
    /// and one Nostr root publication.
    fn push_ref_updates_batch(
        &mut self,
        updates: &[(&str, &str, bool)],
        initial_head_tip: Option<&str>,
        expected_base: Option<&ExpectedBaseRoot>,
        preserve_remote_packs_from_base: bool,
    ) -> Result<PublishedRootInfo> {
        let any_force = updates.iter().any(|(_, _, force)| *force);
        let can_merge_cached = !any_force
            && !self.config.blossom.force_upload
            && self.nostr.get_cached_root_hash(&self.repo_name).is_some();
        let merge_with_cached_base = (can_merge_cached || preserve_remote_packs_from_base)
            && self.nostr.get_cached_root_hash(&self.repo_name).is_some();

        let mut include_shas: Vec<String> = updates
            .iter()
            .map(|(sha, _, _)| (*sha).to_string())
            .collect();
        include_shas.sort();
        include_shas.dedup();

        let exclude_shas: Vec<String> = if can_merge_cached {
            let remote_candidates: Vec<&str> =
                self.remote_refs.values().map(String::as_str).collect();
            let mut present: Vec<String> = self
                .git_batch_check_objects(remote_candidates.into_iter())?
                .into_iter()
                .collect();
            present.sort();
            present
        } else {
            Vec::new()
        };

        eprintln!("  Listing objects...");
        let objects = self.list_objects_for_shas(&include_shas, &exclude_shas)?;
        eprintln!(
            "  Listed {} object(s) across {} ref(s)",
            objects.len(),
            updates.len()
        );

        let mut parsed_refs = Vec::with_capacity(updates.len());
        let mut head_branch: Option<(String, String)> = None;
        for &(sha, dst_ref, _) in updates {
            let oid = crate::git::object::ObjectId::from_hex(sha)
                .ok_or_else(|| anyhow::anyhow!("Invalid object id: {}", sha))?;
            parsed_refs.push((dst_ref, oid));
            if dst_ref.starts_with("refs/heads/") {
                head_branch = Some((dst_ref.to_string(), sha.to_string()));
            }
        }

        // Preserve existing remote HEAD when pushing only tags or non-HEAD updates,
        // and use the actual previous HEAD commit (if locally available) as the
        // working-tree delta base.
        let prev_head_tip = initial_head_tip.map(str::to_string).or_else(|| {
            self.storage
                .default_branch()
                .ok()
                .flatten()
                .and_then(|branch| self.remote_refs.get(&branch).cloned())
        });
        let worktree_base = prev_head_tip
            .as_deref()
            .filter(|tip| Self::commit_available_locally(tip));

        for (dst_ref, oid) in parsed_refs {
            self.storage.write_ref(dst_ref, &Ref::Direct(oid))?;
        }
        // A repository that needs a HEAD takes the pusher's checked-out
        // branch when it is pushed, otherwise the last branch of the push.
        let new_head = Self::local_current_branch()
            .and_then(|current| {
                updates
                    .iter()
                    .find(|(_, dst_ref, _)| *dst_ref == current)
                    .map(|(sha, _, _)| (current, sha.to_string()))
            })
            .or(head_branch);
        let kept_branch = if self.head_needs_target()? {
            None
        } else {
            self.storage.default_branch()?
        };
        // The working tree follows HEAD's branch: at its pushed commit when it
        // is part of this push, otherwise preserved at its current tip whenever
        // its state is available locally, in the cached base root, or imported.
        let head_tip_preserved = prev_head_tip.as_deref().is_some_and(|tip| {
            Self::commit_available_locally(tip)
                || merge_with_cached_base
                || self.storage.has_imported_object(tip)
        });
        head_branch = match kept_branch.clone() {
            Some(branch) => {
                if let Some((sha, _, _)) = updates.iter().find(|(_, d, _)| *d == branch) {
                    Some((branch, sha.to_string()))
                } else if head_tip_preserved {
                    None
                } else {
                    if let Some((ref pushed, _)) = new_head {
                        eprintln!(
                            "  Warning: HEAD's branch {} is not in this repository; {} becomes HEAD",
                            branch, pushed
                        );
                    }
                    new_head
                }
            }
            None => new_head,
        };
        if let Some((ref branch, _)) = head_branch {
            if Some(branch) != kept_branch.as_ref() {
                self.storage
                    .write_ref("HEAD", &Ref::Symbolic(branch.clone()))?;
            }
        }

        let head_in_updates = head_branch.is_some();
        let head_sha = head_branch
            .as_ref()
            .map(|(_, sha)| sha.as_str())
            .or_else(|| prev_head_tip.as_deref())
            .unwrap_or(updates[0].0);

        let head_pack_delta_base = if exclude_shas.is_empty() {
            None
        } else {
            head_branch
                .as_ref()
                .and_then(|(branch, _)| self.remote_refs.get(branch).cloned())
                .filter(|tip| Self::commit_available_locally(tip))
                .or_else(|| {
                    head_branch
                        .as_ref()
                        .and_then(|(_, sha)| self.find_existing_remote_delta_base(sha))
                })
        };

        let base_has_pack_checkpoint =
            merge_with_cached_base && self.cached_remote_root_pack_checkpoint_available();
        let mut checkpoint_covered = match self.prepare_git_pack_checkpoint_for_batch(
            head_sha,
            head_in_updates,
            head_pack_delta_base.as_deref(),
            &include_shas,
            &exclude_shas,
            &objects,
            base_has_pack_checkpoint,
        ) {
            Ok(Some(covered)) => covered,
            Ok(None) => HashSet::new(),
            Err(err) => {
                warn!("Git batch pack checkpoint skipped: {}", err);
                if self.is_slow() {
                    eprintln!("  Warning: git pack checkpoint skipped: {}", err);
                }
                HashSet::new()
            }
        };
        let current_tree_trees = if base_has_pack_checkpoint {
            Some(Self::current_tree_tree_object_ids(head_sha)?)
        } else {
            None
        };
        let inherited_pack_covered = if let Some(ref tree_ids) = current_tree_trees {
            self.inherited_pack_covered_imported_tree_ids_from_set(tree_ids, &objects)?
        } else {
            HashSet::new()
        };
        if !checkpoint_covered.is_empty() && !inherited_pack_covered.is_empty() {
            self.storage
                .add_pack_covered_objects(inherited_pack_covered.clone())?;
            checkpoint_covered.extend(inherited_pack_covered.iter().cloned());
        }

        let mut objects_to_import = self.select_objects_to_import_for_push_with_trees(
            head_sha,
            &objects,
            &checkpoint_covered,
            base_has_pack_checkpoint,
            current_tree_trees.as_ref(),
        )?;
        if !objects_to_import.iter().any(|oid| oid == head_sha)
            && Self::commit_available_locally(head_sha)
        {
            // HEAD's commit may already exist on the remote (excluded from the
            // delta list) or live on another branch; always keep it available
            // so build_tree resolves the root working tree.
            objects_to_import.push(head_sha.to_string());
        }
        if !merge_with_cached_base
            && !include_shas.iter().any(|sha| sha == head_sha)
            && Self::commit_available_locally(head_sha)
        {
            // Building without a cached base root needs HEAD's tree and blobs
            // even when this batch push only updated non-HEAD refs (e.g. force push).
            Self::extend_unique_objects(
                &mut objects_to_import,
                Self::worktree_object_ids(head_sha)?,
            );
        }
        if checkpoint_covered.is_empty() && !inherited_pack_covered.is_empty() {
            self.storage
                .set_pack_checkpoint_files(BTreeMap::new(), inherited_pack_covered)?;
        }

        if checkpoint_covered.is_empty() {
            eprintln!("  Reading objects...");
        } else {
            eprintln!(
                "  Reading needed objects... {}/{} object(s)",
                objects_to_import.len(),
                objects.len()
            );
        }
        let objects_with_content = self.read_git_objects_batch(&objects_to_import)?;
        eprintln!("  Writing to local store...");
        Self::write_objects_to_local_store(&self.storage, objects_with_content)?;
        let extra_graph_tips: Vec<&str> = include_shas
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(head_sha))
            .collect();
        if let Err(err) = self.prepare_git_commit_graph(&extra_graph_tips, can_merge_cached) {
            warn!("Git commit-graph skipped: {}", err);
        }
        self.ensure_push_signing_key()?;

        let mut root_cid = if merge_with_cached_base {
            match self.build_tree_with_cached_remote_root(
                "Merging delta with cached remote root",
                worktree_base,
            ) {
                Ok(Some(root_cid)) => root_cid,
                Ok(None) => self.build_tree_with_progress("Building repo tree")?,
                Err(err) => {
                    if can_merge_cached && Self::commit_available_locally(head_sha) {
                        self.repair_delta_tree_build_opt(
                            head_sha,
                            updates[0].1,
                            worktree_base,
                            "Cached-root merge incomplete",
                            err.to_string(),
                        )?
                    } else {
                        return Err(err);
                    }
                }
            }
        } else {
            self.build_tree_with_progress("Building repo tree")?
        };

        let validation_result = if merge_with_cached_base {
            let (cached_tree, _) = self.build_cached_fetch_tree()?;
            self.storage
                .validate_root_contains_direct_refs_with_tree(&cached_tree, &root_cid)
        } else {
            self.storage.validate_root_contains_direct_refs(&root_cid)
        };
        if let Err(validation_err) = validation_result {
            eprintln!(
                "  Built repo tree is missing ref object(s) ({}); rebuilding from full local import",
                validation_err
            );
            let mut all_tips = include_shas;
            for sha in self.storage.list_refs()?.into_values() {
                if !sha.starts_with("ref: ") && Self::commit_available_locally(&sha) {
                    all_tips.push(sha);
                }
            }
            all_tips.sort();
            all_tips.dedup();
            let all_objects = self.list_objects_for_shas(&all_tips, &[])?;
            let all_contents = self.read_git_objects_batch(&all_objects)?;
            Self::write_objects_to_local_store(&self.storage, all_contents)?;
            root_cid =
                self.build_tree_with_progress("Rebuilding repo tree after full local import")?;
            self.storage
                .validate_root_contains_direct_refs(&root_cid)
                .context("rebuilt repo tree is still missing ref objects")?;
        }

        let announcement_sha = if Self::commit_available_locally(head_sha) {
            head_sha
        } else {
            updates[0].0
        };
        self.publish_built_root(root_cid, announcement_sha, expected_base)
    }

    fn publish_built_root(
        &self,
        root_cid: hashtree_core::Cid,
        sha: &str,
        expected_base: Option<&ExpectedBaseRoot>,
    ) -> Result<PublishedRootInfo> {
        let root_hash_hex = hex::encode(root_cid.hash);
        let chk_key = root_cid.key;
        let is_link_visible = self.url_secret.is_some();
        if self.is_slow() {
            eprintln!(
                " done (encrypted: {}, link_visible: {}, private: {})",
                chk_key.is_some(),
                is_link_visible,
                self.is_private
            );
        }

        let key_to_publish = if let (Some(chk), Some(secret)) = (chk_key, self.url_secret) {
            Some(hashtree_core::mask_object_key(&chk, secret.as_ref())?)
        } else {
            chk_key.map(|k| k.as_bytes().to_vec())
        };

        let blossom_result = self.push_to_file_servers(&root_hash_hex, chk_key.as_ref());
        ensure_blossom_publish_ready(&blossom_result)?;

        let key_with_privacy = key_to_publish
            .as_ref()
            .map(|k| (k.as_slice(), is_link_visible, self.is_private));
        let repo_announcement = self.repo_announcement_options_for_public_push(sha);
        let (npub_url, relay_result, created_at) = self
            .nostr
            .publish_repo_with_announcement_checked(
                &self.repo_name,
                &root_hash_hex,
                key_with_privacy,
                repo_announcement,
                expected_base,
            )
            .map_err(|e| {
                if e.downcast_ref::<ConcurrentRemoteUpdate>().is_some() {
                    e
                } else {
                    anyhow::anyhow!("Failed to publish repo metadata to relays: {}", e)
                }
            })?;

        let full_url = if let Some(secret) = self.url_secret {
            crate::keyed_clone_url(&npub_url, secret)
        } else if self.is_private {
            format!("{npub_url}#private")
        } else {
            npub_url.clone()
        };

        eprintln!("Published to: {}", full_url);
        if !self.is_private && self.url_secret.is_none() {
            if let Ok(nhash) = hashtree_core::nhash_encode_full(&hashtree_core::NHashData {
                hash: root_cid.hash,
                decrypt_key: root_cid.key,
            }) {
                let leaf_name = self
                    .repo_name
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty());
                if let Some(name) = leaf_name {
                    eprintln!("Snapshot: htree://{nhash}/{name}");
                } else {
                    eprintln!("Snapshot: htree://{nhash}");
                }
            }
        }
        if !relay_result.connected.is_empty() {
            eprintln!("  Relays: {}", relay_result.connected.join(", "));
        } else {
            eprintln!("  Relays: none");
        }
        if !relay_result.failed.is_empty() {
            eprintln!("  Relays failed: {}", relay_result.failed.join(", "));
        }
        if !blossom_result.succeeded.is_empty() {
            eprintln!("  Blossom: {}", blossom_result.succeeded.join(", "));
        }
        if !blossom_result.failed.is_empty() {
            eprintln!("  Blossom failed: {}", blossom_result.failed.join(", "));
        }
        eprintln!("  Config: ~/.hashtree/config.toml");

        if let Some(path) = npub_url.strip_prefix("htree://") {
            let viewer_url = build_repo_viewer_url(path, self.url_secret.as_ref());
            eprintln!("View at: {}", viewer_url);
        }

        match self.storage.evict_if_needed() {
            Ok(freed) if freed > 0 => {
                info!(
                    "Evicted {} bytes from shared git blob cache after push",
                    freed
                );
            }
            Ok(_) => {}
            Err(err) => {
                warn!("Failed to evict shared git blob cache after push: {}", err);
            }
        }

        Ok(PublishedRootInfo {
            root_cid,
            created_at,
        })
    }

    fn list_objects_for_push(&self, sha: &str, delta_base: Option<&str>) -> Result<Vec<String>> {
        let exclude: Vec<String> = delta_base
            .map(|base| vec![base.to_string()])
            .unwrap_or_default();
        self.list_objects_to_push(sha, &exclude)
    }

    fn write_objects_to_local_store(
        storage: &crate::git::storage::GitStorage,
        objects_with_content: Vec<(crate::git::object::ObjectType, Vec<u8>)>,
    ) -> Result<()> {
        let total = objects_with_content.len();
        if total == 0 {
            return Ok(());
        }
        storage.write_raw_objects_batch(&objects_with_content)?;
        eprintln!("  Writing to local store: {}/{}", total, total);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn prepare_git_pack_checkpoint(
        &self,
        sha: &str,
        object_count: usize,
        delta_base: Option<&str>,
        rebuild_checkpoint_from_first_bucket: bool,
    ) -> Result<Option<HashSet<String>>> {
        self.prepare_git_pack_checkpoint_inner(
            sha,
            object_count,
            None,
            delta_base,
            rebuild_checkpoint_from_first_bucket,
        )
    }

    fn prepare_git_pack_checkpoint_with_listed(
        &self,
        sha: &str,
        listed_objects: &[String],
        delta_base: Option<&str>,
        rebuild_checkpoint_from_first_bucket: bool,
    ) -> Result<Option<HashSet<String>>> {
        self.prepare_git_pack_checkpoint_inner(
            sha,
            listed_objects.len(),
            Some(listed_objects),
            delta_base,
            rebuild_checkpoint_from_first_bucket,
        )
    }

    fn prepare_git_pack_checkpoint_inner(
        &self,
        sha: &str,
        object_count: usize,
        listed_objects: Option<&[String]>,
        delta_base: Option<&str>,
        rebuild_checkpoint_from_first_bucket: bool,
    ) -> Result<Option<HashSet<String>>> {
        self.storage
            .set_pack_checkpoint_files(BTreeMap::new(), HashSet::new())?;
        let min_objects = git_pack_checkpoint_min_objects();
        if min_objects == 0 {
            return Ok(None);
        }
        let underfull_min_objects = git_pack_checkpoint_underfull_min_objects();

        let Some(plan) = Self::plan_git_pack_checkpoint_with_listed(
            sha,
            object_count,
            listed_objects,
            delta_base,
            min_objects,
            underfull_min_objects,
            rebuild_checkpoint_from_first_bucket,
        )?
        else {
            return Ok(None);
        };

        if self.is_slow() {
            eprintln!("  Building git pack checkpoint...");
        }
        let mut pack_files = BTreeMap::new();
        for pack in &plan.packs {
            let generated =
                Self::generate_git_pack_checkpoint(&pack.tip, pack.exclude_tip.as_deref())?;
            pack_files.extend(generated);
        }
        let total_bytes: usize = pack_files.values().map(Vec::len).sum();
        let file_count = pack_files.len();
        if plan.require_byte_savings {
            let (worth_uploading, loose_bytes) =
                Self::underfull_pack_checkpoint_is_worth_uploading(
                    &plan.covered_objects,
                    total_bytes,
                )?;
            if !worth_uploading {
                if self.is_slow() {
                    eprintln!(
                        " skipped; git pack checkpoint is {} bytes versus {} bytes of loose Git content",
                        total_bytes, loose_bytes
                    );
                }
                return Ok(None);
            }
        }
        let covered_objects = plan.covered_objects;
        let returned_covered_objects = covered_objects.clone();
        self.storage
            .set_pack_checkpoint_files(pack_files, covered_objects)?;
        if self.is_slow() {
            eprintln!(" {} files, {} bytes", file_count, total_bytes);
        }
        Ok(Some(returned_covered_objects))
    }

    #[cfg(test)]
    pub(super) fn plan_git_pack_checkpoint(
        sha: &str,
        object_count: usize,
        delta_base: Option<&str>,
        interval_objects: usize,
        underfull_min_objects: usize,
        rebuild_checkpoint_from_first_bucket: bool,
    ) -> Result<Option<GitPackCheckpointPlan>> {
        Self::plan_git_pack_checkpoint_with_listed(
            sha,
            object_count,
            None,
            delta_base,
            interval_objects,
            underfull_min_objects,
            rebuild_checkpoint_from_first_bucket,
        )
    }

    fn plan_git_pack_checkpoint_with_listed(
        sha: &str,
        object_count: usize,
        listed_objects: Option<&[String]>,
        delta_base: Option<&str>,
        interval_objects: usize,
        underfull_min_objects: usize,
        rebuild_checkpoint_from_first_bucket: bool,
    ) -> Result<Option<GitPackCheckpointPlan>> {
        let total_objects = if delta_base.is_none() && !rebuild_checkpoint_from_first_bucket {
            object_count
        } else {
            Self::reachable_git_object_count(sha)?
        };
        if total_objects < interval_objects {
            if delta_base.is_none()
                && !rebuild_checkpoint_from_first_bucket
                && underfull_min_objects > 0
                && total_objects >= underfull_min_objects
            {
                let covered_objects = match listed_objects {
                    Some(objects) => objects.iter().cloned().collect(),
                    None => Self::reachable_git_object_ids(sha)?,
                };
                return Ok(Some(GitPackCheckpointPlan {
                    packs: vec![GitPackCheckpointPackPlan {
                        tip: sha.to_string(),
                        exclude_tip: None,
                    }],
                    covered_objects,
                    require_byte_savings: true,
                }));
            }
            if let Some(base) = delta_base.filter(|_| !rebuild_checkpoint_from_first_bucket) {
                return Self::underfull_delta_tail_checkpoint_plan(
                    sha,
                    base,
                    underfull_min_objects,
                );
            }
            return Ok(None);
        }

        let bucket = total_objects / interval_objects;
        let mut first_bucket = 1;
        let mut previous_tip = None;
        if let Some(base) = delta_base.filter(|_| !rebuild_checkpoint_from_first_bucket) {
            let base_objects = Self::reachable_git_object_count(base).unwrap_or(0);
            let base_bucket = base_objects / interval_objects;
            if bucket <= base_bucket {
                return Self::underfull_delta_tail_checkpoint_plan(
                    sha,
                    base,
                    underfull_min_objects,
                );
            }
            if base_bucket > 0 {
                previous_tip = Some(Self::find_git_pack_checkpoint_tip(
                    base,
                    base_bucket * interval_objects,
                )?);
            }
            first_bucket = base_bucket + 1;
        }

        let mut packs = Vec::new();
        for checkpoint_bucket in first_bucket..=bucket {
            let tip =
                Self::find_git_pack_checkpoint_tip(sha, checkpoint_bucket * interval_objects)?;
            if previous_tip.as_deref() == Some(tip.as_str()) {
                continue;
            }
            packs.push(GitPackCheckpointPackPlan {
                tip: tip.clone(),
                exclude_tip: previous_tip.clone(),
            });
            previous_tip = Some(tip);
        }

        if packs.is_empty() {
            if let Some(base) = delta_base.filter(|_| !rebuild_checkpoint_from_first_bucket) {
                return Self::underfull_delta_tail_checkpoint_plan(
                    sha,
                    base,
                    underfull_min_objects,
                );
            }
            return Ok(None);
        }

        let Some(covered_tip) = previous_tip else {
            return Ok(None);
        };
        let mut plan = GitPackCheckpointPlan {
            packs,
            covered_objects: Self::reachable_git_object_ids(&covered_tip)?,
            require_byte_savings: false,
        };
        if delta_base.is_some() && !rebuild_checkpoint_from_first_bucket {
            Self::append_underfull_delta_tail_checkpoint(
                &mut plan,
                sha,
                &covered_tip,
                underfull_min_objects,
            )?;
        }
        Ok(Some(plan))
    }

    pub(super) fn reachable_git_object_count(sha: &str) -> Result<usize> {
        let output = Command::new("git")
            .args(["rev-list", "--objects", "--no-object-names", sha])
            .output()
            .context("run git rev-list for checkpoint interval")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git rev-list failed while checking checkpoint interval{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        Ok(output
            .stdout
            .split(|&b| b == b'\n')
            .filter(|line| {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                matches!(line.len(), 40 | 64) && line.iter().all(|byte| byte.is_ascii_hexdigit())
            })
            .count())
    }

    fn reachable_git_object_ids(sha: &str) -> Result<HashSet<String>> {
        let output = Command::new("git")
            .args(["rev-list", "--objects", "--no-object-names", sha])
            .output()
            .context("run git rev-list for checkpoint interval")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git rev-list failed while checking checkpoint interval{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| Self::is_hex_object_id(line))
            .map(str::to_string)
            .collect())
    }

    fn git_object_ids_excluding(sha: &str, exclude_tip: &str) -> Result<HashSet<String>> {
        let exclude = format!("^{exclude_tip}");
        let output = Command::new("git")
            .args(["rev-list", "--objects", "--no-object-names", sha, &exclude])
            .output()
            .context("run git rev-list for delta checkpoint objects")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git rev-list failed while checking delta checkpoint objects{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| Self::is_hex_object_id(line))
            .map(str::to_string)
            .collect())
    }

    fn underfull_delta_tail_checkpoint_plan(
        sha: &str,
        exclude_tip: &str,
        underfull_min_objects: usize,
    ) -> Result<Option<GitPackCheckpointPlan>> {
        if underfull_min_objects == 0 || sha == exclude_tip {
            return Ok(None);
        }

        let covered_objects = Self::git_object_ids_excluding(sha, exclude_tip)?;
        if covered_objects.len() < underfull_min_objects {
            return Ok(None);
        }

        Ok(Some(GitPackCheckpointPlan {
            packs: vec![GitPackCheckpointPackPlan {
                tip: sha.to_string(),
                exclude_tip: Some(exclude_tip.to_string()),
            }],
            covered_objects,
            require_byte_savings: true,
        }))
    }

    fn append_underfull_delta_tail_checkpoint(
        plan: &mut GitPackCheckpointPlan,
        sha: &str,
        exclude_tip: &str,
        underfull_min_objects: usize,
    ) -> Result<()> {
        let Some(tail_plan) =
            Self::underfull_delta_tail_checkpoint_plan(sha, exclude_tip, underfull_min_objects)?
        else {
            return Ok(());
        };

        plan.packs.extend(tail_plan.packs);
        plan.covered_objects.extend(tail_plan.covered_objects);
        Ok(())
    }

    fn underfull_pack_checkpoint_is_worth_uploading(
        covered_objects: &HashSet<String>,
        pack_bytes: usize,
    ) -> Result<(bool, usize)> {
        let loose_bytes =
            Self::git_loose_object_upload_bytes_up_to(covered_objects, Some(pack_bytes))?;
        Ok((pack_bytes < loose_bytes, loose_bytes))
    }

    #[cfg(test)]
    fn git_loose_object_upload_bytes(object_ids: &HashSet<String>) -> Result<usize> {
        Self::git_loose_object_upload_bytes_up_to(object_ids, None)
    }

    fn git_loose_object_upload_bytes_up_to(
        object_ids: &HashSet<String>,
        stop_above: Option<usize>,
    ) -> Result<usize> {
        if object_ids.is_empty() {
            return Ok(0);
        }

        let mut sorted_ids: Vec<&str> = object_ids.iter().map(String::as_str).collect();
        sorted_ids.sort_unstable();

        let mut child = Command::new("git")
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn git cat-file for loose object byte accounting")?;

        let stdin = child.stdin.take().context("open git cat-file stdin")?;
        let stdout = child.stdout.take().context("open git cat-file stdout")?;
        let stop_writer = AtomicBool::new(false);

        let (total, stopped_early) = std::thread::scope(|scope| -> Result<(usize, bool)> {
            let stop_ref = &stop_writer;
            let ids_ref = &sorted_ids;
            let writer = scope.spawn(move || {
                let mut w = std::io::BufWriter::new(stdin);
                for oid in ids_ref {
                    if stop_ref.load(Ordering::Relaxed) {
                        break;
                    }
                    if w.write_all(oid.as_bytes()).is_err() || w.write_all(b"\n").is_err() {
                        break;
                    }
                }
                let _ = w.flush();
            });

            let mut reader = BufReader::new(stdout);
            let mut total = 0usize;
            let mut stopped_early = false;
            let mut header = String::new();

            for oid in &sorted_ids {
                header.clear();
                reader
                    .read_line(&mut header)
                    .context("read git cat-file object header")?;
                let trimmed = header.trim_end();
                let mut parts = trimmed.split_whitespace();
                let returned_oid = parts.next();
                let object_type = parts.next();
                let size_str = parts.next();
                let (Some(returned_oid), Some(object_type), Some(size_str)) =
                    (returned_oid, object_type, size_str)
                else {
                    stop_ref.store(true, Ordering::Relaxed);
                    bail!("git cat-file returned invalid header for {oid}: {trimmed}");
                };
                if returned_oid != *oid {
                    stop_ref.store(true, Ordering::Relaxed);
                    bail!(
                        "git cat-file returned object {} while accounting for {}",
                        returned_oid,
                        oid
                    );
                }
                if object_type == "missing" {
                    stop_ref.store(true, Ordering::Relaxed);
                    bail!("git object {oid} is missing while accounting for loose bytes");
                }

                let size: usize = size_str
                    .parse()
                    .with_context(|| format!("parse git object size for {oid}"))?;
                let mut encoder =
                    ZlibEncoder::new(ByteCountWriter::default(), Compression::default());
                write!(encoder, "{} {}\0", object_type, size)?;
                let copied = {
                    let mut content = reader.by_ref().take(size as u64);
                    std::io::copy(&mut content, &mut encoder)
                        .with_context(|| format!("compress git loose object content for {oid}"))?
                };
                if copied != size as u64 {
                    stop_ref.store(true, Ordering::Relaxed);
                    bail!(
                        "git cat-file returned {} content bytes for {oid}, expected {size}",
                        copied
                    );
                }
                let mut newline = [0u8; 1];
                reader
                    .read_exact(&mut newline)
                    .with_context(|| format!("read git object terminator for {oid}"))?;
                if newline != [b'\n'] {
                    stop_ref.store(true, Ordering::Relaxed);
                    bail!("git cat-file returned invalid object terminator for {oid}");
                }

                total = total.saturating_add(encoder.finish()?.bytes);
                if stop_above.is_some_and(|limit| total > limit) {
                    stop_ref.store(true, Ordering::Relaxed);
                    stopped_early = true;
                    break;
                }
            }

            drop(reader);
            let _ = writer.join();
            Ok((total, stopped_early))
        })?;

        if stopped_early {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(total);
        }

        let output = child
            .wait_with_output()
            .context("wait for git cat-file loose byte accounting")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git cat-file failed while accounting for loose object bytes{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        Ok(total)
    }

    fn rev_list_first_parent_commits(sha: &str) -> Result<Vec<String>> {
        let output = Command::new("git")
            .args(["rev-list", "--first-parent", "--reverse", sha])
            .output()
            .context("run git rev-list for checkpoint commits")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git rev-list failed while choosing checkpoint commit{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| Self::is_hex_object_id(line))
            .map(str::to_string)
            .collect())
    }

    fn find_git_pack_checkpoint_tip(sha: &str, target_objects: usize) -> Result<String> {
        let commits = Self::rev_list_first_parent_commits(sha)?;
        if commits.is_empty() {
            return Ok(sha.to_string());
        }

        let first_count = Self::reachable_git_object_count(&commits[0])?;
        if first_count >= target_objects {
            return Ok(commits[0].clone());
        }

        let mut lo = 0usize;
        let mut hi = commits.len() - 1;
        let mut best = 0usize;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let count = Self::reachable_git_object_count(&commits[mid])?;
            if count <= target_objects {
                best = mid;
                lo = mid.saturating_add(1);
            } else if mid == 0 {
                break;
            } else {
                hi = mid - 1;
            }
        }

        Ok(commits[best].clone())
    }

    fn git_object_directory() -> Result<PathBuf> {
        let output = Command::new("git")
            .args(["rev-parse", "--git-path", "objects"])
            .output()
            .context("run git rev-parse for object directory")?;
        if !output.status.success() {
            bail!(
                "git rev-parse --git-path objects failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let path =
            String::from_utf8(output.stdout).context("object directory path is not valid UTF-8")?;
        Ok(PathBuf::from(path.trim_end_matches(['\n', '\r'])))
    }

    /// Create a private directory for building a checkpoint pack.
    ///
    /// git pack-objects writes its pack into the object directory first and
    /// then renames it to the requested path. A rename cannot cross
    /// filesystems, so the directory goes next to the objects rather than in
    /// the system temp directory, named the way git names its own temporary
    /// object directories.
    pub(super) fn create_pack_temp_dir() -> Result<PackTempDir> {
        let objects_dir = Self::git_object_directory()?;
        for _ in 0..8 {
            let mut rand_bytes = [0u8; 16];
            nostr_sdk::nostr::secp256k1::rand::RngCore::fill_bytes(
                &mut nostr_sdk::nostr::secp256k1::rand::rngs::OsRng,
                &mut rand_bytes,
            );
            let candidate =
                objects_dir.join(format!("tmp_htree-git-pack-{}", hex::encode(rand_bytes)));
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&candidate) {
                Ok(()) => return Ok(PackTempDir(candidate)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(err).with_context(|| format!("create {}", candidate.display()));
                }
            }
        }
        bail!("failed to create unique private pack temp dir")
    }

    fn worktree_object_ids(commit_sha: &str) -> Result<Vec<String>> {
        let output = Command::new("git")
            .args([
                "rev-list",
                "--objects",
                "--no-object-names",
                &format!("{commit_sha}^{{tree}}"),
            ])
            .output()
            .context("run git rev-list for working tree objects")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git rev-list failed while listing working tree objects for {}{}",
                &commit_sha[..12.min(commit_sha.len())],
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| Self::is_hex_object_id(line))
            .map(str::to_string)
            .collect())
    }

    fn extend_unique_objects(target: &mut Vec<String>, extra: Vec<String>) {
        if extra.is_empty() {
            return;
        }
        let mut seen: HashSet<String> = target.iter().cloned().collect();
        for oid in extra {
            if seen.insert(oid.clone()) {
                target.push(oid);
            }
        }
    }

    fn build_delta_revs_pack(
        include_tips: &[String],
        exclude_tips: &[String],
        listed_objects: &[String],
        min_objects: usize,
        underfull_min_objects: usize,
        is_slow: bool,
    ) -> Result<Option<PackCheckpointBundle>> {
        if listed_objects.is_empty() || include_tips.is_empty() {
            return Ok(None);
        }
        let meets_full = listed_objects.len() >= min_objects;
        let meets_underfull =
            underfull_min_objects > 0 && listed_objects.len() >= underfull_min_objects;
        if !meets_full && !meets_underfull {
            return Ok(None);
        }

        let pack_files = Self::generate_git_pack_checkpoints_for_revs(include_tips, exclude_tips)?;
        if pack_files.is_empty() {
            return Ok(None);
        }
        let covered_objects: HashSet<String> = listed_objects.iter().cloned().collect();
        if !meets_full {
            let total_bytes: usize = pack_files.values().map(Vec::len).sum();
            let (worth_uploading, loose_bytes) =
                Self::underfull_pack_checkpoint_is_worth_uploading(&covered_objects, total_bytes)?;
            if !worth_uploading {
                if is_slow {
                    eprintln!(
                        " skipped; git pack checkpoint is {} bytes versus {} bytes of loose Git content",
                        total_bytes, loose_bytes
                    );
                }
                return Ok(None);
            }
        }
        Ok(Some((pack_files, covered_objects)))
    }

    fn prepare_git_pack_checkpoint_for_delta_revs(
        &self,
        include_tips: &[String],
        exclude_tips: &[String],
        listed_objects: &[String],
    ) -> Result<Option<HashSet<String>>> {
        self.storage
            .set_pack_checkpoint_files(BTreeMap::new(), HashSet::new())?;
        let min_objects = git_pack_checkpoint_min_objects();
        if min_objects == 0 || listed_objects.is_empty() {
            return Ok(None);
        }
        let underfull_min_objects = git_pack_checkpoint_underfull_min_objects();
        let Some((pack_files, covered_objects)) = Self::build_delta_revs_pack(
            include_tips,
            exclude_tips,
            listed_objects,
            min_objects,
            underfull_min_objects,
            self.is_slow(),
        )?
        else {
            return Ok(None);
        };
        let total_bytes: usize = pack_files.values().map(Vec::len).sum();
        let file_count = pack_files.len();
        self.storage
            .set_pack_checkpoint_files(pack_files, covered_objects.clone())?;
        if self.is_slow() {
            eprintln!(
                "  Built git pack checkpoint: {} files, {} bytes",
                file_count, total_bytes
            );
        }
        Ok(Some(covered_objects))
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_git_pack_checkpoint_for_batch(
        &self,
        head_sha: &str,
        head_in_updates: bool,
        prev_head_tip: Option<&str>,
        include_shas: &[String],
        exclude_shas: &[String],
        listed_objects: &[String],
        base_has_pack_checkpoint: bool,
    ) -> Result<Option<HashSet<String>>> {
        self.storage
            .set_pack_checkpoint_files(BTreeMap::new(), HashSet::new())?;
        let min_objects = git_pack_checkpoint_min_objects();
        if min_objects == 0 || listed_objects.is_empty() {
            return Ok(None);
        }
        let underfull_min_objects = git_pack_checkpoint_underfull_min_objects();
        let mut batch_pack_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut batch_covered_objects: HashSet<String> = HashSet::new();

        if head_in_updates && Self::commit_available_locally(head_sha) {
            let head_delta_base = if exclude_shas.is_empty() {
                None
            } else {
                prev_head_tip
            };
            let rebuild_from_first_bucket = head_delta_base.is_some() && !base_has_pack_checkpoint;
            let head_object_count = if head_delta_base.is_none() && !rebuild_from_first_bucket {
                Self::reachable_git_object_count(head_sha)?
            } else {
                listed_objects.len()
            };
            if let Some(plan) = Self::plan_git_pack_checkpoint_with_listed(
                head_sha,
                head_object_count,
                None,
                head_delta_base,
                min_objects,
                underfull_min_objects,
                rebuild_from_first_bucket,
            )? {
                if self.is_slow() {
                    eprintln!("  Building git pack checkpoint...");
                }
                let mut head_packs = BTreeMap::new();
                for pack in &plan.packs {
                    let generated =
                        Self::generate_git_pack_checkpoint(&pack.tip, pack.exclude_tip.as_deref())?;
                    head_packs.extend(generated);
                }
                let keep_head_packs = if plan.require_byte_savings {
                    let total_bytes: usize = head_packs.values().map(Vec::len).sum();
                    Self::underfull_pack_checkpoint_is_worth_uploading(
                        &plan.covered_objects,
                        total_bytes,
                    )?
                    .0
                } else {
                    true
                };
                if keep_head_packs {
                    batch_pack_files.extend(head_packs);
                    batch_covered_objects.extend(plan.covered_objects);
                }
            }

            let other_includes: Vec<String> = include_shas
                .iter()
                .filter(|sha| sha.as_str() != head_sha)
                .cloned()
                .collect();
            if !other_includes.is_empty() {
                let mut other_excludes = exclude_shas.to_vec();
                if !other_excludes.iter().any(|sha| sha == head_sha) {
                    other_excludes.push(head_sha.to_string());
                }
                let other_objects = self.list_objects_for_shas(&other_includes, &other_excludes)?;
                if let Some((extra_packs, extra_covered)) = Self::build_delta_revs_pack(
                    &other_includes,
                    &other_excludes,
                    &other_objects,
                    min_objects,
                    underfull_min_objects,
                    self.is_slow(),
                )? {
                    batch_pack_files.extend(extra_packs);
                    batch_covered_objects.extend(extra_covered);
                }
            }
        }

        // Handle non-HEAD batch pushes (e.g. release branch + tags on top of
        // master), or small-HEAD multi-ref pushes where the combined object count
        // crosses the checkpoint threshold even though neither side did alone.
        if batch_pack_files.is_empty() {
            if let Some((packs, covered)) = Self::build_delta_revs_pack(
                include_shas,
                exclude_shas,
                listed_objects,
                min_objects,
                underfull_min_objects,
                self.is_slow(),
            )? {
                batch_pack_files.extend(packs);
                batch_covered_objects.extend(covered);
            }
        }

        if batch_pack_files.is_empty() {
            return Ok(None);
        }

        let total_bytes: usize = batch_pack_files.values().map(Vec::len).sum();
        let file_count = batch_pack_files.len();
        self.storage
            .set_pack_checkpoint_files(batch_pack_files, batch_covered_objects.clone())?;
        if self.is_slow() {
            eprintln!(
                "  Built git pack checkpoint: {} files, {} bytes",
                file_count, total_bytes
            );
        }
        Ok(Some(batch_covered_objects))
    }

    pub(super) fn generate_git_pack_checkpoint(
        tip: &str,
        exclude_tip: Option<&str>,
    ) -> Result<BTreeMap<String, Vec<u8>>> {
        let temp_dir = Self::create_pack_temp_dir()?;
        let pack_prefix = temp_dir.path().join("pack");
        let pack_prefix_str = pack_prefix
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("temporary pack path is not valid UTF-8"))?;

        let mut child = Command::new("git")
            .args([
                "pack-objects",
                "--threads=1",
                "--window=10",
                "--depth=50",
                "--compression=6",
                "--no-reuse-delta",
                "--no-reuse-object",
                "--no-use-bitmap-index",
                "--revs",
                pack_prefix_str,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn git pack-objects")?;

        {
            let stdin = child
                .stdin
                .as_mut()
                .context("open git pack-objects stdin")?;
            writeln!(stdin, "{}", tip)?;
            if let Some(exclude_tip) = exclude_tip {
                writeln!(stdin, "^{}", exclude_tip)?;
            }
        }

        let output = child
            .wait_with_output()
            .context("wait for git pack-objects")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git pack-objects failed{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        let pack_hash = String::from_utf8_lossy(&output.stdout)
            .lines()
            .last()
            .map(str::trim)
            .filter(|line| Self::is_hex_object_id(line))
            .ok_or_else(|| anyhow::anyhow!("git pack-objects did not print a pack hash"))?
            .to_string();

        let pack_name = format!("pack-{}.pack", pack_hash);
        let idx_name = format!("pack-{}.idx", pack_hash);
        let pack_path = temp_dir.path().join(&pack_name);
        let idx_path = temp_dir.path().join(&idx_name);

        let mut files = BTreeMap::new();
        files.insert(
            pack_name,
            std::fs::read(&pack_path).with_context(|| format!("read {}", pack_path.display()))?,
        );
        files.insert(
            idx_name,
            std::fs::read(&idx_path).with_context(|| format!("read {}", idx_path.display()))?,
        );
        Ok(files)
    }

    pub(super) fn generate_git_pack_checkpoints_for_revs(
        include_tips: &[String],
        exclude_tips: &[String],
    ) -> Result<BTreeMap<String, Vec<u8>>> {
        if include_tips.is_empty() {
            return Ok(BTreeMap::new());
        }
        let temp_dir = Self::create_pack_temp_dir()?;
        let pack_prefix = temp_dir.path().join("pack");
        let pack_prefix_str = pack_prefix
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("temporary pack path is not valid UTF-8"))?;

        let mut child = Command::new("git")
            .args([
                "pack-objects",
                "--threads=1",
                "--window=10",
                "--depth=50",
                "--compression=6",
                "--no-reuse-delta",
                "--no-reuse-object",
                "--no-use-bitmap-index",
                "--max-pack-size",
                GIT_BATCH_MAX_PACK_SIZE,
                "--revs",
                pack_prefix_str,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn git pack-objects for batch checkpoint")?;

        {
            let stdin = child
                .stdin
                .as_mut()
                .context("open git pack-objects stdin")?;
            for tip in include_tips {
                writeln!(stdin, "{}", tip)?;
            }
            for exclude in exclude_tips {
                writeln!(stdin, "^{}", exclude)?;
            }
        }

        let output = child
            .wait_with_output()
            .context("wait for git pack-objects")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git pack-objects failed{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        let mut files = BTreeMap::new();
        for pack_hash in String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| Self::is_hex_object_id(line))
        {
            let pack_name = format!("pack-{}.pack", pack_hash);
            let idx_name = format!("pack-{}.idx", pack_hash);
            let pack_path = temp_dir.path().join(&pack_name);
            let idx_path = temp_dir.path().join(&idx_name);
            files.insert(
                pack_name,
                std::fs::read(&pack_path)
                    .with_context(|| format!("read {}", pack_path.display()))?,
            );
            files.insert(
                idx_name,
                std::fs::read(&idx_path).with_context(|| format!("read {}", idx_path.display()))?,
            );
        }
        Ok(files)
    }

    pub(super) fn prepare_git_commit_graph(
        &self,
        extra_tips: &[&str],
        reuse_cached_base: bool,
    ) -> Result<bool> {
        self.storage.set_commit_graph_files(None)?;
        let min_commits = git_commit_graph_min_commits();
        if min_commits == 0 {
            return Ok(false);
        }

        let mut candidates: Vec<String> = self
            .storage
            .list_refs()?
            .into_values()
            .filter(|value| !value.starts_with("ref: "))
            .collect();
        for &tip in extra_tips {
            candidates.push(tip.to_string());
        }
        candidates.sort();
        candidates.dedup();
        if reuse_cached_base && !self.config.blossom.force_upload {
            let present = self.git_batch_check_objects(candidates.iter().map(String::as_str))?;
            if present.len() < candidates.len() {
                // Keep the inherited remote commit-graph intact when this checkout
                // does not have all remote ref commits locally.
                return Ok(false);
            }
        }
        let commit_tips = Self::peel_local_commit_tips(&candidates)?;
        if commit_tips.is_empty() {
            return Ok(false);
        }

        let base_files = if reuse_cached_base && !self.config.blossom.force_upload {
            self.cached_remote_root_commit_graph_files()
        } else {
            BTreeMap::new()
        };

        if base_files.is_empty() && !Self::reachable_commits_at_least(&commit_tips, min_commits)? {
            return Ok(false);
        }

        let graph_files = Self::generate_git_commit_graph(&commit_tips, &base_files)?;
        if graph_files.is_empty() {
            return Ok(false);
        }
        self.storage.set_commit_graph_files(Some(graph_files))?;
        Ok(true)
    }

    pub(super) fn peel_local_tag_targets(candidates: &[String]) -> Result<HashMap<String, String>> {
        let mut unique: Vec<String> = candidates
            .iter()
            .filter(|sha| Self::is_hex_object_id(sha))
            .map(|sha| sha.to_ascii_lowercase())
            .collect();
        unique.sort_unstable();
        unique.dedup();
        if unique.is_empty() {
            return Ok(HashMap::new());
        }

        let mut child = Command::new("git")
            .args(["cat-file", "--batch-check=%(objectname) %(objecttype)"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn git cat-file to peel tags")?;

        {
            let mut stdin = child
                .stdin
                .take()
                .context("open git cat-file stdin for tag peeling")?;
            for sha in &unique {
                writeln!(stdin, "{sha}^{{}}")?;
            }
        }

        let output = child
            .wait_with_output()
            .context("wait for git cat-file while peeling tags")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git cat-file failed while peeling tags{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        let mut peeled = HashMap::new();
        for (source, line) in unique
            .iter()
            .zip(String::from_utf8_lossy(&output.stdout).lines())
        {
            let mut parts = line.split_whitespace();
            let Some(oid) = parts.next() else {
                continue;
            };
            let Some(kind) = parts.next() else {
                continue;
            };
            if matches!(kind, "commit" | "tree" | "blob") && Self::is_hex_object_id(oid) {
                let target = oid.to_ascii_lowercase();
                if target != *source {
                    peeled.insert(source.clone(), target);
                }
            }
        }
        Ok(peeled)
    }

    pub(super) fn peel_local_commit_tips(candidates: &[String]) -> Result<Vec<String>> {
        let mut unique: Vec<&str> = candidates
            .iter()
            .map(String::as_str)
            .filter(|sha| Self::is_hex_object_id(sha))
            .collect();
        unique.sort_unstable();
        unique.dedup();
        if unique.is_empty() {
            return Ok(Vec::new());
        }

        let mut child = Command::new("git")
            .args(["cat-file", "--batch-check=%(objectname) %(objecttype)"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn git cat-file to peel commit tips")?;

        {
            let mut stdin = child
                .stdin
                .take()
                .context("open git cat-file stdin for commit-graph")?;
            for sha in &unique {
                writeln!(stdin, "{sha}^{{commit}}")?;
            }
        }

        let output = child
            .wait_with_output()
            .context("wait for git cat-file while peeling commit tips")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git cat-file failed while peeling commit tips{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        let mut commits: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let oid = parts.next()?;
                let kind = parts.next()?;
                if kind == "commit" && Self::is_hex_object_id(oid) {
                    Some(oid.to_ascii_lowercase())
                } else {
                    None
                }
            })
            .collect();
        commits.sort_unstable();
        commits.dedup();
        Ok(commits)
    }

    pub(super) fn reachable_commits_at_least(
        commit_tips: &[String],
        min_commits: usize,
    ) -> Result<bool> {
        if min_commits <= 1 {
            return Ok(!commit_tips.is_empty());
        }
        let max_count_arg = format!("--max-count={min_commits}");
        let mut child = Command::new("git")
            .args(["rev-list", "--count", &max_count_arg, "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn git rev-list to check commit-graph threshold")?;

        {
            let mut stdin = child
                .stdin
                .take()
                .context("open git rev-list stdin for commit-graph threshold")?;
            for tip in commit_tips {
                writeln!(stdin, "{tip}")?;
            }
        }

        let output = child
            .wait_with_output()
            .context("wait for git rev-list for commit-graph threshold")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git rev-list failed while checking commit-graph threshold{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        let count: usize = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .context("parse git rev-list --count output")?;
        Ok(count >= min_commits)
    }

    fn run_git_commit_graph_write(
        temp_objects_dir: &std::path::Path,
        alternates_env: &std::ffi::OsStr,
        commit_tips: &[String],
        split_arg: &str,
        with_changed_paths: bool,
    ) -> Result<()> {
        let mut cmd = Command::new("git");
        cmd.args(["commit-graph", "write", "--stdin-commits", split_arg]);
        if with_changed_paths {
            cmd.arg("--changed-paths");
        }
        cmd.arg("--no-progress")
            .env("GIT_OBJECT_DIRECTORY", temp_objects_dir)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternates_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().context("spawn git commit-graph write")?;
        {
            let mut stdin = child
                .stdin
                .take()
                .context("open git commit-graph write stdin")?;
            for tip in commit_tips {
                writeln!(stdin, "{tip}")?;
            }
        }

        let output = child
            .wait_with_output()
            .context("wait for git commit-graph write")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git commit-graph write {} failed{}",
                split_arg,
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }
        Ok(())
    }

    fn hydrate_commit_graph_base_dir(
        graphs_dir: &std::path::Path,
        base_files: &BTreeMap<String, Vec<u8>>,
    ) -> Result<bool> {
        let Some(chain_bytes) = base_files.get("commit-graph-chain") else {
            return Ok(false);
        };
        let hashes: Vec<String> = String::from_utf8_lossy(chain_bytes)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        if hashes.is_empty() || hashes.iter().any(|h| !Self::is_hex_object_id(h)) {
            return Ok(false);
        }
        for hash in &hashes {
            let name = format!("graph-{hash}.graph");
            if !base_files.contains_key(&name) {
                return Ok(false);
            }
        }

        std::fs::write(graphs_dir.join("commit-graph-chain"), chain_bytes)
            .context("write hydrated commit-graph-chain")?;
        for hash in &hashes {
            let name = format!("graph-{hash}.graph");
            if let Some(bytes) = base_files.get(&name) {
                std::fs::write(graphs_dir.join(&name), bytes)
                    .with_context(|| format!("write hydrated {name}"))?;
            }
        }
        Ok(true)
    }

    /// Generate a standard Git split commit-graph chain (with `--changed-paths` Bloom
    /// filters when supported) in a private temporary object directory without touching
    /// the user's local `.git/objects/info/`.
    pub(super) fn generate_git_commit_graph(
        commit_tips: &[String],
        base_files: &BTreeMap<String, Vec<u8>>,
    ) -> Result<BTreeMap<String, Vec<u8>>> {
        if commit_tips.is_empty() {
            return Ok(BTreeMap::new());
        }

        let cwd = std::env::current_dir().context("resolve current directory")?;
        let raw_objects_dir = Self::git_object_directory()?;
        let real_objects_dir = if raw_objects_dir.is_relative() {
            cwd.join(raw_objects_dir)
        } else {
            raw_objects_dir
        };

        let temp_dir = Self::create_pack_temp_dir()?;
        let temp_abs = if temp_dir.path().is_relative() {
            cwd.join(temp_dir.path())
        } else {
            temp_dir.path().to_path_buf()
        };
        let graphs_dir = temp_abs.join("info").join("commit-graphs");
        std::fs::create_dir_all(&graphs_dir)
            .with_context(|| format!("create {}", graphs_dir.display()))?;

        let mut alt_paths = vec![real_objects_dir];
        if let Some(existing) = std::env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES") {
            alt_paths.extend(std::env::split_paths(&existing));
        }
        let alternates_env =
            std::env::join_paths(&alt_paths).context("join GIT_ALTERNATE_OBJECT_DIRECTORIES")?;

        let hydrated_base = Self::hydrate_commit_graph_base_dir(&graphs_dir, base_files)?;

        // When no remote chain was hydrated, force `--split=replace` so Git builds a
        // self-contained base layer in `temp_abs` instead of chaining onto any pre-existing
        // commit-graph inside the user's local alternate object directory.
        let write_result = if hydrated_base {
            match Self::run_git_commit_graph_write(
                &temp_abs,
                &alternates_env,
                commit_tips,
                "--split",
                true,
            ) {
                Ok(()) => Ok(()),
                Err(split_err) => {
                    warn!(
                        "Incremental split commit-graph write failed ({}); rebuilding self-contained base layer",
                        split_err
                    );
                    let _ = std::fs::remove_dir_all(&graphs_dir);
                    std::fs::create_dir_all(&graphs_dir)
                        .with_context(|| format!("recreate {}", graphs_dir.display()))?;
                    Self::run_git_commit_graph_write(
                        &temp_abs,
                        &alternates_env,
                        commit_tips,
                        "--split=replace",
                        true,
                    )
                }
            }
        } else {
            Self::run_git_commit_graph_write(
                &temp_abs,
                &alternates_env,
                commit_tips,
                "--split=replace",
                true,
            )
        };

        if let Err(err) = write_result {
            warn!(
                "Commit-graph write with --changed-paths failed ({}); retrying without Bloom filters",
                err
            );
            let _ = std::fs::remove_dir_all(&graphs_dir);
            std::fs::create_dir_all(&graphs_dir)
                .with_context(|| format!("recreate {}", graphs_dir.display()))?;
            Self::run_git_commit_graph_write(
                &temp_abs,
                &alternates_env,
                commit_tips,
                "--split=replace",
                false,
            )?;
        }

        let chain_path = graphs_dir.join("commit-graph-chain");
        let chain_bytes =
            std::fs::read(&chain_path).with_context(|| format!("read {}", chain_path.display()))?;
        let hashes: Vec<String> = String::from_utf8_lossy(&chain_bytes)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        if hashes.is_empty() || hashes.iter().any(|h| !Self::is_hex_object_id(h)) {
            bail!("git commit-graph write produced an invalid commit-graph-chain");
        }

        let mut files = BTreeMap::new();
        files.insert("commit-graph-chain".to_string(), chain_bytes);
        for hash in &hashes {
            let name = format!("graph-{hash}.graph");
            let path = graphs_dir.join(&name);
            let bytes = std::fs::read(&path).with_context(|| {
                format!(
                    "commit-graph layer missing from temp dir: {}",
                    path.display()
                )
            })?;
            files.insert(name, bytes);
        }
        Ok(files)
    }

    fn is_hex_object_id(value: &str) -> bool {
        matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    fn current_tree_object_ids_for_push(sha: &str, include_blobs: bool) -> Result<HashSet<String>> {
        let mut ids = HashSet::new();

        let treeish = format!("{sha}^{{tree}}");
        let output = Command::new("git")
            .args(["rev-parse", "--verify", &treeish])
            .output()
            .context("run git rev-parse for current tree")?;
        if !output.status.success() {
            return Ok(ids);
        }

        if include_blobs && Self::is_hex_object_id(sha) {
            ids.insert(sha.to_string());
        }

        let root_tree = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !Self::is_hex_object_id(&root_tree) {
            return Ok(ids);
        }
        ids.insert(root_tree.clone());

        let output = Command::new("git")
            .args(["ls-tree", "-r", "-t", "--full-tree", &root_tree])
            .output()
            .context("run git ls-tree for current tree")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "git ls-tree failed while selecting current tree objects{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            );
        }

        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut parts = line.split_whitespace();
            let _mode = parts.next();
            let object_type = parts.next();
            let oid = parts.next();
            match (object_type, oid) {
                (Some("tree"), Some(oid)) if Self::is_hex_object_id(oid) => {
                    ids.insert(oid.to_string());
                }
                (Some("blob"), Some(oid)) if include_blobs && Self::is_hex_object_id(oid) => {
                    ids.insert(oid.to_string());
                }
                _ => {}
            }
        }

        Ok(ids)
    }

    pub(super) fn current_tree_object_ids(sha: &str) -> Result<HashSet<String>> {
        Self::current_tree_object_ids_for_push(sha, true)
    }

    pub(super) fn current_tree_tree_object_ids(sha: &str) -> Result<HashSet<String>> {
        Self::current_tree_object_ids_for_push(sha, false)
    }

    #[cfg(test)]
    pub(super) fn inherited_pack_covered_imported_tree_candidates(
        sha: &str,
        listed_objects: &[String],
    ) -> Result<HashSet<String>> {
        let listed: HashSet<&str> = listed_objects.iter().map(String::as_str).collect();
        Ok(Self::current_tree_tree_object_ids(sha)?
            .into_iter()
            .filter(|oid| !listed.contains(oid.as_str()))
            .collect())
    }

    fn inherited_pack_covered_imported_tree_ids_from_set(
        &self,
        tree_ids: &HashSet<String>,
        listed_objects: &[String],
    ) -> Result<HashSet<String>> {
        let listed: HashSet<&str> = listed_objects.iter().map(String::as_str).collect();
        let candidates: Vec<String> = tree_ids
            .iter()
            .filter(|oid| !listed.contains(oid.as_str()))
            .cloned()
            .collect();
        if candidates.is_empty() {
            return Ok(HashSet::new());
        }

        let Some(root_hash) = self.nostr.get_cached_root_hash(&self.repo_name).cloned() else {
            return Ok(HashSet::new());
        };
        let encryption_key = self
            .nostr
            .get_cached_encryption_key(&self.repo_name)
            .copied();
        let (cached_tree, _) = self.build_cached_fetch_tree()?;
        let root_bytes = hex::decode(&root_hash).context("Invalid cached root hash hex")?;
        let root_arr: [u8; 32] = root_bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("Cached root hash must be 32 bytes"))?;
        let cached_root_cid = hashtree_core::Cid {
            hash: root_arr,
            key: encryption_key,
        };

        block_on_result(async {
            let Some(objects_cid) = cached_tree
                .resolve_path(&cached_root_cid, ".git/objects")
                .await
                .context("resolve cached .git/objects")?
            else {
                return Ok(HashSet::new());
            };

            let objects_entries = cached_tree
                .list_directory(&objects_cid)
                .await
                .context("list cached .git/objects")?;
            let prefix_cids: HashMap<String, hashtree_core::Cid> = objects_entries
                .into_iter()
                .filter(|e| e.name.len() == 2 && e.link_type == LinkType::Dir)
                .map(|e| {
                    (
                        e.name,
                        hashtree_core::Cid {
                            hash: e.hash,
                            key: e.key,
                        },
                    )
                })
                .collect();

            let mut by_prefix: HashMap<&str, Vec<&str>> = HashMap::new();
            let mut pack_covered = HashSet::new();
            for oid in &candidates {
                let prefix = &oid[..2];
                if prefix_cids.contains_key(prefix) {
                    by_prefix.entry(prefix).or_default().push(oid.as_str());
                } else {
                    // Prefix directory does not exist under `.git/objects`, so OID is not loose.
                    pack_covered.insert(oid.clone());
                }
            }

            if !by_prefix.is_empty() {
                let prefetch_hashes: Vec<[u8; 32]> = by_prefix
                    .keys()
                    .filter_map(|p| prefix_cids.get(*p).map(|cid| cid.hash))
                    .collect();
                cached_tree
                    .get_store()
                    .prefetch_missing(&prefetch_hashes, 32)
                    .await;

                for (prefix, oids) in by_prefix {
                    let prefix_cid = &prefix_cids[prefix];
                    let loose_names: HashSet<String> = cached_tree
                        .list_directory(prefix_cid)
                        .await
                        .with_context(|| format!("list cached .git/objects/{prefix}"))?
                        .into_iter()
                        .map(|e| e.name)
                        .collect();
                    for oid in oids {
                        if !loose_names.contains(&oid[2..]) {
                            pack_covered.insert(oid.to_string());
                        }
                    }
                }
            }

            Ok(pack_covered)
        })
    }

    #[cfg(test)]
    pub(super) fn select_objects_to_import_for_push(
        &self,
        sha: &str,
        listed_objects: &[String],
        checkpoint_covered: &HashSet<String>,
        base_has_pack_checkpoint: bool,
    ) -> Result<Vec<String>> {
        self.select_objects_to_import_for_push_with_trees(
            sha,
            listed_objects,
            checkpoint_covered,
            base_has_pack_checkpoint,
            None,
        )
    }

    fn select_objects_to_import_for_push_with_trees(
        &self,
        sha: &str,
        listed_objects: &[String],
        checkpoint_covered: &HashSet<String>,
        base_has_pack_checkpoint: bool,
        precomputed_tree_ids: Option<&HashSet<String>>,
    ) -> Result<Vec<String>> {
        let mut selected = HashSet::new();
        for oid in listed_objects {
            if checkpoint_covered.is_empty() || !checkpoint_covered.contains(oid) {
                selected.insert(oid.clone());
            }
        }

        if !checkpoint_covered.is_empty() {
            let current_tree = Self::current_tree_object_ids(sha)?;
            if base_has_pack_checkpoint {
                if let Some(tree_ids) = precomputed_tree_ids {
                    selected.extend(tree_ids.iter().cloned());
                } else {
                    selected.extend(Self::current_tree_tree_object_ids(sha)?);
                }
                selected.extend(
                    current_tree
                        .into_iter()
                        .filter(|oid| checkpoint_covered.contains(oid)),
                );
            } else {
                selected.extend(current_tree);
            }
        } else if base_has_pack_checkpoint {
            if let Some(tree_ids) = precomputed_tree_ids {
                selected.extend(tree_ids.iter().cloned());
            } else {
                selected.extend(Self::current_tree_tree_object_ids(sha)?);
            }
        }

        let mut selected: Vec<String> = selected.into_iter().collect();
        selected.sort();
        Ok(selected)
    }

    fn import_full_local_revision(&mut self, sha: &str) -> Result<()> {
        let mut all_tips = vec![sha.to_string()];
        for ref_sha in self.storage.list_refs()?.into_values() {
            if !ref_sha.starts_with("ref: ") && Self::commit_available_locally(&ref_sha) {
                all_tips.push(ref_sha);
            }
        }
        all_tips.sort();
        all_tips.dedup();
        eprintln!("  Listing objects...");
        let objects = self.list_objects_for_shas(&all_tips, &[])?;
        eprintln!("  Listed {} object(s) (full rebuild)", objects.len());

        let objects_with_content = self.read_git_objects_batch(&objects)?;

        eprintln!("  Writing to local store...");
        Self::write_objects_to_local_store(&self.storage, objects_with_content)?;

        Ok(())
    }

    /// Find merged-in parent SHAs from merge commits in a pushed range.
    pub(super) fn find_merged_parent_shas(&self, range: &str) -> Result<HashSet<String>> {
        let output = Command::new("git")
            .args(["rev-list", "--merges", "--parents", range])
            .output()
            .context("Failed to run git rev-list")?;

        if !output.status.success() {
            return Ok(HashSet::new());
        }

        let merged_parent_shas: HashSet<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .flat_map(|line| line.split_whitespace().skip(2).map(str::to_owned))
            .collect();

        Ok(merged_parent_shas)
    }

    /// Detect merged PRs in pushed refs and publish status events
    fn detect_and_mark_merged_prs_with_base(
        &self,
        pushed_refs: &[(String, String)],
        base_remote_refs: &HashMap<String, String>,
    ) {
        // Compute local merge candidates first so initial pushes, tag pushes,
        // and non-merge commits skip Nostr relay queries entirely.
        let merge_candidates: Vec<(&str, HashSet<String>)> = pushed_refs
            .iter()
            .filter_map(|(dst_ref, sha)| {
                dst_ref
                    .strip_prefix("refs/heads/")
                    .map(|branch_name| (dst_ref, branch_name, sha))
            })
            .filter_map(|(dst_ref, branch_name, sha)| {
                let Some(old_sha) = base_remote_refs.get(dst_ref) else {
                    debug!(
                        "Skipping PR auto-merge detection for {}: previous remote tip is unknown",
                        dst_ref
                    );
                    return None;
                };

                let range = format!("{}..{}", old_sha, sha);
                let merged_parent_shas = match self.find_merged_parent_shas(&range) {
                    Ok(m) => m,
                    Err(e) => {
                        debug!("Failed to find merge commits for {}: {}", dst_ref, e);
                        return None;
                    }
                };

                if merged_parent_shas.is_empty() {
                    return None;
                }

                debug!(
                    "Found {} merged parent SHAs in push to {}",
                    merged_parent_shas.len(),
                    dst_ref
                );

                Some((branch_name, merged_parent_shas))
            })
            .collect();

        if merge_candidates.is_empty() {
            return;
        }

        let open_prs = match self
            .nostr
            .fetch_prs(&self.repo_name, PullRequestStateFilter::Open)
        {
            Ok(prs) => prs,
            Err(e) => {
                debug!("Failed to fetch open PRs: {}", e);
                return;
            }
        };

        if open_prs.is_empty() {
            return;
        }

        for (branch_name, merged_parent_shas) in merge_candidates {
            let matching_prs = open_prs
                .iter()
                .filter(|pr| pr.target_branch.as_deref().unwrap_or("master") == branch_name)
                .filter(|pr| {
                    pr.commit_tip
                        .as_ref()
                        .is_some_and(|commit_tip| merged_parent_shas.contains(commit_tip))
                });

            for pr in matching_prs {
                match self
                    .nostr
                    .publish_pr_merged_status(&pr.event_id, &pr.author_pubkey)
                {
                    Ok(()) => {
                        eprintln!(
                            "PR auto-merged: ({})...",
                            &pr.event_id[..12.min(pr.event_id.len())]
                        );
                    }
                    Err(e) => {
                        debug!("Failed to publish PR merged status: {}", e);
                    }
                }
            }
        }
    }

    /// Prepare each reachable block, fan out to all write servers (configured + own kind 10063),
    /// and require at least one writer to confirm the entire tree.
    pub(super) fn push_to_file_servers(
        &self,
        root_hash: &str,
        encryption_key: Option<&hashtree_core::ObjectKey>,
    ) -> BlossomResult {
        let blossom = self.nostr.blossom();
        let mut result = BlossomResult {
            configured: blossom.write_servers().to_vec(),
            succeeded: Vec::new(),
            failed: Vec::new(),
            local_complete: false,
            degraded: true,
        };
        let outcome = block_on_result(async {
            let configured = self.nostr.resolve_write_servers_for_push().await;
            result.configured = configured.clone();
            let root = hashtree_core::Cid {
                hash: hashtree_core::from_hex(root_hash)?,
                key: encryption_key.copied(),
            };
            let (tree, _) = self.build_cached_fetch_tree()?;
            let store = tree.get_store();
            let concurrency = self.upload_concurrency(configured.len());
            let hashes = archive_hashes(&tree, root, concurrency).await?;
            result.local_complete = true;
            anyhow::ensure!(
                self.nostr.can_sign()
                    && blossom
                        .signer_public_key()
                        .to_hex()
                        .eq_ignore_ascii_case(&self.pubkey),
                "no matching signing identity for this repository"
            );
            let readback = allow_public_readback(self.is_private, self.url_secret.is_some());
            let mut tasks = tokio::task::JoinSet::new();
            for (idx, server) in configured.iter().cloned().enumerate() {
                let writer = blossom
                    .clone()
                    .with_write_servers(vec![server.clone()])
                    .with_confirmed_upload_receipts();
                let store = store.clone();
                let hashes = hashes.clone();
                let root_hash = root_hash.to_string();
                let force_upload = self.config.blossom.force_upload;
                let report_progress = configured.len() == 1;
                tasks.spawn(async move {
                    let counters = UploadCounters::default();
                    counters
                        .discovered_total
                        .store(hashes.len(), Ordering::Relaxed);
                    let complete = Arc::new(AtomicBool::new(true));
                    let progress = if report_progress {
                        Some(spawn_periodic_upload_progress(
                            counters.clone(),
                            complete.clone(),
                            false,
                        ))
                    } else {
                        None
                    };
                    if report_progress {
                        emit_upload_progress(upload_progress_from_counters(
                            &counters, &complete, false,
                        ));
                    }
                    let upload = upload_archive_to_writer(
                        &*store,
                        &hashes,
                        &root_hash,
                        &writer,
                        &server,
                        &counters,
                        concurrency,
                        force_upload,
                        readback,
                    )
                    .await;
                    if let Some(progress) = progress {
                        progress.finish().await;
                        emit_upload_progress(upload_progress_from_counters(
                            &counters, &complete, false,
                        ));
                    }
                    (idx, server, upload)
                });
            }

            let mut completed: Vec<Option<(String, Result<()>)>> =
                (0..configured.len()).map(|_| None).collect();
            let mut grace_deadline: Option<tokio::time::Instant> = None;
            loop {
                let joined = match grace_deadline {
                    Some(deadline) => {
                        match tokio::time::timeout_at(deadline, tasks.join_next()).await {
                            Ok(Some(res)) => res,
                            Ok(None) => break,
                            Err(_) => {
                                tasks.abort_all();
                                while tasks.join_next().await.is_some() {}
                                break;
                            }
                        }
                    }
                    None => match tasks.join_next().await {
                        Some(res) => res,
                        None => break,
                    },
                };
                if let Ok((idx, server, upload)) = joined {
                    let succeeded = upload.is_ok();
                    completed[idx] = Some((server, upload));
                    if succeeded && grace_deadline.is_none() && !tasks.is_empty() {
                        grace_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                    }
                }
            }

            for (idx, slot) in completed.into_iter().enumerate() {
                match slot {
                    Some((server, Ok(()))) => {
                        result.succeeded.push(server);
                        result.degraded = false;
                    }
                    Some((server, Err(error))) => {
                        eprintln!(
                            "  Blossom writer {} could not confirm this repository: {:#}",
                            server, error
                        );
                        result.failed.push(server);
                    }
                    None => {
                        let server = configured[idx].clone();
                        eprintln!(
                            "  Blossom writer {} timed out waiting after primary confirmation",
                            server
                        );
                        result.failed.push(server);
                    }
                }
            }
            Ok(())
        });
        if let Err(error) = outcome {
            eprintln!("  Failed to prepare confirmed repository upload: {error:#}");
        }
        result
    }

    /// Collect all hashes reachable from a root hash by walking the merkle tree
    #[allow(dead_code)]
    pub(super) fn collect_tree_hashes(&self, root_hash: &str) -> Result<Vec<[u8; 32]>> {
        use hashtree_core::try_decode_tree_node;

        let store = self.storage.store();
        let mut hashes = Vec::new();
        let mut visited: HashSet<[u8; 32]> = HashSet::new();

        let root_bytes = hex::decode(root_hash).context("Invalid root hash hex")?;
        if root_bytes.len() != 32 {
            bail!("Root hash must be 32 bytes");
        }
        let mut root: [u8; 32] = [0u8; 32];
        root.copy_from_slice(&root_bytes);

        let mut queue = vec![root];

        while let Some(hash) = queue.pop() {
            if visited.contains(&hash) {
                continue;
            }
            visited.insert(hash);
            hashes.push(hash);

            if let Ok(Some(data)) = store.get_sync(&hash) {
                if let Some(node) = try_decode_tree_node(&data) {
                    for link in node.links {
                        if !visited.contains(&link.hash) {
                            queue.push(link.hash);
                        }
                    }
                }
            }
        }

        debug!(
            "Collected {} hashes from tree {}",
            hashes.len(),
            &root_hash[..12]
        );
        Ok(hashes)
    }
}

/// A temporary directory that is removed with its contents when dropped.
pub(super) struct PackTempDir(PathBuf);

impl PackTempDir {
    pub(super) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for PackTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        batch_upload_retry_delay, effective_upload_concurrency, git_batch_upload_target_bytes,
        git_pack_checkpoint_underfull_min_objects, split_pending_upload_batches,
        symbolic_head_target_is_deleted, upload_progress_from_counters, PendingUpload, PushSpec,
        RemoteHelper, UploadCounters, DEFAULT_GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS,
        GIT_BATCH_UPLOAD_TARGET_BYTES_ENV, GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS_ENV,
    };
    use flate2::{write::ZlibEncoder, Compression};
    use std::collections::{HashMap, HashSet};
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    static BATCH_TARGET_ENV_LOCK: Mutex<()> = Mutex::new(());
    static PACK_UNDERFULL_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn deleted_symbolic_head_target_is_not_preserved() {
        let refs = HashMap::from([
            ("HEAD".to_string(), "ref: refs/heads/old".to_string()),
            ("refs/heads/old".to_string(), "1".repeat(40)),
            ("refs/heads/master".to_string(), "2".repeat(40)),
        ]);
        let specs = vec![PushSpec {
            src: String::new(),
            dst: "refs/heads/old".to_string(),
            force: false,
        }];

        assert!(symbolic_head_target_is_deleted(&refs, &specs));
    }

    struct EnvGuard {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn clear(key: &'static str) -> Self {
            let previous = std::env::var(key).ok();
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(previous) = self.previous.as_deref() {
                std::env::set_var(self.key, previous);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    struct CwdGuard {
        previous: std::path::PathBuf,
    }

    impl CwdGuard {
        fn set(path: &std::path::Path) -> Self {
            let previous = std::env::current_dir().expect("current dir");
            std::env::set_current_dir(path).expect("set current dir");
            Self { previous }
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            std::env::set_current_dir(&self.previous).expect("restore current dir");
        }
    }

    fn git(repo: &std::path::Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("run git command");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn upload_concurrency_uses_configured_parallelism_for_single_server() {
        assert_eq!(effective_upload_concurrency(1, 10), 10);
    }

    #[test]
    fn upload_concurrency_clamps_zero_to_one() {
        assert_eq!(effective_upload_concurrency(1, 0), 1);
        assert_eq!(effective_upload_concurrency(0, 10), 1);
    }

    #[test]
    fn git_batch_upload_target_bytes_stays_below_protocol_max() {
        let _lock = BATCH_TARGET_ENV_LOCK.lock().unwrap();
        let _clear = EnvGuard::clear(GIT_BATCH_UPLOAD_TARGET_BYTES_ENV);

        assert_eq!(git_batch_upload_target_bytes(), 4 * 1024 * 1024);
        assert!(git_batch_upload_target_bytes() <= hashtree_blossom::BATCH_UPLOAD_MAX_BYTES);
    }

    #[test]
    fn git_batch_upload_target_bytes_uses_positive_env_override() {
        let _lock = BATCH_TARGET_ENV_LOCK.lock().unwrap();
        let _set = EnvGuard::set(GIT_BATCH_UPLOAD_TARGET_BYTES_ENV, "1048576");

        assert_eq!(git_batch_upload_target_bytes(), 1024 * 1024);
    }

    #[test]
    fn git_batch_upload_target_bytes_ignores_invalid_env_override() {
        let _lock = BATCH_TARGET_ENV_LOCK.lock().unwrap();

        {
            let _set = EnvGuard::set(GIT_BATCH_UPLOAD_TARGET_BYTES_ENV, "0");
            assert_eq!(git_batch_upload_target_bytes(), 4 * 1024 * 1024);
        }

        let _set = EnvGuard::set(GIT_BATCH_UPLOAD_TARGET_BYTES_ENV, "nope");
        assert_eq!(git_batch_upload_target_bytes(), 4 * 1024 * 1024);
    }

    #[test]
    fn git_batch_upload_target_bytes_caps_env_override_to_protocol_max() {
        let _lock = BATCH_TARGET_ENV_LOCK.lock().unwrap();
        let _set = EnvGuard::set(GIT_BATCH_UPLOAD_TARGET_BYTES_ENV, "999999999999");

        assert_eq!(
            git_batch_upload_target_bytes(),
            hashtree_blossom::BATCH_UPLOAD_MAX_BYTES
        );
    }

    #[test]
    fn git_pack_checkpoint_underfull_min_objects_uses_env_override() {
        let _lock = PACK_UNDERFULL_ENV_LOCK.lock().unwrap();
        let _set = EnvGuard::set(GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS_ENV, "123");

        assert_eq!(git_pack_checkpoint_underfull_min_objects(), 123);
    }

    #[test]
    fn git_pack_checkpoint_underfull_min_objects_ignores_invalid_env_override() {
        let _lock = PACK_UNDERFULL_ENV_LOCK.lock().unwrap();
        let _set = EnvGuard::set(GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS_ENV, "nope");

        assert_eq!(
            git_pack_checkpoint_underfull_min_objects(),
            DEFAULT_GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS
        );
    }

    #[test]
    fn git_loose_object_upload_bytes_drains_responses_before_more_requests() {
        const FIXTURE_ENV: &str = "HTREE_TEST_LOOSE_ACCOUNTING_FIXTURE";
        if let Some(path) = std::env::var_os(FIXTURE_ENV) {
            let (ids, expected): (HashSet<String>, usize) =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(
                RemoteHelper::git_loose_object_upload_bytes(&ids).unwrap(),
                expected
            );
            return;
        }

        let temp = TempDir::new().expect("fixture directory");
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        let mut expected = 0;
        // The request list and responses both exceed ordinary pipe capacity.
        for index in 0..4096 {
            let content = format!("{index}\n{}", "large object content\n".repeat(128));
            std::fs::write(repo.join(format!("{index}.txt")), &content).unwrap();
            let mut compressed = ZlibEncoder::new(Vec::new(), Compression::default());
            write!(compressed, "blob {}\0{}", content.len(), content).unwrap();
            expected += compressed.finish().unwrap().len();
        }
        git(&repo, &["add", "."]);
        let ids: HashSet<String> = git(&repo, &["ls-files", "--stage"])
            .lines()
            .map(|line| line.split_whitespace().nth(1).unwrap().to_owned())
            .collect();
        assert_eq!(ids.len(), 4096);
        let fixture = temp.path().join("fixture.json");
        std::fs::write(&fixture, serde_json::to_vec(&(ids, expected)).unwrap()).unwrap();
        // A subprocess lets a regression fail promptly instead of hanging the suite.
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "helper::push::tests::git_loose_object_upload_bytes_drains_responses_before_more_requests",
                "--nocapture",
            ])
            .env(FIXTURE_ENV, fixture)
            .current_dir(&repo)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("loose object accounting blocked on cat-file pipes");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn git_loose_object_upload_bytes_counts_compressed_loose_bytes() {
        let repo = TempDir::new().expect("repo");
        git(repo.path(), &["init", "-q"]);
        git(
            repo.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        git(repo.path(), &["config", "user.name", "Test User"]);
        let content = "a".repeat(16 * 1024);
        std::fs::write(repo.path().join("repeated.txt"), &content).expect("write fixture");
        git(repo.path(), &["add", "repeated.txt"]);
        git(repo.path(), &["commit", "-qm", "add repeated text"]);
        let oid = git(repo.path(), &["rev-parse", "HEAD:repeated.txt"]);
        let _cwd = CwdGuard::set(repo.path());
        let mut ids = HashSet::new();
        ids.insert(oid);

        let upload_bytes = RemoteHelper::git_loose_object_upload_bytes(&ids).expect("loose bytes");

        assert!(upload_bytes > 0);
        assert!(
            upload_bytes < content.len() / 4,
            "expected compressed loose bytes, got {upload_bytes} for {} raw bytes",
            content.len()
        );
    }

    fn pending_upload_with_len(len: usize) -> PendingUpload {
        PendingUpload {
            hash: [0; 32],
            data: vec![0; len],
        }
    }

    #[test]
    fn split_pending_upload_batches_respects_target_bytes() {
        let items: Vec<_> = (0..5).map(|_| pending_upload_with_len(4)).collect();
        let batches = split_pending_upload_batches(items, 10);

        let sizes: Vec<_> = batches.iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![2, 2, 1]);
    }

    #[test]
    fn split_pending_upload_batches_respects_protocol_blob_count() {
        let items: Vec<_> = (0..=hashtree_blossom::BATCH_UPLOAD_MAX_BLOBS)
            .map(|_| pending_upload_with_len(1))
            .collect();
        let batches = split_pending_upload_batches(items, usize::MAX);

        let sizes: Vec<_> = batches.iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![hashtree_blossom::BATCH_UPLOAD_MAX_BLOBS, 1]);
    }

    #[test]
    fn split_pending_upload_batches_keeps_oversized_item_in_single_batch() {
        let batches = split_pending_upload_batches(vec![pending_upload_with_len(11)], 10);

        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 1);
        assert_eq!(batches[0][0].data.len(), 11);
    }

    #[test]
    fn batch_upload_retry_delay_caps_exponential_backoff() {
        assert_eq!(batch_upload_retry_delay(0), Duration::from_secs(1));
        assert_eq!(batch_upload_retry_delay(1), Duration::from_secs(2));
        assert_eq!(batch_upload_retry_delay(2), Duration::from_secs(4));
        assert_eq!(batch_upload_retry_delay(99), Duration::from_secs(8));
    }

    #[test]
    fn upload_progress_snapshot_shows_known_total_after_discovery_completes() {
        let counters = UploadCounters {
            uploaded: Arc::new(AtomicUsize::new(2)),
            skipped_diff: Arc::new(AtomicUsize::new(1)),
            skipped_server: Arc::new(AtomicUsize::new(1)),
            failed: Arc::new(AtomicUsize::new(0)),
            completed: Arc::new(AtomicUsize::new(4)),
            discovered_total: Arc::new(AtomicUsize::new(9)),
        };
        let discovery_complete = AtomicBool::new(false);

        assert_eq!(
            upload_progress_from_counters(&counters, &discovery_complete, true).format(),
            "  Uploading: 4/? (9 discovered, 2 new, 1 unchanged, 1 exist)"
        );

        discovery_complete.store(true, Ordering::Relaxed);

        assert_eq!(
            upload_progress_from_counters(&counters, &discovery_complete, true).format(),
            "  Uploading: 4/9 (2 new, 1 unchanged, 1 exist)"
        );
    }
}
