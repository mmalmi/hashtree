//! Nostr client for publishing and fetching git repository references
//!
//! Uses kind 30064 hashtree root events, while still reading legacy kind 30078 roots:
//! {
//!   "kind": 30064,
//!   "tags": [
//!     ["d", "<repo-name>"],
//!     ["l", "hashtree"]
//!   ],
//!   "content": "<merkle-root-hash>"
//! }
//!
//! The merkle tree contains:
//!   root/
//!     refs/heads/main -> <sha>
//!     refs/tags/v1.0 -> <sha>
//!     objects/<sha1> -> data
//!     objects/<sha2> -> data
//!
//! ## Identity file format
//!
//! The secrets file (`~/.hashtree/keys`) supports multiple signing keys with optional
//! petnames:
//! ```text
//! nsec1... default
//! nsec1... work
//! nsec1... personal
//! ```
//!
//! Or hex format:
//! ```text
//! <64-char-hex> default
//! <64-char-hex> work
//! ```
//!
//! Public read-only aliases can be stored in `~/.hashtree/aliases`:
//! ```text
//! npub1... sirius
//! npub1... coworker
//! ```
//!
//! For compatibility, public aliases in `~/.hashtree/keys` are also accepted.
//!
//! Then use: `htree://work/myrepo` or `htree://npub1.../myrepo`

pub mod ci;
mod identity;
pub mod nip34;
mod repo_metadata;
mod root_lookup;
pub use root_lookup::trim_root_event_cache;

use crate::runtime::block_on_result;
use anyhow::{Context, Result};
use hashtree_blossom::BlossomClient;
use hashtree_core::{
    decode_tree_node, decrypt_object, is_internal_directory_link, Cid, LinkKeyBytes, LinkType,
    ObjectKey, TreeNode,
};
use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;
use tracing::{debug, info, warn};

pub use identity::{
    link_keychain_identity, load_key_lists, load_keys, parse_secret_to_keys, read_key_lists,
    resolve_identity, resolve_self_identity, resolve_self_stored_key,
    resolve_signing_secret_for_pubkey, save_keychain_signing_key, save_signing_key, StoredKey,
    StoredKeyLists,
};
pub use nip34::{
    IssueDetail, IssueListItem, IssueState, IssueStateFilter, PullRequestDetail, ThreadComment,
    KIND_COMMENT, KIND_ISSUE, KIND_TEXT_NOTE,
};
use repo_metadata::{
    append_repo_discovery_labels, build_git_repo_list_filter, build_relay_list_filter,
    build_repo_announcement_filter, build_repo_event_filter, existing_clone_urls,
    existing_has_external_clone_urls, existing_relays, extract_nip65_write_relays,
    extract_repo_announcement_euc, has_non_local_relay, is_matching_repo_announcement,
    latest_repo_event, latest_trusted_pr_status_kinds, list_git_repo_announcements,
    merge_clone_urls, merge_publish_relay_urls, merge_relay_urls, next_replaceable_created_at,
    normalize_relay_url_key, pick_latest_event, pick_latest_repo_event,
    repo_announcement_matches_existing, resolve_repo_announcement_options,
    validate_repo_publish_relays,
};

/// Event kind for hashtree roots.
pub const KIND_HASHTREE_ROOT: u16 = 30064;

/// Legacy event kind for hashtree roots originally stored as NIP-78 app data.
pub const KIND_APP_DATA: u16 = 30078;

/// NIP-34 event kinds
pub const KIND_PULL_REQUEST: u16 = 1618;
pub const KIND_STATUS_OPEN: u16 = 1630;
pub const KIND_STATUS_APPLIED: u16 = 1631;
pub const KIND_STATUS_CLOSED: u16 = 1632;
pub const KIND_STATUS_DRAFT: u16 = 1633;
pub const KIND_REPO_ANNOUNCEMENT: u16 = 30617;

pub fn hashtree_root_kinds() -> Vec<Kind> {
    vec![
        Kind::Custom(KIND_HASHTREE_ROOT),
        Kind::Custom(KIND_APP_DATA),
    ]
}

pub fn is_hashtree_root_kind(kind: Kind) -> bool {
    kind == Kind::Custom(KIND_HASHTREE_ROOT) || kind == Kind::Custom(KIND_APP_DATA)
}

/// Label for hashtree events
pub const LABEL_HASHTREE: &str = "hashtree";
pub const LABEL_GIT: &str = "git";
const IRIS_GIT_WEB_BASE_URL: &str = "https://git.iris.to/#";
const LOCAL_DAEMON_QUERY_TIMEOUT_SECS: u64 = 8;
const REPO_PUBLISH_TIMEOUT: Duration = Duration::from_secs(30);

fn root_query_window(timeout_secs: u64) -> (Duration, Duration) {
    if let Ok(raw) = std::env::var("HTREE_ROOT_QUERY_WINDOW_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            if ms > 0 {
                let window = Duration::from_millis(ms);
                return (window, window.min(Duration::from_millis(50)));
            }
        }
    }
    (
        Duration::from_secs(timeout_secs.saturating_sub(2).max(3)),
        Duration::from_millis(300),
    )
}

fn local_daemon_query_timeout(request_timeout_secs: u64, local_daemon_only: bool) -> Duration {
    let timeout_secs = if local_daemon_only {
        request_timeout_secs.max(LOCAL_DAEMON_QUERY_TIMEOUT_SECS)
    } else {
        4
    };
    Duration::from_secs(timeout_secs)
}

/// Pull request status derived from trusted NIP-34 status events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestState {
    Open,
    Applied,
    Closed,
    Draft,
}

impl PullRequestState {
    pub fn as_str(self) -> &'static str {
        match self {
            PullRequestState::Open => "open",
            PullRequestState::Applied => "applied",
            PullRequestState::Closed => "closed",
            PullRequestState::Draft => "draft",
        }
    }

    fn from_status_kind(status_kind: u16) -> Option<Self> {
        match status_kind {
            KIND_STATUS_OPEN => Some(PullRequestState::Open),
            KIND_STATUS_APPLIED => Some(PullRequestState::Applied),
            KIND_STATUS_CLOSED => Some(PullRequestState::Closed),
            KIND_STATUS_DRAFT => Some(PullRequestState::Draft),
            _ => None,
        }
    }

    fn from_latest_status_kind(status_kind: Option<u16>) -> Self {
        status_kind
            .and_then(Self::from_status_kind)
            .unwrap_or(PullRequestState::Open)
    }

    pub fn to_status_kind(self) -> u16 {
        match self {
            PullRequestState::Open => KIND_STATUS_OPEN,
            PullRequestState::Applied => KIND_STATUS_APPLIED,
            PullRequestState::Closed => KIND_STATUS_CLOSED,
            PullRequestState::Draft => KIND_STATUS_DRAFT,
        }
    }
}

/// Filter used when listing PRs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PullRequestStateFilter {
    #[default]
    Open,
    Applied,
    Closed,
    Draft,
    All,
}

impl PullRequestStateFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            PullRequestStateFilter::Open => "open",
            PullRequestStateFilter::Applied => "applied",
            PullRequestStateFilter::Closed => "closed",
            PullRequestStateFilter::Draft => "draft",
            PullRequestStateFilter::All => "all",
        }
    }

    fn includes(self, state: PullRequestState) -> bool {
        match self {
            PullRequestStateFilter::All => true,
            PullRequestStateFilter::Open => state == PullRequestState::Open,
            PullRequestStateFilter::Applied => state == PullRequestState::Applied,
            PullRequestStateFilter::Closed => state == PullRequestState::Closed,
            PullRequestStateFilter::Draft => state == PullRequestState::Draft,
        }
    }
}

/// PR metadata used by listing/filtering consumers.
#[derive(Debug, Clone, Serialize)]
pub struct PullRequestListItem {
    pub event_id: String,
    pub author_pubkey: String,
    pub state: PullRequestState,
    pub subject: Option<String>,
    pub commit_tip: Option<String>,
    pub branch: Option<String>,
    pub target_branch: Option<String>,
    pub created_at: u64,
}

pub(crate) fn is_safe_git_ref_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.starts_with('-')
        && !segment.contains("..")
        && !segment.ends_with(".lock")
        && !segment.chars().any(|ch| {
            ch.is_control()
                || ch.is_whitespace()
                || matches!(ch, '/' | '\\' | '~' | '^' | ':' | '?' | '*' | '[')
        })
}

fn is_valid_git_ref_name(name: &str) -> bool {
    name.starts_with("refs/") && name.split('/').skip(1).all(is_safe_git_ref_segment)
}

pub(crate) fn is_valid_git_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn is_valid_git_ref_target(value: &str) -> bool {
    if is_valid_git_oid(value) {
        return true;
    }
    value
        .strip_prefix("ref: ")
        .is_some_and(is_valid_git_ref_name)
}

pub(crate) fn is_valid_git_head_value(value: &str) -> bool {
    is_valid_git_ref_target(value)
}

pub(crate) fn resolve_remote_object_format(
    config_format: Option<crate::git::object::ObjectFormat>,
    refs: &HashMap<String, String>,
) -> Result<crate::git::object::ObjectFormat> {
    let mut inferred: Option<crate::git::object::ObjectFormat> = config_format;
    for (name, value) in refs {
        if value.starts_with("ref: ") {
            continue;
        }
        let Some(oid_format) = crate::git::object::ObjectFormat::from_hex_len(value.len()) else {
            anyhow::bail!("Invalid Git ref target length for {name}");
        };
        if let Some(expected) = inferred {
            if expected != oid_format {
                anyhow::bail!(
                    "Remote Git repository mixes {} and {} object IDs (ref {name})",
                    expected,
                    oid_format
                );
            }
        } else {
            inferred = Some(oid_format);
        }
    }
    Ok(inferred.unwrap_or(crate::git::object::ObjectFormat::Sha1))
}

async fn connected_relay_count(client: &Client) -> (usize, usize) {
    let relays = client.relays().await;
    let total = relays.len();
    let mut connected = 0;
    for relay in relays.values() {
        if relay.is_connected() {
            connected += 1;
        }
    }
    (connected, total)
}

async fn wait_for_any_connected_relay(client: &Client, timeout: Duration) -> bool {
    let start = std::time::Instant::now();
    loop {
        if connected_relay_count(client).await.0 > 0 {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

type FetchedRefs = (HashMap<String, String>, Option<String>, Option<ObjectKey>);

#[derive(Debug, thiserror::Error)]
#[error("No repository root observed for '{repo_name}' by {author} during lookup")]
pub(crate) struct RootNotObserved {
    pub(crate) repo_name: String,
    pub(crate) author: String,
}

#[derive(Debug, thiserror::Error)]
#[error("Repository root observation incomplete: {0}")]
pub(crate) struct RootObservationIncomplete(pub(crate) String);

/// A protected root was observed but the caller cannot open it. Never treat
/// this as an absent repository or allow a ref force-push to bypass it.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("{0}")]
pub(crate) struct RestrictedRootAccess(pub(crate) &'static str);

/// Base repository root expected to still be current on the remote when publishing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpectedBaseRoot {
    /// Expected remote root hash (`None` if the remote had no observed root yet).
    pub(crate) root_hash: Option<String>,
    /// Timestamp of the observed base root event, when known.
    pub(crate) event_created_at: Option<u64>,
}

/// Another push updated the repository root between our read and publish.
#[derive(Debug, thiserror::Error)]
#[error(
    "Remote repository '{repo_name}' was updated concurrently (expected root {expected}, found {actual})"
)]
pub(crate) struct ConcurrentRemoteUpdate {
    pub(crate) repo_name: String,
    pub(crate) expected: String,
    pub(crate) actual: String,
}

fn check_expected_base_root(
    repo_name: &str,
    expected: Option<&ExpectedBaseRoot>,
    observed_root_hash: Option<&str>,
    observed_created_at: Option<u64>,
) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let Some(actual) = observed_root_hash.filter(|h| !h.is_empty()) else {
        return Ok(());
    };
    match expected.root_hash.as_deref().filter(|h| !h.is_empty()) {
        None => Err(ConcurrentRemoteUpdate {
            repo_name: repo_name.to_string(),
            expected: "<none>".to_string(),
            actual: actual.to_string(),
        }
        .into()),
        Some(expected_hash) if expected_hash == actual => Ok(()),
        Some(expected_hash) => {
            if let (Some(expected_ts), Some(actual_ts)) =
                (expected.event_created_at, observed_created_at)
            {
                if actual_ts < expected_ts {
                    return Ok(());
                }
            }
            Err(ConcurrentRemoteUpdate {
                repo_name: repo_name.to_string(),
                expected: expected_hash.to_string(),
                actual: actual.to_string(),
            }
            .into())
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum RootResolveSource {
    #[default]
    NostrEvent,
    LocalDaemon,
}

#[derive(Debug, Clone)]
struct ResolvedRoot {
    root_hash: Option<String>,
    encryption_key: Option<ObjectKey>,
    source: Option<RootResolveSource>,
    event_created_at: Option<u64>,
    author_blossom_servers: Vec<String>,
}
use hashtree_config::Config;
use hashtree_resolver::nostr::{
    blossom_server_list_filter, merge_read_blossom_servers, merge_write_blossom_servers,
    select_latest_author_blossom_servers,
};

/// Result of publishing to relays
#[derive(Debug, Clone)]
pub struct RelayResult {
    /// Relays that were configured
    #[allow(dead_code)]
    pub configured: Vec<String>,
    /// Relays that connected
    pub connected: Vec<String>,
    /// Relays that failed to connect
    pub failed: Vec<String>,
}

/// Optional NIP-34 metadata to publish alongside the htree root event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoAnnouncementOptions {
    /// Human-readable repository name (preserved from a prior announcement when present).
    pub name: Option<String>,
    /// NIP-34 earliest unique commit. Usually the root commit; forks should keep the source euc.
    pub earliest_unique_commit: Option<String>,
    /// Mark the repo announcement as a personal fork (`["t", "personal-fork"]`).
    pub personal_fork: bool,
    /// Iris/htree extension for showing the exact htree source URL.
    pub forked_from: Option<String>,
    /// Explicit description from `.hashtree/project.toml` or `git config htree.description`.
    pub description: Option<String>,
    /// Explicit topics from `.hashtree/project.toml` or `git config htree.topics`.
    pub topics: Vec<String>,
    /// Explicit icon/image URL from `.hashtree/project.toml` or `git config htree.image`.
    pub image: Option<String>,
    /// Explicit homepage URL from `.hashtree/project.toml` or `git config htree.homepage`.
    pub homepage: Option<String>,
    /// Auto-inferred description fallback (package manifest, `.git/description`, or README).
    pub inferred_description: Option<String>,
    /// Auto-inferred topic fallback (manifest keywords).
    pub inferred_topics: Vec<String>,
    /// Auto-inferred homepage fallback (manifest homepage).
    pub inferred_homepage: Option<String>,
    /// Additional `web` URLs (e.g., preserved from a prior announcement).
    pub extra_web_urls: Vec<String>,
    /// Maintainer pubkeys (hex) preserved from a prior announcement.
    pub maintainers: Vec<String>,
    /// Existing `clone` URLs preserved from a prior announcement.
    pub extra_clone_urls: Vec<String>,
    /// Existing `relays` URLs preserved from a prior announcement.
    pub extra_relays: Vec<String>,
    /// Additional/unknown tags preserved verbatim from a prior announcement.
    pub extra_tags: Vec<Vec<String>>,
    /// Event content preserved from a prior announcement.
    pub content: String,
    /// Explicitly allow merging into an existing announcement that lists non-htree `clone` URLs
    /// (e.g., GRASP or GitHub), instead of leaving externally-managed announcements untouched.
    pub merge_external_announcement: bool,
}

/// Result of uploading to blossom servers
#[derive(Debug, Clone)]
pub struct BlossomResult {
    /// Servers that were configured
    #[allow(dead_code)]
    pub configured: Vec<String>,
    /// Servers that accepted uploads
    pub succeeded: Vec<String>,
    /// Servers that failed
    pub failed: Vec<String>,
    /// Whether the repo tree is complete in the local hashtree store.
    pub local_complete: bool,
    /// Whether remote replication was incomplete.
    pub degraded: bool,
}

/// Nostr client for git operations
pub struct NostrClient {
    pubkey: String,
    /// nostr-sdk Keys for signing
    keys: Option<Keys>,
    relays: Vec<String>,
    blossom: BlossomClient,
    /// Cached refs from remote
    cached_refs: HashMap<String, HashMap<String, String>>,
    /// Cached root hashes (hashtree SHA256)
    cached_root_hash: HashMap<String, String>,
    /// Cached encryption keys
    cached_encryption_key: HashMap<String, ObjectKey>,
    /// Cached remote Git object format (SHA-1 or SHA-256)
    cached_object_format: HashMap<String, crate::git::object::ObjectFormat>,
    /// Source of the cached root hash, used to retry tentative daemon roots via relays.
    cached_root_source: HashMap<String, RootResolveSource>,
    /// Timestamp (`created_at`) of the cached root event, when known.
    cached_root_created_at: HashMap<String, u64>,
    /// URL secret for link-visible repos (#k=<hex>)
    /// If set, encryption keys from nostr are XOR-masked and need unmasking
    url_secret: Option<LinkKeyBytes>,
    /// Whether this is a private (author-only) repo using NIP-44 encryption
    is_private: bool,
    /// Local htree daemon URL for peer-assisted root discovery
    local_daemon_url: Option<String>,
    /// Require all root and blob reads to use the local daemon.
    local_daemon_only: bool,
    /// Discover read-only Blossom servers advertised by remote authors via BUD-03 (kind 10063).
    discover_author_servers: bool,
    /// Discover write-enabled Blossom servers advertised by the local signer via BUD-03 (kind 10063).
    discover_own_servers: bool,
    /// Allow loopback HTTP/HTTPS author Blossom URLs (local tests only).
    allow_loopback_author_blossom_servers: bool,
    /// Shared HTTP client for local daemon requests.
    daemon_http: reqwest::Client,
    root_lookup: root_lookup::RootLookup,
    #[cfg(test)]
    forced_fetch_refs_results: std::collections::VecDeque<Result<FetchedRefs, String>>,
}

#[derive(Debug, Clone, Default)]
struct RootEventData {
    root_hash: String,
    encryption_key: Option<String>,
    key_tag_name: Option<String>,
    /// `keyId` of a link-visible root's secret, checked before unmasking.
    key_id: Option<String>,
    self_encrypted_ciphertext: Option<String>,
    source: RootResolveSource,
    daemon_source: Option<String>,
    event_created_at: Option<u64>,
    event_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DaemonResolveResponse {
    hash: Option<String>,
    #[serde(default)]
    cid: Option<String>,
    #[serde(default, rename = "key_tag")]
    key: Option<String>,
    #[serde(default, rename = "encryptedKey")]
    encrypted_key: Option<String>,
    #[serde(default, rename = "selfEncryptedKey")]
    self_encrypted_key: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    created_at: Option<u64>,
    #[serde(default)]
    event_id: Option<String>,
}

impl NostrClient {
    /// Create a new client with pubkey, optional secret key, url secret, is_private flag, and config
    pub fn new(
        pubkey: &str,
        secret_key: Option<String>,
        url_secret: Option<LinkKeyBytes>,
        is_private: bool,
        config: &Config,
    ) -> Result<Self> {
        let local_daemon_only = std::env::var("HTREE_LOCAL_DAEMON_ONLY")
            .map(|value| {
                !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "" | "0" | "false" | "no" | "off"
                )
            })
            .unwrap_or(false);
        Self::new_with_local_daemon_only(
            pubkey,
            secret_key,
            url_secret,
            is_private,
            config,
            local_daemon_only,
        )
    }

    fn new_with_local_daemon_only(
        pubkey: &str,
        secret_key: Option<String>,
        url_secret: Option<LinkKeyBytes>,
        is_private: bool,
        config: &Config,
        local_daemon_only: bool,
    ) -> Result<Self> {
        // Ensure rustls has a process-wide crypto provider even when used as a library (tests).
        let _ = rustls::crypto::ring::default_provider().install_default();

        // Use provided secret, or try environment variable
        let secret_key = secret_key.or_else(|| std::env::var("NOSTR_SECRET_KEY").ok());

        // Create nostr-sdk Keys if we have a secret
        let keys = if let Some(ref secret_hex) = secret_key {
            let secret_bytes = hex::decode(secret_hex).context("Invalid secret key hex")?;
            let secret = nostr::SecretKey::from_slice(&secret_bytes)
                .map_err(|e| anyhow::anyhow!("Invalid secret key: {}", e))?;
            Some(Keys::new(secret))
        } else {
            None
        };

        let detected_local_daemon =
            hashtree_config::detect_local_daemon_url(Some(config.server.bind_address.as_str()));
        let local_daemon_url = detected_local_daemon.clone().or_else(|| {
            config
                .blossom
                .read_servers
                .iter()
                .find(|url| {
                    url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:")
                })
                .cloned()
        });
        if local_daemon_only && local_daemon_url.is_none() {
            anyhow::bail!(
                "HTREE_LOCAL_DAEMON_ONLY requires a running local htree daemon at {}",
                config.server.bind_address
            );
        }

        // Create BlossomClient (needs keys for upload auth) from the resolved
        // config passed by the helper instead of reloading defaults from disk.
        let blossom_keys = keys.clone().unwrap_or_else(Keys::generate);
        let mut read_servers = if local_daemon_only {
            vec![local_daemon_url.clone().expect("checked above")]
        } else {
            config.blossom.all_read_servers()
        };
        if let Some(local_url) = detected_local_daemon {
            if !read_servers.iter().any(|server| server == &local_url) {
                read_servers.insert(0, local_url);
            }
        }
        let write_servers = if local_daemon_only {
            vec![local_daemon_url.clone().expect("checked above")]
        } else {
            config.blossom.all_write_servers()
        };
        let blossom = BlossomClient::new_empty(blossom_keys)
            .with_read_servers(read_servers)
            .with_write_servers(write_servers)
            .with_timeout(Duration::from_secs(120));

        tracing::info!(
            "BlossomClient created with read_servers: {:?}, write_servers: {:?}",
            blossom.read_servers(),
            blossom.write_servers()
        );

        let relays = if local_daemon_only {
            Vec::new()
        } else {
            hashtree_config::resolve_relays(
                &config.nostr.relays,
                Some(config.server.bind_address.as_str()),
            )
        };

        let root_lookup =
            root_lookup::RootLookup::new(config, local_daemon_url.clone(), local_daemon_only);
        let daemon_http = reqwest::Client::new();
        Ok(Self {
            pubkey: pubkey.to_string(),
            keys,
            relays,
            blossom,
            cached_refs: HashMap::new(),
            cached_root_hash: HashMap::new(),
            cached_encryption_key: HashMap::new(),
            cached_object_format: HashMap::new(),
            cached_root_source: HashMap::new(),
            cached_root_created_at: HashMap::new(),
            url_secret,
            is_private,
            local_daemon_url,
            local_daemon_only,
            discover_author_servers: config.blossom.discover_author_servers,
            discover_own_servers: config.blossom.discover_own_servers,
            allow_loopback_author_blossom_servers: std::env::var(
                "HTREE_ALLOW_LOOPBACK_BLOSSOM_LIST",
            )
            .ok()
            .is_some_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            }),
            daemon_http,
            root_lookup,
            #[cfg(test)]
            forced_fetch_refs_results: std::collections::VecDeque::new(),
        })
    }

    /// Resolve effective write servers for pushes: configured write servers merged with the
    /// signing identity's own BUD-03 kind 10063 Blossom servers when enabled.
    pub async fn resolve_write_servers_for_push(&self) -> Vec<String> {
        let configured = self.blossom.write_servers().to_vec();
        if !self.discover_own_servers || self.local_daemon_only || self.relays.is_empty() {
            return configured;
        }
        let Some(keys) = self.keys.as_ref() else {
            return configured;
        };
        let signer = keys.public_key();
        let filter = blossom_server_list_filter(signer);
        let events = match self
            .root_lookup
            .query_with_extra_filter(filter, None, &self.relays, Duration::from_secs(2))
            .await
        {
            Ok((events, _)) => events,
            Err(err) => {
                debug!("Skipping own BUD-03 kind 10063 write-server lookup: {err}");
                return configured;
            }
        };
        let own_servers = select_latest_author_blossom_servers(
            events.iter(),
            &signer,
            self.allow_loopback_author_blossom_servers,
        );
        merge_write_blossom_servers(&configured, &own_servers)
    }

    #[cfg(test)]
    pub(crate) fn force_fetch_refs_error_for_test(&mut self, message: impl Into<String>) {
        self.forced_fetch_refs_results
            .push_back(Err(message.into()));
    }

    #[cfg(test)]
    pub(crate) fn force_fetch_refs_success_for_test(
        &mut self,
        refs: HashMap<String, String>,
        root_hash: Option<String>,
        encryption_key: Option<ObjectKey>,
    ) {
        self.forced_fetch_refs_results
            .push_back(Ok((refs, root_hash, encryption_key)));
    }

    #[cfg(test)]
    pub(crate) fn cache_root_for_test(
        &mut self,
        repo_name: &str,
        root_hash: String,
        encryption_key: Option<ObjectKey>,
    ) {
        self.cached_root_hash
            .insert(repo_name.to_string(), root_hash);
        if let Some(key) = encryption_key {
            self.cached_encryption_key
                .insert(repo_name.to_string(), key);
        } else {
            self.cached_encryption_key.remove(repo_name);
        }
        self.cached_root_source
            .insert(repo_name.to_string(), RootResolveSource::NostrEvent);
    }

    #[cfg(test)]
    fn pop_forced_fetch_refs_result(&mut self, repo_name: &str) -> Option<Result<FetchedRefs>> {
        self.forced_fetch_refs_results
            .pop_front()
            .map(|result| match result {
                Ok((refs, root_hash, encryption_key)) => {
                    if let Some(root) = &root_hash {
                        self.cached_root_hash
                            .insert(repo_name.to_string(), root.clone());
                    } else {
                        self.cached_root_hash.remove(repo_name);
                    }
                    if let Some(key) = encryption_key {
                        self.cached_encryption_key
                            .insert(repo_name.to_string(), key);
                    } else {
                        self.cached_encryption_key.remove(repo_name);
                    }
                    self.cached_root_source
                        .insert(repo_name.to_string(), RootResolveSource::NostrEvent);
                    self.cached_root_created_at.remove(repo_name);
                    self.cached_refs.insert(repo_name.to_string(), refs.clone());
                    Ok((refs, root_hash, encryption_key))
                }
                Err(message) => Err(anyhow::anyhow!(message)),
            })
    }

    fn format_repo_author(pubkey_hex: &str) -> String {
        PublicKey::from_hex(pubkey_hex)
            .ok()
            .and_then(|pk| pk.to_bech32().ok())
            .unwrap_or_else(|| pubkey_hex.to_string())
    }

    fn daemon_pubkey_identifier(&self) -> String {
        Self::format_repo_author(&self.pubkey)
    }

    /// Check if we can sign (have secret key for this pubkey)
    #[allow(dead_code)]
    pub fn can_sign(&self) -> bool {
        self.keys.is_some()
    }

    pub fn list_repos(&self) -> Result<Vec<String>> {
        block_on_result(self.list_repos_async())
    }

    pub async fn list_repos_async(&self) -> Result<Vec<String>> {
        let author = PublicKey::from_hex(&self.pubkey)
            .map_err(|e| anyhow::anyhow!("Invalid pubkey: {}", e))?;
        let events = nip34::query_relays_concurrent(
            &self.relays,
            vec![build_git_repo_list_filter(author)],
            nip34::DEFAULT_RELAY_QUERY_TIMEOUT,
        )
        .await
        .context("Failed to fetch git repo events from relays")?;

        Ok(list_git_repo_announcements(&events)
            .into_iter()
            .map(|repo| repo.repo_name)
            .collect())
    }

    /// Fetch refs for a repository from nostr
    /// Returns refs parsed from the hashtree at the root hash
    pub fn fetch_refs(&mut self, repo_name: &str) -> Result<HashMap<String, String>> {
        #[cfg(test)]
        if let Some(result) = self.pop_forced_fetch_refs_result(repo_name) {
            let (refs, _, _) = result?;
            return Ok(refs);
        }

        let (refs, _, _) = self.fetch_refs_with_timeout(repo_name, 10)?;
        Ok(refs)
    }

    /// Fetch refs with a quick timeout (3s) for push operations
    /// Returns empty if timeout - allows push to proceed
    #[allow(dead_code)]
    pub fn fetch_refs_quick(&mut self, repo_name: &str) -> Result<HashMap<String, String>> {
        let (refs, _, _) = self.fetch_refs_with_timeout(repo_name, 3)?;
        Ok(refs)
    }

    /// Fetch refs and root hash info from nostr
    /// Returns (refs, root_hash, encryption_key)
    #[allow(dead_code)]
    pub fn fetch_refs_with_root(&mut self, repo_name: &str) -> Result<FetchedRefs> {
        #[cfg(test)]
        if let Some(result) = self.pop_forced_fetch_refs_result(repo_name) {
            return result;
        }

        self.fetch_refs_with_timeout(repo_name, 10)
    }

    pub(crate) fn fetch_refs_with_root_fresh(
        &mut self,
        repo_name: &str,
        allow_local_daemon: bool,
    ) -> Result<FetchedRefs> {
        #[cfg(test)]
        if let Some(result) = self.pop_forced_fetch_refs_result(repo_name) {
            return result;
        }

        self.clear_cached_remote_state(repo_name);
        self.fetch_refs_with_timeout_uncached(repo_name, 10, allow_local_daemon)
    }

    pub(crate) fn refetch_refs_without_local_daemon(
        &mut self,
        repo_name: &str,
        timeout_secs: u64,
    ) -> Result<FetchedRefs> {
        self.clear_cached_remote_state(repo_name);
        self.fetch_refs_with_timeout_uncached(repo_name, timeout_secs, false)
    }

    pub(crate) fn has_cached_refs(&self, repo_name: &str) -> bool {
        self.cached_refs.contains_key(repo_name)
    }

    pub(crate) fn get_cached_root_created_at(&self, repo_name: &str) -> Option<u64> {
        self.cached_root_created_at.get(repo_name).copied()
    }

    pub(crate) fn clear_cached_remote_state(&mut self, repo_name: &str) {
        self.cached_refs.remove(repo_name);
        self.cached_root_hash.remove(repo_name);
        self.cached_encryption_key.remove(repo_name);
        self.cached_object_format.remove(repo_name);
        self.cached_root_source.remove(repo_name);
        self.cached_root_created_at.remove(repo_name);
    }

    pub(crate) fn record_published_remote_state(
        &mut self,
        repo_name: &str,
        refs: HashMap<String, String>,
        root_hash: String,
        encryption_key: Option<ObjectKey>,
        created_at: Option<u64>,
    ) {
        self.cached_refs.insert(repo_name.to_string(), refs);
        self.cached_root_hash
            .insert(repo_name.to_string(), root_hash);
        if let Some(key) = encryption_key {
            self.cached_encryption_key
                .insert(repo_name.to_string(), key);
        } else {
            self.cached_encryption_key.remove(repo_name);
        }
        self.cached_root_source
            .insert(repo_name.to_string(), RootResolveSource::NostrEvent);
        if let Some(ts) = created_at {
            self.cached_root_created_at
                .insert(repo_name.to_string(), ts);
        } else {
            self.cached_root_created_at.remove(repo_name);
        }
    }

    fn cache_resolved_root(&mut self, repo_name: &str, resolved: &ResolvedRoot) {
        if let Some(ref root) = resolved.root_hash {
            self.cached_root_hash
                .insert(repo_name.to_string(), root.clone());
        } else {
            self.cached_root_hash.remove(repo_name);
        }

        if let Some(key) = resolved.encryption_key {
            self.cached_encryption_key
                .insert(repo_name.to_string(), key);
        } else {
            self.cached_encryption_key.remove(repo_name);
        }

        if let Some(source) = resolved.source {
            self.cached_root_source
                .insert(repo_name.to_string(), source);
        } else {
            self.cached_root_source.remove(repo_name);
        }

        if let Some(ts) = resolved.event_created_at {
            self.cached_root_created_at
                .insert(repo_name.to_string(), ts);
        } else {
            self.cached_root_created_at.remove(repo_name);
        }
    }

    /// Fetch refs with configurable timeout
    fn fetch_refs_with_timeout(
        &mut self,
        repo_name: &str,
        timeout_secs: u64,
    ) -> Result<FetchedRefs> {
        debug!(
            "Fetching refs for {} from {} (timeout {}s)",
            repo_name, self.pubkey, timeout_secs
        );

        // Check cache first
        if let Some(refs) = self.cached_refs.get(repo_name) {
            let root = self.cached_root_hash.get(repo_name).cloned();
            let key = self.cached_encryption_key.get(repo_name).cloned();
            return Ok((refs.clone(), root, key));
        }

        self.fetch_refs_with_timeout_uncached(repo_name, timeout_secs, true)
    }

    fn fetch_refs_with_timeout_uncached(
        &mut self,
        repo_name: &str,
        timeout_secs: u64,
        allow_local_daemon: bool,
    ) -> Result<FetchedRefs> {
        let resolved = block_on_result(self.resolve_root_async_with_timeout(
            repo_name,
            timeout_secs,
            allow_local_daemon,
        ))?;

        if self.discover_author_servers
            && !self.local_daemon_only
            && !resolved.author_blossom_servers.is_empty()
        {
            let merged = merge_read_blossom_servers(
                self.blossom.read_servers(),
                &resolved.author_blossom_servers,
            );
            if merged != self.blossom.read_servers() {
                tracing::info!(
                    "Merged author BUD-03 read_servers for {}: {:?}",
                    repo_name,
                    resolved.author_blossom_servers
                );
                self.blossom = self.blossom.clone().with_read_servers(merged);
            }
        }

        match self.fetch_refs_for_resolved_root(repo_name, &resolved) {
            Ok(fetched) => Ok(fetched),
            Err(err)
                if resolved.source == Some(RootResolveSource::LocalDaemon)
                    && allow_local_daemon
                    && self.local_daemon_only =>
            {
                Err(err).with_context(|| {
                    format!(
                        "local-daemon-only fetch for {repo_name} failed; relay/Blossom fallback disabled"
                    )
                })
            }
            Err(err)
                if resolved.source == Some(RootResolveSource::LocalDaemon)
                    && allow_local_daemon
                    && !self.local_daemon_only =>
            {
                warn!(
                    "Local daemon root for {} could not be read as a valid git tree: {}. Retrying via relays.",
                    repo_name, err
                );
                self.clear_cached_remote_state(repo_name);
                self.fetch_refs_with_timeout_uncached(repo_name, timeout_secs, false)
            }
            Err(err) => Err(err),
        }
    }

    fn fetch_refs_for_resolved_root(
        &mut self,
        repo_name: &str,
        resolved: &ResolvedRoot,
    ) -> Result<FetchedRefs> {
        if resolved.source != Some(RootResolveSource::LocalDaemon) {
            self.cache_resolved_root(repo_name, resolved);
        }

        let (refs, object_format) = if let Some(ref root) = resolved.root_hash {
            block_on_result(
                self.fetch_refs_and_format_from_hashtree(root, resolved.encryption_key.as_ref()),
            )?
        } else {
            (HashMap::new(), None)
        };

        self.cache_resolved_root(repo_name, resolved);
        self.cached_refs.insert(repo_name.to_string(), refs.clone());
        if let Some(format) = object_format {
            self.cached_object_format
                .insert(repo_name.to_string(), format);
        } else {
            self.cached_object_format.remove(repo_name);
        }
        Ok((refs, resolved.root_hash.clone(), resolved.encryption_key))
    }

    fn parse_root_event_data_from_event(event: &Event) -> RootEventData {
        let root_hash = event
            .tags
            .iter()
            .find(|t| t.as_slice().len() >= 2 && t.as_slice()[0].as_str() == "hash")
            .map(|t| t.as_slice()[1].to_string())
            .unwrap_or_else(|| event.content.to_string());

        // A public key tag must never hide a restricted marker, even a
        // malformed one. Preserve the order of the protected tags themselves.
        let key_tag = event
            .tags
            .iter()
            .find(|tag| {
                matches!(
                    tag.as_slice()[0].as_str(),
                    "selfEncryptedKey" | "encryptedKey"
                )
            })
            .or_else(|| event.tags.iter().find(|tag| tag.as_slice()[0] == "key"));
        let key_tag_name = key_tag.map(|tag| tag.as_slice()[0].clone());
        let value = key_tag.and_then(|tag| tag.content()).map(str::to_owned);
        let (encryption_key, self_encrypted_ciphertext) =
            if key_tag_name.as_deref() == Some("selfEncryptedKey") {
                (None, value)
            } else {
                (value, None)
            };
        let key_id = event
            .tags
            .iter()
            .map(|t| t.as_slice())
            .find(|t| t.len() >= 2 && t[0] == "keyId")
            .map(|t| t[1].to_string());

        RootEventData {
            root_hash,
            encryption_key,
            key_tag_name,
            key_id,
            self_encrypted_ciphertext,
            source: RootResolveSource::NostrEvent,
            daemon_source: None,
            event_created_at: Some(event.created_at.as_secs()),
            event_id: Some(event.id.to_hex()),
        }
    }

    fn parse_daemon_response_to_root_data(
        response: DaemonResolveResponse,
    ) -> Option<RootEventData> {
        let parsed_cid = response.cid.as_deref().and_then(|cid| Cid::parse(cid).ok());
        let daemon_source = response.source.clone();
        let event_created_at = response.created_at;
        let event_id = response.event_id.clone();
        let root_hash = response
            .hash
            .or_else(|| parsed_cid.as_ref().map(|cid| hex::encode(cid.hash)))?;
        if root_hash.is_empty() {
            return None;
        }

        let mut data = RootEventData {
            root_hash,
            encryption_key: parsed_cid.and_then(|cid| cid.key.map(|key| key.to_hex())),
            key_tag_name: None,
            key_id: None,
            self_encrypted_ciphertext: None,
            source: RootResolveSource::LocalDaemon,
            daemon_source,
            event_created_at,
            event_id,
        };

        if let Some(ciphertext) = response.self_encrypted_key {
            data.key_tag_name = Some("selfEncryptedKey".to_string());
            data.self_encrypted_ciphertext = Some(ciphertext);
            return Some(data);
        }

        let (tag_name, tag_value) = if let Some(v) = response.encrypted_key {
            ("encryptedKey", v)
        } else if let Some(v) = response.key {
            ("key", v)
        } else {
            return Some(data);
        };

        data.encryption_key = Some(tag_value);
        data.key_tag_name = Some(tag_name.to_string());

        Some(data)
    }

    async fn fetch_root_from_local_daemon(
        &self,
        repo_name: &str,
        timeout: Duration,
    ) -> Option<RootEventData> {
        let base = self.local_daemon_url.as_ref()?;
        let pubkey = self.daemon_pubkey_identifier();
        let refresh = if self.local_daemon_only {
            ""
        } else {
            "?refresh=1"
        };
        let url = format!(
            "{}/api/nostr/resolve/{}/{}{}",
            base.trim_end_matches('/'),
            pubkey,
            repo_name,
            refresh,
        );

        let response = self
            .daemon_http
            .get(&url)
            .timeout(timeout)
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }

        let payload: DaemonResolveResponse = response.json().await.ok()?;
        let source = payload
            .source
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        let parsed = Self::parse_daemon_response_to_root_data(payload)?;
        debug!(
            "Resolved repo {} via local daemon source={}",
            repo_name, source
        );
        Some(parsed)
    }

    fn daemon_root_needs_relay_confirmation(data: &RootEventData) -> bool {
        if data.source != RootResolveSource::LocalDaemon {
            return false;
        }

        !matches!(data.daemon_source.as_deref(), Some("nostr-relay" | "nostr"))
    }

    fn root_event_is_newer(left: &RootEventData, right: &RootEventData) -> bool {
        match (left.event_created_at, right.event_created_at) {
            (Some(left_time), Some(right_time)) => {
                (left_time, left.event_id.as_deref().unwrap_or(""))
                    > (right_time, right.event_id.as_deref().unwrap_or(""))
            }
            (Some(_), None) => true,
            _ => false,
        }
    }

    fn choose_newer_root_data(fallback: RootEventData, relay: RootEventData) -> RootEventData {
        if Self::root_event_is_newer(&fallback, &relay) {
            fallback
        } else {
            relay
        }
    }

    async fn cache_public_root_in_local_daemon(
        &self,
        repo_name: &str,
        root_hash: &str,
        encryption_key: Option<(&[u8], bool, bool)>,
    ) {
        let Some(base) = self.local_daemon_url.as_ref() else {
            return;
        };

        match encryption_key {
            Some((_key, false, false)) => {}
            Some((_key, _is_link_visible, _is_self_private)) => return,
            None => {}
        }

        let url = format!("{}/api/cache-tree-root", base.trim_end_matches('/'));
        let pubkey = self.daemon_pubkey_identifier();
        let payload = serde_json::json!({
            "npub": pubkey,
            "treeName": repo_name,
            "hash": root_hash,
            "visibility": "public",
        });

        match self
            .daemon_http
            .post(url)
            .timeout(Duration::from_secs(2))
            .json(&payload)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                debug!("Cached repo root for {} in local daemon", repo_name);
            }
            Ok(response) => {
                debug!(
                    "Local daemon root cache returned status {} for {}",
                    response.status(),
                    repo_name
                );
            }
            Err(err) => {
                debug!("Could not cache repo root in local daemon: {}", err);
            }
        }
    }

    async fn resolve_root_async_with_timeout(
        &self,
        repo_name: &str,
        timeout_secs: u64,
        allow_local_daemon: bool,
    ) -> Result<ResolvedRoot> {
        // The daemon gathers verified observations for its own bounded window. In local-only
        // mode the HTTP client must outlive that window; Nostr EOSE is not a completeness signal.
        let local_daemon_timeout = local_daemon_query_timeout(timeout_secs, self.local_daemon_only);
        if self.local_daemon_only {
            if !allow_local_daemon {
                anyhow::bail!(
                    "local-daemon-only root lookup for {repo_name} failed; relay fallback disabled"
                );
            }
            let root_data = self
                .fetch_root_from_local_daemon(repo_name, local_daemon_timeout)
                .await
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "local-daemon-only root lookup returned no root for {repo_name}; relay fallback disabled"
                    )
                })?;
            return self.finish_resolved_root(repo_name, root_data, Vec::new());
        }

        let author = PublicKey::from_hex(&self.pubkey)
            .map_err(|e| anyhow::anyhow!("Invalid pubkey: {}", e))?;
        let filter = build_repo_event_filter(author, repo_name);
        let author_blossom_filter = self
            .discover_author_servers
            .then(|| blossom_server_list_filter(author));
        // Preserve the caller's observation window past EOSE. The blob resolver's
        // shorter resolve_window is unrelated to how long signed roots may arrive.
        let (query_window, retry_delay) = root_query_window(timeout_secs);
        let mut root_data = None;
        let mut daemon_fallback = None;
        let mut query_error = None;
        let mut author_blossom_events = Vec::new();
        for attempt in 0..2 {
            if allow_local_daemon {
                if let Some(data) = self
                    .fetch_root_from_local_daemon(repo_name, local_daemon_timeout)
                    .await
                {
                    if Self::daemon_root_needs_relay_confirmation(&data) {
                        daemon_fallback = Some(data);
                    } else {
                        let local_latest = self
                            .root_lookup
                            .query_local_cache(filter.clone())
                            .await
                            .and_then(|events| {
                                pick_latest_repo_event(events.iter(), repo_name)
                                    .map(Self::parse_root_event_data_from_event)
                            });
                        root_data = Some(match local_latest {
                            Some(local) => Self::choose_newer_root_data(local, data),
                            None => data,
                        });
                        break;
                    }
                }
            }
            match self
                .root_lookup
                .query_with_extra_filter(
                    filter.clone(),
                    author_blossom_filter.clone(),
                    &self.relays,
                    query_window,
                )
                .await
            {
                Ok((events, extra_blossom_events)) => {
                    author_blossom_events.extend(extra_blossom_events);
                    if let Some(event) = pick_latest_repo_event(events.iter(), repo_name) {
                        let observed = Self::parse_root_event_data_from_event(event);
                        root_data = Some(match daemon_fallback.take() {
                            Some(fallback) => Self::choose_newer_root_data(fallback, observed),
                            None => observed,
                        });
                        break;
                    }
                }
                Err(error) => {
                    warn!(%error, "Repository root observation incomplete");
                    query_error = Some(error);
                }
            }
            if attempt == 0 && !self.relays.is_empty() {
                tokio::time::sleep(retry_delay).await;
            }
        }
        if root_data.is_none() {
            root_data = daemon_fallback;
        }
        if root_data.is_none() {
            if let Some(error) = query_error {
                return Err(error);
            }
        }

        let root_data = match root_data {
            Some(data) => data,
            None => {
                return Err(RootNotObserved {
                    repo_name: repo_name.to_string(),
                    author: Self::format_repo_author(&self.pubkey),
                }
                .into());
            }
        };

        let author_blossom_servers = if self.discover_author_servers {
            select_latest_author_blossom_servers(
                author_blossom_events.iter(),
                &author,
                self.allow_loopback_author_blossom_servers,
            )
        } else {
            Vec::new()
        };

        self.finish_resolved_root(repo_name, root_data, author_blossom_servers)
    }

    fn finish_resolved_root(
        &self,
        repo_name: &str,
        root_data: RootEventData,
        author_blossom_servers: Vec<String>,
    ) -> Result<ResolvedRoot> {
        let root_hash = root_data.root_hash;

        let encryption_key = root_data.encryption_key;
        let key_tag_name = root_data.key_tag_name;
        let self_encrypted_ciphertext = root_data.self_encrypted_ciphertext;
        let root_source = root_data.source;
        let event_created_at = root_data.event_created_at;

        // Process encryption key based on tag type
        let unmasked_key = match key_tag_name.as_deref() {
            Some("encryptedKey") => {
                let access = RestrictedRootAccess(
                    "This repo is link-visible and requires the correct secret key. Use the original #k=<secret> URL.",
                );
                let secret = self.url_secret.context(access)?;
                let invalid = RestrictedRootAccess(
                    "Cannot open link-visible repo. Check the original #k=<secret> URL.",
                );
                let masked = encryption_key.context(invalid)?;
                let bytes = hex::decode(masked).context(invalid)?;
                Some(
                    secret
                        .unmask(&bytes, root_data.key_id.as_deref())
                        .context(invalid)?,
                )
            }
            Some("selfEncryptedKey") => {
                if !self.is_private {
                    return Err(RestrictedRootAccess(
                        "This repo is private (author-only). Use the repository URL ending in #private.",
                    ).into());
                }
                let keys = self.keys.as_ref().context(RestrictedRootAccess(
                    "Cannot access this private repo without the owner's secret key.",
                ))?;
                let ciphertext = self_encrypted_ciphertext.context(RestrictedRootAccess(
                    "Private repo has an invalid selfEncryptedKey tag.",
                ))?;
                let invalid =
                    RestrictedRootAccess("Failed to decrypt private repo. Check the owner's key.");
                let key_hex = nip44::decrypt(keys.secret_key(), &keys.public_key(), &ciphertext)
                    .context(invalid)?;
                Some(ObjectKey::from_hex(&key_hex).context(invalid)?)
            }
            Some("key") | None => {
                // Public: use key directly
                encryption_key
                    .as_deref()
                    .map(ObjectKey::from_hex)
                    .transpose()?
            }
            Some(other) => {
                warn!("Unknown key tag type: {}", other);
                encryption_key
                    .as_deref()
                    .map(ObjectKey::from_hex)
                    .transpose()?
            }
        };

        if root_hash.is_empty() {
            debug!("Empty root hash in event");
            return Ok(ResolvedRoot {
                root_hash: None,
                encryption_key: None,
                source: None,
                event_created_at,
                author_blossom_servers,
            });
        }

        info!(
            "Found root hash {} for {} (encrypted: {}, link_visible: {})",
            &root_hash[..12.min(root_hash.len())],
            repo_name,
            unmasked_key.is_some(),
            self.url_secret.is_some()
        );

        Ok(ResolvedRoot {
            root_hash: Some(root_hash),
            encryption_key: unmasked_key,
            source: Some(root_source),
            event_created_at,
            author_blossom_servers,
        })
    }

    /// Decrypt data if encryption key is provided, then decode as tree node
    fn decrypt_and_decode(&self, data: &[u8], key: Option<&ObjectKey>) -> Result<TreeNode> {
        let decrypted_data: Vec<u8>;
        let data_to_decode = if let Some(k) = key {
            decrypted_data = decrypt_object(data, k).context("Decryption failed")?;
            &decrypted_data
        } else {
            data
        };

        decode_tree_node(data_to_decode).context("Failed to decode tree node")
    }

    /// The entries of a directory node. A directory with more entries than
    /// one node holds is split over internal fanout nodes, whose links have no
    /// entry name; follow those so every entry is listed. `label` names the
    /// directory in errors, matching the messages for its top node so that a
    /// missing fanout node is treated like a missing root or .git directory.
    async fn directory_entries(
        &self,
        label: &str,
        node: TreeNode,
        preloaded: &mut HashMap<[u8; 32], Vec<u8>>,
        batch_supported: &mut bool,
    ) -> Result<Vec<hashtree_core::Link>> {
        let mut entries = Vec::new();
        let mut level = vec![node];
        while !level.is_empty() {
            let mut internal = Vec::new();
            for node in &level {
                for link in &node.links {
                    if is_internal_directory_link(node, link) {
                        internal.push((link.hash, link.key));
                    } else {
                        entries.push(link.clone());
                    }
                }
            }
            let missing: Vec<[u8; 32]> = internal
                .iter()
                .map(|(hash, _)| *hash)
                .filter(|hash| !preloaded.contains_key(hash))
                .collect();
            if !missing.is_empty() {
                let fetched = self.download_blobs_batched(&missing, batch_supported).await;
                preloaded.extend(fetched);
            }
            level = Vec::with_capacity(internal.len());
            for (hash, key) in internal {
                let hex_hash = hex::encode(hash);
                let data = match preloaded.remove(&hash) {
                    Some(data) => data,
                    None => self.blossom.download(&hex_hash).await.map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to download {label} fanout node ({}): {e}",
                            &hex_hash[..12]
                        )
                    })?,
                };
                level.push(
                    self.decrypt_and_decode(&data, key.as_ref())
                        .with_context(|| {
                            format!("Failed to decode {label} fanout node {}", &hex_hash[..12])
                        })?,
                );
            }
        }
        Ok(entries)
    }

    /// Fetch git refs from hashtree structure
    /// Structure: root -> .git/ -> refs/ -> heads/main -> <sha>
    #[cfg(test)]
    pub(crate) async fn fetch_refs_from_hashtree(
        &self,
        root_hash: &str,
        encryption_key: Option<&ObjectKey>,
    ) -> Result<HashMap<String, String>> {
        let (refs, _) = self
            .fetch_refs_and_format_from_hashtree(root_hash, encryption_key)
            .await?;
        Ok(refs)
    }

    pub(crate) async fn fetch_refs_and_format_from_hashtree(
        &self,
        root_hash: &str,
        encryption_key: Option<&ObjectKey>,
    ) -> Result<(
        HashMap<String, String>,
        Option<crate::git::object::ObjectFormat>,
    )> {
        let mut refs = HashMap::new();
        debug!(
            "fetch_refs_from_hashtree: downloading root {}",
            &root_hash[..12]
        );

        // Download root directory from Blossom - propagate errors properly
        let root_data = match self.blossom.download(root_hash).await {
            Ok(data) => {
                debug!("Downloaded {} bytes from blossom", data.len());
                data
            }
            Err(e) => {
                anyhow::bail!(
                    "Failed to download root hash {}: {}",
                    &root_hash[..12.min(root_hash.len())],
                    e
                );
            }
        };

        // Parse root as directory node (decrypt if needed)
        let root_node = self
            .decrypt_and_decode(&root_data, encryption_key)
            .with_context(|| {
                format!(
                    "Failed to decode root node {} (encrypted: {})",
                    &root_hash[..12.min(root_hash.len())],
                    encryption_key.is_some()
                )
            })?;
        debug!("Decoded root node with {} links", root_node.links.len());

        let mut batch_supported = true;
        let mut preloaded: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
        let root_entries = self
            .directory_entries("root hash", root_node, &mut preloaded, &mut batch_supported)
            .await?;

        // Find .git directory
        debug!("Root has {} entries", root_entries.len());
        let git_link = root_entries
            .iter()
            .find(|l| l.name.as_deref() == Some(".git"));
        let (git_hash, git_key) = match git_link {
            Some(link) => {
                debug!("Found .git link with key: {}", link.key.is_some());
                (hex::encode(link.hash), link.key)
            }
            None => {
                debug!("No .git directory in hashtree root");
                return Ok((refs, None));
            }
        };

        // Download .git directory
        let git_data = match self.blossom.download(&git_hash).await {
            Ok(data) => data,
            Err(e) => {
                anyhow::bail!(
                    "Failed to download .git directory ({}): {}",
                    &git_hash[..12],
                    e
                );
            }
        };

        let git_node = self
            .decrypt_and_decode(&git_data, git_key.as_ref())
            .with_context(|| {
                format!(
                    "Failed to decode .git directory {} (encrypted: {})",
                    &git_hash[..12.min(git_hash.len())],
                    git_key.is_some()
                )
            })?;
        let git_entries = self
            .directory_entries(
                ".git directory",
                git_node,
                &mut preloaded,
                &mut batch_supported,
            )
            .await?;
        debug!(
            "Decoded .git directory with {} entries: {:?}",
            git_entries.len(),
            git_entries
                .iter()
                .map(|l| l.name.as_deref())
                .collect::<Vec<_>>()
        );

        // Find refs, optional HEAD, and optional config in .git directory and fetch together.
        let refs_link = git_entries
            .iter()
            .find(|l| l.name.as_deref() == Some("refs"));
        let head_link = git_entries
            .iter()
            .find(|l| l.name.as_deref() == Some("HEAD"));
        let config_link = git_entries
            .iter()
            .find(|l| l.name.as_deref() == Some("config") && l.link_type != LinkType::Dir);

        let mut initial_hashes = Vec::new();
        if let Some(refs_link) = refs_link {
            initial_hashes.push(refs_link.hash);
        }
        if let Some(head) = head_link {
            initial_hashes.push(head.hash);
        }
        if let Some(cfg) = config_link {
            initial_hashes.push(cfg.hash);
        }
        let mut initial_blobs = self
            .download_blobs_batched(&initial_hashes, &mut batch_supported)
            .await;

        let config_format = if let Some(config_link) = config_link {
            let config_hash = hex::encode(config_link.hash);
            let config_data =
                match initial_blobs.remove(&config_link.hash) {
                    Some(data) => data,
                    None => self.blossom.download(&config_hash).await.with_context(|| {
                        format!("Failed to download config {}", &config_hash[..12])
                    })?,
                };
            let config_text = if let Some(k) = config_link.key.as_ref() {
                let decrypted = decrypt_object(&config_data, k)
                    .with_context(|| format!("Failed to decrypt config {}", &config_hash[..12]))?;
                String::from_utf8_lossy(&decrypted).into_owned()
            } else {
                String::from_utf8_lossy(&config_data).into_owned()
            };
            Some(
                crate::git::object::ObjectFormat::parse_git_config(&config_text)
                    .context("Failed to parse remote .git/config objectFormat")?,
            )
        } else {
            None
        };

        let Some(refs_link) = refs_link else {
            debug!("No refs directory in .git");
            return Ok((refs, config_format));
        };

        if let Some(head_link) = head_link {
            let head_hash = hex::encode(head_link.hash);
            let head_data = match initial_blobs.remove(&head_link.hash) {
                Some(data) => data,
                None => self
                    .blossom
                    .download(&head_hash)
                    .await
                    .with_context(|| format!("Failed to download HEAD {}", &head_hash[..12]))?,
            };
            let head_content = if let Some(k) = head_link.key.as_ref() {
                let decrypted = decrypt_object(&head_data, k)
                    .with_context(|| format!("Failed to decrypt HEAD {}", &head_hash[..12]))?;
                String::from_utf8_lossy(&decrypted).trim().to_string()
            } else {
                String::from_utf8_lossy(&head_data).trim().to_string()
            };
            if is_valid_git_head_value(&head_content) {
                refs.insert("HEAD".to_string(), head_content);
            } else {
                anyhow::bail!("Invalid remote Git HEAD value");
            }
        }

        // Walk refs/ level-by-level (BFS), batch-downloading every level's
        // subtrees and ref leaf blobs in parallel instead of serially.
        let mut dir_queue: Vec<(String, [u8; 32], Option<ObjectKey>)> =
            vec![("refs".to_string(), refs_link.hash, refs_link.key)];
        preloaded.extend(initial_blobs);

        while !dir_queue.is_empty() {
            let missing_dirs: Vec<[u8; 32]> = dir_queue
                .iter()
                .map(|(_, hash, _)| *hash)
                .filter(|h| !preloaded.contains_key(h))
                .collect();
            if !missing_dirs.is_empty() {
                let fetched = self
                    .download_blobs_batched(&missing_dirs, &mut batch_supported)
                    .await;
                preloaded.extend(fetched);
            }

            let mut next_dirs = Vec::new();
            let mut ref_files: Vec<(String, [u8; 32], Option<ObjectKey>)> = Vec::new();

            for (prefix, dir_hash_bytes, dir_key) in std::mem::take(&mut dir_queue) {
                let dir_hash = hex::encode(dir_hash_bytes);
                let dir_data = match preloaded.remove(&dir_hash_bytes) {
                    Some(data) => data,
                    None => self.blossom.download(&dir_hash).await.with_context(|| {
                        format!("Failed to download refs subtree {}", &dir_hash[..12])
                    })?,
                };
                let dir_node = self
                    .decrypt_and_decode(&dir_data, dir_key.as_ref())
                    .with_context(|| {
                        format!(
                            "Failed to decode refs subtree {} (encrypted: {})",
                            &dir_hash[..12.min(dir_hash.len())],
                            dir_key.is_some()
                        )
                    })?;

                let dir_entries = self
                    .directory_entries(
                        "refs subtree",
                        dir_node,
                        &mut preloaded,
                        &mut batch_supported,
                    )
                    .await?;
                for link in dir_entries {
                    let Some(name) = link.name else { continue };
                    if !is_safe_git_ref_segment(&name) {
                        anyhow::bail!("Invalid Git ref path segment: {:?}", name);
                    }
                    let ref_path = format!("{prefix}/{name}");
                    if link.link_type == LinkType::Dir {
                        next_dirs.push((ref_path, link.hash, link.key));
                    } else {
                        ref_files.push((ref_path, link.hash, link.key));
                    }
                }
            }

            // Prefetch next directory level and this level's ref leaves together.
            let mut next_hashes: Vec<[u8; 32]> = next_dirs
                .iter()
                .map(|(_, h, _)| *h)
                .chain(ref_files.iter().map(|(_, h, _)| *h))
                .filter(|h| !preloaded.contains_key(h))
                .collect();
            next_hashes.sort_unstable();
            next_hashes.dedup();
            if !next_hashes.is_empty() {
                let fetched = self
                    .download_blobs_batched(&next_hashes, &mut batch_supported)
                    .await;
                preloaded.extend(fetched);
            }

            for (ref_path, link_hash_bytes, link_key) in ref_files {
                let ref_data = match preloaded.get(&link_hash_bytes) {
                    Some(data) => data.clone(),
                    None => {
                        let link_hash = hex::encode(link_hash_bytes);
                        self.blossom
                            .download(&link_hash)
                            .await
                            .with_context(|| format!("Failed to download ref {}", ref_path))?
                    }
                };
                let sha = if let Some(k) = link_key.as_ref() {
                    let decrypted = decrypt_object(&ref_data, k)
                        .with_context(|| format!("Failed to decrypt ref {}", ref_path))?;
                    String::from_utf8_lossy(&decrypted).trim().to_string()
                } else {
                    String::from_utf8_lossy(&ref_data).trim().to_string()
                };
                if sha.is_empty() {
                    anyhow::bail!("Empty Git ref {}", ref_path);
                }
                if !is_valid_git_ref_target(&sha) {
                    anyhow::bail!("Invalid Git ref target for {}", ref_path);
                }
                debug!("Found ref {} -> {}", ref_path, sha);
                refs.insert(ref_path, sha);
            }

            dir_queue = next_dirs;
        }

        let resolved_format = resolve_remote_object_format(config_format, &refs)?;
        debug!(
            "Found {} refs from hashtree (object-format: {})",
            refs.len(),
            resolved_format
        );
        Ok((refs, Some(resolved_format)))
    }

    async fn download_blobs_batched(
        &self,
        hashes: &[[u8; 32]],
        batch_supported: &mut bool,
    ) -> HashMap<[u8; 32], Vec<u8>> {
        let mut results = HashMap::with_capacity(hashes.len());
        if hashes.is_empty() {
            return results;
        }

        let mut remaining: Vec<[u8; 32]> = Vec::new();
        if *batch_supported && hashes.len() >= 2 {
            for chunk in hashes.chunks(64) {
                if !*batch_supported {
                    remaining.extend_from_slice(chunk);
                    continue;
                }
                let hexes: Vec<String> = chunk.iter().map(hex::encode).collect();
                match self.blossom.download_batch(&hexes).await {
                    Ok(Some(items)) => {
                        for (h, data) in items {
                            results.insert(h, data);
                        }
                        for &h in chunk {
                            if !results.contains_key(&h) {
                                remaining.push(h);
                            }
                        }
                    }
                    Ok(None) | Err(_) => {
                        *batch_supported = false;
                        remaining.extend_from_slice(chunk);
                    }
                }
            }
        } else {
            remaining.extend_from_slice(hashes);
        }

        if !remaining.is_empty() {
            let mut fetches = futures::stream::iter(remaining.into_iter().map(|h| async move {
                let key = hex::encode(h);
                self.blossom.try_download(&key).await.map(|data| (h, data))
            }))
            .buffer_unordered(16);
            while let Some(item) = fetches.next().await {
                if let Some((h, data)) = item {
                    results.insert(h, data);
                }
            }
        }

        results
    }

    /// Update a ref in local cache (will be published with publish_repo)
    #[allow(dead_code)]
    pub fn update_ref(&mut self, repo_name: &str, ref_name: &str, sha: &str) -> Result<()> {
        info!("Updating ref {} -> {} for {}", ref_name, sha, repo_name);

        let refs = self.cached_refs.entry(repo_name.to_string()).or_default();
        refs.insert(ref_name.to_string(), sha.to_string());

        Ok(())
    }

    /// Delete a ref from local cache
    pub fn delete_ref(&mut self, repo_name: &str, ref_name: &str) -> Result<()> {
        info!("Deleting ref {} for {}", ref_name, repo_name);

        if let Some(refs) = self.cached_refs.get_mut(repo_name) {
            refs.remove(ref_name);
        }

        Ok(())
    }

    /// Get cached root hash for a repository
    pub fn get_cached_root_hash(&self, repo_name: &str) -> Option<&String> {
        self.cached_root_hash.get(repo_name)
    }

    /// Get cached encryption key for a repository
    pub fn get_cached_encryption_key(&self, repo_name: &str) -> Option<&ObjectKey> {
        self.cached_encryption_key.get(repo_name)
    }

    /// Get cached remote Git object format (`sha1` or `sha256`)
    pub fn get_cached_object_format(
        &self,
        repo_name: &str,
    ) -> Option<crate::git::object::ObjectFormat> {
        self.cached_object_format.get(repo_name).copied()
    }

    pub(crate) fn cached_root_is_from_local_daemon(&self, repo_name: &str) -> bool {
        self.cached_root_source.get(repo_name) == Some(&RootResolveSource::LocalDaemon)
    }

    pub(crate) fn local_daemon_only(&self) -> bool {
        self.local_daemon_only
    }

    /// Get the Blossom client for direct downloads
    pub fn blossom(&self) -> &BlossomClient {
        &self.blossom
    }

    /// Get the configured relay URLs
    pub fn relay_urls(&self) -> Vec<String> {
        self.relays.clone()
    }

    /// Get the public key (hex)
    #[allow(dead_code)]
    pub fn pubkey(&self) -> &str {
        &self.pubkey
    }

    /// Get the public key as npub bech32
    pub fn npub(&self) -> String {
        PublicKey::from_hex(&self.pubkey)
            .ok()
            .and_then(|pk| pk.to_bech32().ok())
            .unwrap_or_else(|| self.pubkey.clone())
    }

    /// Publish repository to nostr as kind 30064 event
    /// Format:
    ///   kind: 30064
    ///   tags: [["d", repo_name], ["l", "hashtree"], ["hash", root_hash], ["key"|"encryptedKey", encryption_key]]
    ///   content: <merkle-root-hash>
    /// Returns: (npub URL, relay result with connected/failed details)
    /// Private roots use selfEncryptedKey, link-visible roots encryptedKey, and public roots key.
    pub fn publish_repo(
        &self,
        repo_name: &str,
        root_hash: &str,
        encryption_key: Option<(&[u8], bool, bool)>,
    ) -> Result<(String, RelayResult)> {
        self.publish_repo_with_announcement(repo_name, root_hash, encryption_key, None)
    }

    pub fn publish_repo_with_announcement(
        &self,
        repo_name: &str,
        root_hash: &str,
        encryption_key: Option<(&[u8], bool, bool)>,
        repo_announcement: Option<RepoAnnouncementOptions>,
    ) -> Result<(String, RelayResult)> {
        let (npub_url, relay_result, _created_at) = self.publish_repo_with_announcement_checked(
            repo_name,
            root_hash,
            encryption_key,
            repo_announcement,
            None,
        )?;
        Ok((npub_url, relay_result))
    }

    pub(crate) fn publish_repo_with_announcement_checked(
        &self,
        repo_name: &str,
        root_hash: &str,
        encryption_key: Option<(&[u8], bool, bool)>,
        repo_announcement: Option<RepoAnnouncementOptions>,
        expected_base: Option<&ExpectedBaseRoot>,
    ) -> Result<(String, RelayResult, u64)> {
        let keys = self.keys.as_ref().context(format!(
            "Cannot push: no secret key for {}. You can only push to your own repos.",
            &self.pubkey[..16]
        ))?;

        info!(
            "Publishing repo {} with root hash {} (encrypted: {})",
            repo_name,
            root_hash,
            encryption_key.is_some()
        );

        // Create a new multi-threaded runtime for nostr-sdk which spawns background tasks
        block_on_result(async {
            tokio::time::timeout(
                REPO_PUBLISH_TIMEOUT,
                self.publish_repo_async(
                    keys,
                    repo_name,
                    root_hash,
                    encryption_key,
                    repo_announcement,
                    expected_base,
                ),
            )
            .await
            .map_err(|_| anyhow::anyhow!("Repository metadata publication timed out"))?
        })
    }

    async fn publish_repo_async(
        &self,
        keys: &Keys,
        repo_name: &str,
        root_hash: &str,
        encryption_key: Option<(&[u8], bool, bool)>,
        repo_announcement: Option<RepoAnnouncementOptions>,
        expected_base: Option<&ExpectedBaseRoot>,
    ) -> Result<(String, RelayResult, u64)> {
        if self.local_daemon_only {
            return self
                .publish_repo_to_local_daemon(
                    keys,
                    repo_name,
                    root_hash,
                    encryption_key,
                    expected_base,
                )
                .await;
        }

        // Create nostr-sdk client with our keys
        let client = Client::new(keys.clone());

        let configured: Vec<String> = self.relays.clone();
        let mut connected: Vec<String> = Vec::new();
        let mut failed: Vec<String> = Vec::new();

        // Add relays
        for relay in &self.relays {
            if let Err(e) = client.add_relay(relay).await {
                warn!("Failed to add relay {}: {}", relay, e);
                failed.push(relay.clone());
            }
        }

        // Connect to relays - this starts async connection in background
        client.connect().await;

        // Wait for at least one relay to connect (same pattern as fetch)
        if !self.relays.is_empty() {
            let _ = wait_for_any_connected_relay(&client, Duration::from_secs(3)).await;
        }

        let latest_existing = if !self.relays.is_empty() {
            latest_repo_event(
                &client,
                keys.public_key(),
                repo_name,
                Duration::from_secs(2),
            )
            .await
        } else {
            None
        };

        if let Some(ref existing_event) = latest_existing {
            let existing_data = Self::parse_root_event_data_from_event(existing_event);
            if let Err(conflict) = check_expected_base_root(
                repo_name,
                expected_base,
                Some(existing_data.root_hash.as_str()),
                Some(existing_event.created_at.as_secs()),
            ) {
                self.root_lookup.remember_event(existing_event).await;
                let _ = client.disconnect().await;
                return Err(conflict);
            }
        }

        let latest_known_ts = [
            latest_existing.as_ref().map(|event| event.created_at),
            expected_base
                .and_then(|base| base.event_created_at)
                .map(Timestamp::from_secs),
            self.cached_root_created_at
                .get(repo_name)
                .copied()
                .map(Timestamp::from_secs),
        ]
        .into_iter()
        .flatten()
        .max();

        let publish_created_at = next_replaceable_created_at(Timestamp::now(), latest_known_ts);

        // Build event with tags
        let mut tags = vec![
            Tag::custom(TagKind::custom("d"), vec![repo_name.to_string()]),
            Tag::custom(TagKind::custom("l"), vec![LABEL_HASHTREE.to_string()]),
            Tag::custom(TagKind::custom("hash"), vec![root_hash.to_string()]),
        ];

        // Add encryption key if present (required for decryption)
        // Key modes:
        // - selfEncryptedKey: NIP-44 encrypted to self (author-only private)
        // - encryptedKey: XOR masked with URL secret (link-visible)
        // - key: plaintext CHK (public)
        if let Some((key, is_link_visible, is_self_private)) = encryption_key {
            if is_self_private {
                // NIP-44 encrypt to self
                let pubkey = keys.public_key();
                let key_hex = hex::encode(key);
                let encrypted =
                    nip44::encrypt(keys.secret_key(), &pubkey, &key_hex, nip44::Version::V2)
                        .map_err(|e| anyhow::anyhow!("NIP-44 encryption failed: {}", e))?;
                tags.push(Tag::custom(
                    TagKind::custom("selfEncryptedKey"),
                    vec![encrypted],
                ));
            } else if is_link_visible {
                // XOR masked key
                tags.push(Tag::custom(
                    TagKind::custom("encryptedKey"),
                    vec![hex::encode(key)],
                ));
            } else {
                // Public: plaintext CHK
                tags.push(Tag::custom(TagKind::custom("key"), vec![hex::encode(key)]));
            }
        }

        append_repo_discovery_labels(&mut tags, repo_name);

        // Sign the event
        let event = EventBuilder::new(Kind::Custom(KIND_HASHTREE_ROOT), root_hash)
            .tags(tags)
            .custom_created_at(publish_created_at)
            .sign_with_keys(keys)
            .map_err(|e| anyhow::anyhow!("Failed to sign event: {}", e))?;

        let ready_relays = client
            .relays()
            .await
            .into_iter()
            .filter_map(|(url, relay)| relay.is_connected().then_some(url))
            .collect::<Vec<_>>();

        // Send only to relays that connected within the bounded wait above.
        match client.send_event_to(ready_relays, &event).await {
            Ok(output) => {
                // Track which relays confirmed
                for url in output.success.iter() {
                    let url_str = url.to_string();
                    if !connected.contains(&url_str) {
                        connected.push(url_str);
                    }
                }
                // Only mark as failed if we got explicit rejection
                for (url, _err) in output.failed.iter() {
                    let url_str = url.to_string();
                    if !failed.contains(&url_str) && !connected.contains(&url_str) {
                        failed.push(url_str);
                    }
                }
                info!(
                    "Sent event {} to {} relays ({} failed)",
                    output.id(),
                    output.success.len(),
                    output.failed.len()
                );
            }
            Err(e) => {
                warn!("Failed to send event: {}", e);
                // Mark all as failed
                for relay in &self.relays {
                    if !failed.contains(relay) {
                        failed.push(relay.clone());
                    }
                }
            }
        };

        // Build the full htree:// URL with npub
        let npub_url = keys
            .public_key()
            .to_bech32()
            .map(|npub| format!("htree://{}/{}", npub, repo_name))
            .unwrap_or_else(|_| format!("htree://{}/{}", &self.pubkey[..16], repo_name));

        let relay_validation = validate_repo_publish_relays(&configured, &connected);

        if relay_validation.is_ok() && expected_base.is_some() && !connected.is_empty() {
            // Brief settle window so a same-second concurrent writer whose event
            // raced our pre-publish check is visible on the relay, then confirm
            // our published root actually won before reporting success.
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(winner) = latest_repo_event(
                &client,
                keys.public_key(),
                repo_name,
                Duration::from_secs(2),
            )
            .await
            {
                if winner.id != event.id {
                    let winner_data = Self::parse_root_event_data_from_event(&winner);
                    if !winner_data.root_hash.is_empty()
                        && winner_data.root_hash != root_hash
                        && winner.created_at >= publish_created_at
                    {
                        self.root_lookup.remember_event(&winner).await;
                        let _ = client.disconnect().await;
                        return Err(ConcurrentRemoteUpdate {
                            repo_name: repo_name.to_string(),
                            expected: root_hash.to_string(),
                            actual: winner_data.root_hash,
                        }
                        .into());
                    }
                }
            }
        }

        if relay_validation.is_ok() {
            if let Some(repo_announcement) = repo_announcement.as_ref() {
                if let Err(err) = self
                    .publish_repo_announcement_async(keys, repo_name, &npub_url, repo_announcement)
                    .await
                {
                    warn!("Failed to publish NIP-34 repo announcement: {}", err);
                }
            }
        }

        // Disconnect and give time for cleanup
        let _ = client.disconnect().await;
        if expected_base.is_none() || connected.is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        relay_validation?;

        self.root_lookup.remember_event(&event).await;
        self.cache_public_root_in_local_daemon(repo_name, root_hash, encryption_key)
            .await;

        Ok((
            npub_url,
            RelayResult {
                configured,
                connected,
                failed,
            },
            publish_created_at.as_secs(),
        ))
    }

    async fn publish_repo_to_local_daemon(
        &self,
        keys: &Keys,
        repo_name: &str,
        root_hash: &str,
        encryption_key: Option<(&[u8], bool, bool)>,
        expected_base: Option<&ExpectedBaseRoot>,
    ) -> Result<(String, RelayResult, u64)> {
        let existing_root = self
            .fetch_root_from_local_daemon(repo_name, Duration::from_secs(2))
            .await;
        if let Some(ref existing) = existing_root {
            check_expected_base_root(
                repo_name,
                expected_base,
                Some(existing.root_hash.as_str()),
                existing.event_created_at,
            )?;
        }
        let existing_created_at = [
            existing_root
                .and_then(|root| root.event_created_at)
                .map(Timestamp::from_secs),
            expected_base
                .and_then(|base| base.event_created_at)
                .map(Timestamp::from_secs),
            self.cached_root_created_at
                .get(repo_name)
                .copied()
                .map(Timestamp::from_secs),
        ]
        .into_iter()
        .flatten()
        .max();
        let publish_created_at = next_replaceable_created_at(Timestamp::now(), existing_created_at);
        let mut tags = vec![
            Tag::custom(TagKind::custom("d"), vec![repo_name.to_string()]),
            Tag::custom(TagKind::custom("l"), vec![LABEL_HASHTREE.to_string()]),
            Tag::custom(TagKind::custom("hash"), vec![root_hash.to_string()]),
        ];
        if let Some((key, is_link_visible, is_self_private)) = encryption_key {
            if is_self_private {
                let key_hex = hex::encode(key);
                let encrypted = nip44::encrypt(
                    keys.secret_key(),
                    &keys.public_key(),
                    &key_hex,
                    nip44::Version::V2,
                )
                .map_err(|error| anyhow::anyhow!("NIP-44 encryption failed: {error}"))?;
                tags.push(Tag::custom(
                    TagKind::custom("selfEncryptedKey"),
                    vec![encrypted],
                ));
            } else if is_link_visible {
                tags.push(Tag::custom(
                    TagKind::custom("encryptedKey"),
                    vec![hex::encode(key)],
                ));
            } else {
                tags.push(Tag::custom(TagKind::custom("key"), vec![hex::encode(key)]));
            }
        }
        append_repo_discovery_labels(&mut tags, repo_name);
        let event = EventBuilder::new(Kind::Custom(KIND_HASHTREE_ROOT), root_hash)
            .tags(tags)
            .custom_created_at(publish_created_at)
            .sign_with_keys(keys)
            .map_err(|error| anyhow::anyhow!("Failed to sign event: {error}"))?;
        self.publish_event_to_local_daemon(&event).await?;
        self.root_lookup.remember_event(&event).await;

        let npub_url = keys
            .public_key()
            .to_bech32()
            .map(|npub| format!("htree://{npub}/{repo_name}"))
            .unwrap_or_else(|_| format!("htree://{}/{repo_name}", &self.pubkey[..16]));
        Ok((
            npub_url,
            RelayResult {
                configured: Vec::new(),
                connected: Vec::new(),
                failed: Vec::new(),
            },
            publish_created_at.as_secs(),
        ))
    }

    async fn publish_event_to_local_daemon(&self, event: &Event) -> Result<()> {
        let base = self.local_daemon_url.as_ref().ok_or_else(|| {
            anyhow::anyhow!("local-daemon-only publication requires a running htree daemon")
        })?;
        let response = self
            .daemon_http
            .post(format!("{}/api/nostr/events", base.trim_end_matches('/')))
            .timeout(Duration::from_secs(4))
            .json(event)
            .send()
            .await
            .context("local-daemon-only Nostr publication failed")?;
        if !response.status().is_success() {
            let status = response.status();
            let detail = response.text().await.unwrap_or_default();
            anyhow::bail!(
                "local-daemon-only Nostr publication failed with {status}: {detail}; relay fallback disabled"
            );
        }
        Ok(())
    }

    fn build_repo_announcement_tags(
        repo_name: &str,
        clone_url: &str,
        relays: &[String],
        options: &RepoAnnouncementOptions,
    ) -> Vec<Tag> {
        let display_name = options
            .name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(repo_name);
        let clone_urls = merge_clone_urls(&options.extra_clone_urls, clone_url);
        let mut tags = vec![
            Tag::custom(TagKind::custom("d"), vec![repo_name.to_string()]),
            Tag::custom(TagKind::custom("name"), vec![display_name.to_string()]),
        ];
        if !clone_urls.is_empty() {
            tags.push(Tag::custom(TagKind::custom("clone"), clone_urls));
        }

        if let Some(description) = options
            .description
            .as_deref()
            .and_then(crate::helper::repo_metadata::normalize_description)
            .or_else(|| {
                options
                    .inferred_description
                    .as_deref()
                    .and_then(crate::helper::repo_metadata::normalize_description)
            })
        {
            tags.push(Tag::custom(
                TagKind::custom("description"),
                vec![description],
            ));
        }

        if let Some(image) = options
            .image
            .as_deref()
            .and_then(crate::helper::repo_metadata::sanitize_http_url)
        {
            tags.push(Tag::custom(TagKind::custom("image"), vec![image]));
        }

        let mut web_urls = Vec::new();
        if let Some(web_url) = Self::iris_git_web_url_for_htree_clone(clone_url) {
            web_urls.push(web_url);
        }
        for candidate in options
            .homepage
            .iter()
            .chain(options.extra_web_urls.iter())
            .chain(options.inferred_homepage.iter())
        {
            if let Some(clean) = crate::helper::repo_metadata::sanitize_http_url(candidate) {
                if !web_urls.contains(&clean) {
                    web_urls.push(clean);
                }
            }
        }
        for web_url in web_urls {
            tags.push(Tag::custom(TagKind::custom("web"), vec![web_url]));
        }

        let merged_relays = merge_relay_urls(&options.extra_relays, relays);
        if !merged_relays.is_empty() {
            tags.push(Tag::custom(TagKind::custom("relays"), merged_relays));
        }

        if let Some(euc) = options
            .earliest_unique_commit
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            tags.push(Tag::custom(
                TagKind::custom("r"),
                vec![euc.to_string(), "euc".to_string()],
            ));
        }

        let topics = if !options.topics.is_empty() {
            crate::helper::repo_metadata::normalize_topics(&options.topics)
        } else {
            crate::helper::repo_metadata::normalize_topics(&options.inferred_topics)
        };
        for topic in topics {
            tags.push(Tag::custom(TagKind::custom("t"), vec![topic]));
        }

        if options.personal_fork {
            tags.push(Tag::custom(
                TagKind::custom("t"),
                vec!["personal-fork".to_string()],
            ));
        }

        if let Some(forked_from) = options
            .forked_from
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            tags.push(Tag::custom(
                TagKind::custom("forked-from"),
                vec![forked_from.to_string()],
            ));
        }

        if !options.maintainers.is_empty() {
            tags.push(Tag::custom(
                TagKind::custom("maintainers"),
                options.maintainers.clone(),
            ));
        }

        for extra_tag in &options.extra_tags {
            let Some((tag_name, values)) = extra_tag.split_first() else {
                continue;
            };
            if tag_name.is_empty() {
                continue;
            }
            tags.push(Tag::custom(TagKind::custom(tag_name), values.to_vec()));
        }

        tags
    }

    fn iris_git_web_url_for_htree_clone(clone_url: &str) -> Option<String> {
        let raw = clone_url.strip_prefix("htree://")?;
        let path = raw.split('#').next().unwrap_or(raw);
        let (owner, repo_path) = path.split_once('/')?;
        if !owner.starts_with("npub1") || repo_path.is_empty() {
            return None;
        }

        let path = std::iter::once(owner)
            .chain(repo_path.split('/').filter(|segment| !segment.is_empty()))
            .map(Self::percent_encode_path_segment)
            .collect::<Vec<_>>()
            .join("/");

        Some(format!("{IRIS_GIT_WEB_BASE_URL}/{path}"))
    }

    fn percent_encode_path_segment(segment: &str) -> String {
        let mut encoded = String::with_capacity(segment.len());
        for byte in segment.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    encoded.push(byte as char)
                }
                _ => encoded.push_str(&format!("%{byte:02X}")),
            }
        }
        encoded
    }

    async fn publish_repo_announcement_async(
        &self,
        keys: &Keys,
        repo_name: &str,
        clone_url: &str,
        options: &RepoAnnouncementOptions,
    ) -> Result<()> {
        const ANNOUNCEMENT_QUERY_TIMEOUT: Duration = Duration::from_secs(3);
        const MAX_EXTRA_ANNOUNCEMENT_RELAYS: usize = 8;

        let author = keys.public_key();
        let announcement_filter = build_repo_announcement_filter(author, repo_name);
        let relay_list_filter = build_relay_list_filter(author);

        let initial_report = nip34::query_relays_with_status(
            &self.relays,
            vec![announcement_filter.clone(), relay_list_filter],
            ANNOUNCEMENT_QUERY_TIMEOUT,
        )
        .await;

        let mut queried_relay_keys: std::collections::HashSet<String> = self
            .relays
            .iter()
            .map(|relay| normalize_relay_url_key(relay))
            .collect();
        let mut completed_relays = initial_report.completed_relays;
        let mut failed_relays = initial_report.failed_relays;
        let mut announcements_by_id: HashMap<EventId, Event> = initial_report
            .events
            .iter()
            .filter(|event| is_matching_repo_announcement(event, author, repo_name))
            .map(|event| (event.id, event.clone()))
            .collect();

        // Also check the author's NIP-65 write relays so an existing GRASP/ngit announcement
        // published outside htree's default relays is discovered before publishing.
        let extra_nip65_relays: Vec<String> =
            extract_nip65_write_relays(&initial_report.events, author)
                .into_iter()
                .filter(|relay| queried_relay_keys.insert(normalize_relay_url_key(relay)))
                .take(MAX_EXTRA_ANNOUNCEMENT_RELAYS)
                .collect();

        let mut nip65_completed = true;
        if !extra_nip65_relays.is_empty() {
            let nip65_report = nip34::query_relays_with_status(
                &extra_nip65_relays,
                vec![announcement_filter.clone()],
                ANNOUNCEMENT_QUERY_TIMEOUT,
            )
            .await;
            nip65_completed = !nip65_report.completed_relays.is_empty();
            completed_relays.extend(nip65_report.completed_relays);
            failed_relays.extend(nip65_report.failed_relays);
            for event in nip65_report.events {
                if is_matching_repo_announcement(&event, author, repo_name) {
                    announcements_by_id.insert(event.id, event);
                }
            }
        }

        let mut existing = pick_latest_event(announcements_by_id.values()).cloned();

        if existing.is_none() {
            if completed_relays.is_empty()
                || (has_non_local_relay(&self.relays) && !has_non_local_relay(&completed_relays))
                || (!extra_nip65_relays.is_empty() && !nip65_completed)
            {
                warn!(
                    "Skipping NIP-34 repo announcement for '{}': existing announcement lookup did not complete on required relays (failed: {})",
                    repo_name,
                    failed_relays.join(", ")
                );
                return Ok(());
            }
        }

        if let Some(existing_event) = existing.as_ref() {
            if existing_has_external_clone_urls(existing_event)
                && !options.merge_external_announcement
            {
                info!(
                    "Skipping NIP-34 repo announcement for '{}': existing announcement includes external clone URL(s); set git config htree.announce true to merge",
                    repo_name
                );
                return Ok(());
            }

            // Refresh from any unqueried relays listed in the existing announcement before editing.
            let extra_repo_relays: Vec<String> = existing_relays(existing_event)
                .into_iter()
                .filter(|relay| queried_relay_keys.insert(normalize_relay_url_key(relay)))
                .take(MAX_EXTRA_ANNOUNCEMENT_RELAYS)
                .collect();
            if !extra_repo_relays.is_empty() {
                let repo_relay_report = nip34::query_relays_with_status(
                    &extra_repo_relays,
                    vec![announcement_filter],
                    ANNOUNCEMENT_QUERY_TIMEOUT,
                )
                .await;
                for event in repo_relay_report.events {
                    if is_matching_repo_announcement(&event, author, repo_name) {
                        announcements_by_id.insert(event.id, event);
                    }
                }
                existing = pick_latest_event(announcements_by_id.values()).cloned();
                if let Some(refreshed) = existing.as_ref() {
                    if existing_has_external_clone_urls(refreshed)
                        && !options.merge_external_announcement
                    {
                        info!(
                            "Skipping NIP-34 repo announcement for '{}': existing announcement includes external clone URL(s); set git config htree.announce true to merge",
                            repo_name
                        );
                        return Ok(());
                    }
                }
                if repo_relay_report.completed_relays.is_empty() {
                    warn!(
                        "Skipping NIP-34 repo announcement update for '{}': could not reach existing announcement relay(s) to verify latest state (failed: {})",
                        repo_name,
                        repo_relay_report.failed_relays.join(", ")
                    );
                    return Ok(());
                }
            }
        }

        let iris_git_web_url = Self::iris_git_web_url_for_htree_clone(clone_url);
        let resolved_options = resolve_repo_announcement_options(
            options,
            existing.as_ref(),
            iris_git_web_url.as_deref(),
        );
        if let Some(existing_event) = existing.as_ref() {
            if repo_announcement_matches_existing(
                existing_event,
                repo_name,
                clone_url,
                &self.relays,
                &resolved_options,
                iris_git_web_url.as_deref(),
            ) {
                debug!(
                    "Skipping NIP-34 repo announcement for '{}': existing announcement already matches",
                    repo_name
                );
                return Ok(());
            }
        }

        let created_at = next_replaceable_created_at(
            Timestamp::now(),
            existing.as_ref().map(|event| event.created_at),
        );
        let tags = Self::build_repo_announcement_tags(
            repo_name,
            clone_url,
            &self.relays,
            &resolved_options,
        );
        let event = EventBuilder::new(
            Kind::Custom(KIND_REPO_ANNOUNCEMENT),
            resolved_options.content.clone(),
        )
        .tags(tags)
        .custom_created_at(created_at)
        .sign_with_keys(keys)
        .map_err(|e| anyhow::anyhow!("Failed to sign NIP-34 repo announcement: {}", e))?;

        let publish_relays = merge_publish_relay_urls(&self.relays, &resolved_options.extra_relays);
        let confirmed = nip34::publish_event_to_relays(&publish_relays, &event)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to publish NIP-34 repo announcement: {}", e))?;

        info!(
            "Published NIP-34 repo announcement {} to {} relays",
            event.id,
            confirmed.len()
        );
        Ok(())
    }

    /// Check whether the author already announced this repository in a NIP-34 (`kind: 30617`)
    /// event listing `htree://<npub>/<repo_name>` in its `clone` tag.
    ///
    /// Used so `git ls-remote` / `ngit` can bootstrap a newly-announced but not-yet-pushed
    /// `htree://` repository as an empty repository without weakening missing-repo errors
    /// for unannounced names.
    pub fn has_announced_htree_clone(&self, repo_name: &str) -> bool {
        if self.local_daemon_only || self.relays.is_empty() {
            return false;
        }
        block_on_result(self.has_announced_htree_clone_async(repo_name)).unwrap_or(false)
    }

    async fn has_announced_htree_clone_async(&self, repo_name: &str) -> Result<bool> {
        const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
        const MAX_EXTRA_RELAYS: usize = 8;

        let author = PublicKey::from_hex(&self.pubkey)
            .map_err(|e| anyhow::anyhow!("Invalid repo author pubkey: {}", e))?;
        let expected_clone_url = format!("htree://{}/{repo_name}", self.npub());
        let announcement_filter = build_repo_announcement_filter(author, repo_name);
        let relay_list_filter = build_relay_list_filter(author);

        let initial_report = nip34::query_relays_with_status(
            &self.relays,
            vec![announcement_filter.clone(), relay_list_filter],
            LOOKUP_TIMEOUT,
        )
        .await;

        let mut queried_relay_keys: std::collections::HashSet<String> = self
            .relays
            .iter()
            .map(|relay| normalize_relay_url_key(relay))
            .collect();
        let mut announcements_by_id: HashMap<EventId, Event> = initial_report
            .events
            .iter()
            .filter(|event| is_matching_repo_announcement(event, author, repo_name))
            .map(|event| (event.id, event.clone()))
            .collect();

        let extra_nip65_relays: Vec<String> =
            extract_nip65_write_relays(&initial_report.events, author)
                .into_iter()
                .filter(|relay| queried_relay_keys.insert(normalize_relay_url_key(relay)))
                .take(MAX_EXTRA_RELAYS)
                .collect();

        if !extra_nip65_relays.is_empty() {
            let nip65_report = nip34::query_relays_with_status(
                &extra_nip65_relays,
                vec![announcement_filter],
                LOOKUP_TIMEOUT,
            )
            .await;
            for event in nip65_report.events {
                if is_matching_repo_announcement(&event, author, repo_name) {
                    announcements_by_id.insert(event.id, event);
                }
            }
        }

        let Some(latest) = pick_latest_event(announcements_by_id.values()) else {
            return Ok(false);
        };
        Ok(existing_clone_urls(latest)
            .iter()
            .any(|url| url == &expected_clone_url))
    }

    pub fn fetch_repo_announcement_euc(
        &self,
        owner_pubkey_hex: &str,
        repo_name: &str,
    ) -> Result<Option<String>> {
        block_on_result(self.fetch_repo_announcement_euc_async(owner_pubkey_hex, repo_name))
    }

    async fn fetch_repo_announcement_euc_async(
        &self,
        owner_pubkey_hex: &str,
        repo_name: &str,
    ) -> Result<Option<String>> {
        let owner = PublicKey::from_hex(owner_pubkey_hex)
            .map_err(|e| anyhow::anyhow!("Invalid repo owner pubkey: {}", e))?;
        let report = nip34::query_relays_with_status(
            &self.relays,
            vec![build_repo_announcement_filter(owner, repo_name)],
            nip34::DEFAULT_RELAY_QUERY_TIMEOUT,
        )
        .await;
        Ok(pick_latest_event(report.events.iter()).and_then(extract_repo_announcement_euc))
    }

    /// Fetch pull requests targeting this repo, filtered by state.
    pub fn fetch_prs(
        &self,
        repo_name: &str,
        state_filter: PullRequestStateFilter,
    ) -> Result<Vec<PullRequestListItem>> {
        block_on_result(self.fetch_prs_async(repo_name, state_filter))
    }

    pub async fn fetch_prs_async(
        &self,
        repo_name: &str,
        state_filter: PullRequestStateFilter,
    ) -> Result<Vec<PullRequestListItem>> {
        // Query for kind 1618 PRs targeting this repo
        let repo_address = format!("{}:{}:{}", KIND_REPO_ANNOUNCEMENT, self.pubkey, repo_name);
        let pull_request_filter = Filter::new()
            .kind(Kind::Custom(KIND_PULL_REQUEST))
            .custom_tag(
                SingleLetterTag::lowercase(Alphabet::A),
                repo_address.clone(),
            );

        let pr_events = nip34::query_relays_concurrent(
            &self.relays,
            vec![pull_request_filter],
            nip34::DEFAULT_RELAY_QUERY_TIMEOUT,
        )
        .await
        .context("Failed to fetch PR events from relays")?;

        if pr_events.is_empty() {
            return Ok(Vec::new());
        }

        // Collect PR event IDs for status query
        let pr_ids: Vec<String> = pr_events.iter().map(|e| e.id.to_hex()).collect();

        // Query for status events referencing these PRs
        let status_event_filter = Filter::new()
            .kinds(vec![
                Kind::Custom(KIND_STATUS_OPEN),
                Kind::Custom(KIND_STATUS_APPLIED),
                Kind::Custom(KIND_STATUS_CLOSED),
                Kind::Custom(KIND_STATUS_DRAFT),
            ])
            .custom_tags(
                SingleLetterTag::lowercase(Alphabet::E),
                pr_ids.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            );

        // Without a finished status query a merged PR would look open.
        let status_events = nip34::query_relays_concurrent(
            &self.relays,
            vec![status_event_filter],
            nip34::DEFAULT_RELAY_QUERY_TIMEOUT,
        )
        .await
        .context("Failed to fetch PR status events from relays")?;

        // Build map: pr_event_id -> latest trusted status kind
        let latest_status =
            latest_trusted_pr_status_kinds(&pr_events, &status_events, &self.pubkey);

        let mut prs = Vec::new();
        for event in &pr_events {
            let pr_id = event.id.to_hex();
            let state =
                PullRequestState::from_latest_status_kind(latest_status.get(&pr_id).copied());
            if !state_filter.includes(state) {
                continue;
            }

            let mut subject = None;
            let mut commit_tip = None;
            let mut branch = None;
            let mut target_branch = None;

            for tag in event.tags.iter() {
                let slice = tag.as_slice();
                if slice.len() >= 2 {
                    match slice[0].as_str() {
                        "subject" => subject = Some(slice[1].to_string()),
                        "c" => commit_tip = Some(slice[1].to_string()),
                        "branch" => branch = Some(slice[1].to_string()),
                        "target-branch" => target_branch = Some(slice[1].to_string()),
                        _ => {}
                    }
                }
            }

            prs.push(PullRequestListItem {
                event_id: pr_id,
                author_pubkey: event.pubkey.to_hex(),
                state,
                subject,
                commit_tip,
                branch,
                target_branch,
                created_at: event.created_at.as_secs(),
            });
        }

        // Newest first; tie-break by event id for deterministic output.
        prs.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.event_id.cmp(&left.event_id))
        });

        debug!(
            "Found {} PRs for {} (filter: {:?})",
            prs.len(),
            repo_name,
            state_filter
        );
        Ok(prs)
    }

    /// Publish a kind 1631 (STATUS_APPLIED) event to mark a PR as merged
    pub fn publish_pr_merged_status(
        &self,
        pr_event_id: &str,
        pr_author_pubkey: &str,
    ) -> Result<()> {
        let keys = self
            .keys
            .as_ref()
            .context("Cannot publish status: no secret key")?;

        block_on_result(self.publish_pr_merged_status_async(keys, pr_event_id, pr_author_pubkey))
    }

    async fn publish_pr_merged_status_async(
        &self,
        keys: &Keys,
        pr_event_id: &str,
        pr_author_pubkey: &str,
    ) -> Result<()> {
        let client = Client::new(keys.clone());

        for relay in &self.relays {
            if let Err(e) = client.add_relay(relay).await {
                warn!("Failed to add relay {}: {}", relay, e);
            }
        }
        client.connect().await;

        // Wait for at least one relay
        if !wait_for_any_connected_relay(&client, Duration::from_secs(3)).await {
            anyhow::bail!("Failed to connect to any relay for status publish");
        }

        let tags = vec![
            Tag::custom(TagKind::custom("e"), vec![pr_event_id.to_string()]),
            Tag::custom(TagKind::custom("p"), vec![pr_author_pubkey.to_string()]),
        ];

        let event = EventBuilder::new(Kind::Custom(KIND_STATUS_APPLIED), "")
            .tags(tags)
            .sign_with_keys(keys)
            .map_err(|e| anyhow::anyhow!("Failed to sign status event: {}", e))?;

        let publish_result = match client.send_event(&event).await {
            Ok(output) => {
                if output.success.is_empty() {
                    Err(anyhow::anyhow!(
                        "PR merged status was not confirmed by any relay"
                    ))
                } else {
                    info!(
                        "Published PR merged status to {} relays",
                        output.success.len()
                    );
                    Ok(())
                }
            }
            Err(e) => Err(anyhow::anyhow!("Failed to publish PR merged status: {}", e)),
        };

        let _ = client.disconnect().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        publish_result
    }

    /// Upload blob to blossom server
    #[allow(dead_code)]
    pub async fn upload_blob(&self, _hash: &str, data: &[u8]) -> Result<String> {
        let hash = self
            .blossom
            .upload(data)
            .await
            .map_err(|e| anyhow::anyhow!("Blossom upload failed: {}", e))?;
        Ok(hash)
    }

    /// Upload blob only if it doesn't exist
    #[allow(dead_code)]
    pub async fn upload_blob_if_missing(&self, data: &[u8]) -> Result<(String, bool)> {
        self.blossom
            .upload_if_missing(data)
            .await
            .map_err(|e| anyhow::anyhow!("Blossom upload failed: {}", e))
    }

    /// Download blob from blossom server
    #[allow(dead_code)]
    pub async fn download_blob(&self, hash: &str) -> Result<Vec<u8>> {
        self.blossom
            .download(hash)
            .await
            .map_err(|e| anyhow::anyhow!("Blossom download failed: {}", e))
    }

    /// Try to download blob, returns None if not found
    #[allow(dead_code)]
    pub async fn try_download_blob(&self, hash: &str) -> Option<Vec<u8>> {
        self.blossom.try_download(hash).await
    }
}

#[cfg(test)]
mod tests;
