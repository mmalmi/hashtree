use crate::paid_retrieval::PaidRetrievalConfig;
use anyhow::{Context, Result};
use nostr::nips::nip19::{FromBech32, ToBech32};
use nostr::{Keys, SecretKey};
use serde::{Deserialize, Serialize};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub nostr: NostrConfig,
    #[serde(default)]
    pub blossom: BlossomConfig,
    #[serde(default)]
    pub sync: SyncConfig,
    #[serde(default)]
    pub cashu: CashuConfig,
    #[serde(default)]
    pub updater: UpdaterConfig,
    /// Selling and buying blobs. Unset: nothing paid is started.
    #[serde(default, skip_serializing_if = "PaidRetrievalConfig::is_unset")]
    pub paid_retrieval: PaidRetrievalConfig,
    /// Daemon-managed torrent seedbox (zero-copy watch dirs + auto-curation).
    #[serde(default)]
    pub torrent_seeder: crate::torrent_seeder::TorrentSeederConfig,
}

/// htree self-update preferences. Auto-check is on by default — htree
/// quietly checks for a newer published binary at most once per
/// `check_interval_hours` and prints a one-liner to stderr when one
/// exists. `auto_install` is off by default; flip it on to install in
/// the background and print the result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdaterConfig {
    #[serde(default = "default_auto_check")]
    pub auto_check: bool,
    #[serde(default)]
    pub auto_install: bool,
    #[serde(default = "default_check_interval_hours")]
    pub check_interval_hours: u32,
}

impl Default for UpdaterConfig {
    fn default() -> Self {
        Self {
            auto_check: default_auto_check(),
            auto_install: false,
            check_interval_hours: default_check_interval_hours(),
        }
    }
}

fn default_auto_check() -> bool {
    true
}

fn default_check_interval_hours() -> u32 {
    24
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServerMode {
    #[default]
    Normal,
    #[serde(alias = "signal-only")]
    Assist,
}

impl ServerMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Assist => "assist",
        }
    }

    pub const fn hash_get_enabled(self) -> bool {
        matches!(self, Self::Normal)
    }

    pub const fn background_services_enabled(self) -> bool {
        matches!(self, Self::Normal)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default)]
    pub mode: ServerMode,
    #[serde(default = "default_bind_address")]
    pub bind_address: String,
    #[serde(default = "default_enable_auth")]
    pub enable_auth: bool,
    /// Enable FIPS-backed Hashtree blob exchange.
    #[serde(default = "default_enable_fips")]
    pub enable_fips: bool,
    /// FIPS discovery/signaling scope for Hashtree peers.
    #[serde(default = "default_fips_discovery_scope")]
    pub fips_discovery_scope: String,
    /// Maximum unconfigured peers allowed to enter Nostr discovery concurrently.
    /// Zero keeps discovery restricted to configured/social-graph peers.
    #[serde(default)]
    pub fips_open_discovery_max_pending: usize,
    /// Optional loopback rendezvous address override for isolated local stacks.
    /// Unset uses the FIPS well-known address (127.0.0.1:21211).
    #[serde(default)]
    pub fips_local_rendezvous_addr: Option<String>,
    /// Enable FIPS LAN/mDNS peer discovery.
    #[serde(default = "default_enable_fips_lan_discovery")]
    pub enable_fips_lan_discovery: bool,
    /// FIPS Nostr relays used for discovery adverts and encrypted signaling.
    /// Unset inherits custom active [nostr].relays plus FIPS defaults. The exact
    /// public default catalog uses a separate FIPS catalog, even when saved
    /// explicitly, so public default changes do not expand private signaling.
    /// An explicit empty list disables relay discovery.
    #[serde(default)]
    pub fips_relays: Option<Vec<String>>,
    /// First-adjacency FIPS WebSocket seeds. Unset uses the public Iris FIPS
    /// seeds when WebRTC is enabled; an explicit empty list disables them.
    #[serde(default)]
    pub fips_websocket_seed_urls: Option<Vec<String>>,
    /// Always-configured Hashtree FIPS peers. These are useful for origin/cache
    /// pairs that should connect immediately without waiting for discovery.
    #[serde(
        default,
        alias = "preconfigured_fips_peers",
        alias = "fips_static_peers"
    )]
    pub fips_peers: Vec<ConfiguredFipsPeer>,
    /// Enable ordinary FIPS UDP endpoint transport.
    #[serde(default = "default_enable_fips_udp")]
    pub enable_fips_udp: bool,
    /// FIPS UDP bind address. Empty/default lets the kernel pick an ephemeral port.
    #[serde(default)]
    pub fips_udp_bind_addr: Option<String>,
    /// Advertise the FIPS UDP endpoint as directly reachable.
    #[serde(default)]
    pub fips_udp_public: bool,
    /// Explicit FIPS UDP address to advertise when `fips_udp_public` is true.
    #[serde(default)]
    pub fips_udp_external_addr: Option<String>,
    /// Enable FIPS WebRTC endpoint transport.
    #[serde(default = "default_enable_fips_webrtc")]
    pub enable_fips_webrtc: bool,
    /// Maximum concurrent FIPS WebRTC peer links (clamped to 1..=8).
    #[serde(default = "default_fips_webrtc_max_connections")]
    pub fips_webrtc_max_connections: usize,
    /// Host-local Ethernet interfaces for FIPS endpoint transport.
    #[serde(default)]
    pub fips_ethernet_interfaces: Vec<String>,
    /// Allow daemon cache misses to fetch blobs from FIPS peers.
    #[serde(default = "default_fetch_from_fips_peers", alias = "http_fips_fetch")]
    pub fetch_from_fips_peers: bool,
    /// How long one FIPS blob request waits for a valid response.
    #[serde(default = "default_fips_request_timeout_ms")]
    pub fips_request_timeout_ms: u64,
    /// Per-peer resource allocation policy for inbound FIPS blob serving.
    /// Limits background usage for strangers while allocating more to mutually
    /// helpful and paying/credited peers.
    #[serde(default)]
    pub peer_budget: PeerResourcePolicyConfig,
    /// Allow anyone with valid Nostr auth to write (default: true)
    /// When false, only social graph members can write
    #[serde(default = "default_public_writes")]
    pub public_writes: bool,
    /// Allow public plaintext reads from mutable npub routes (default: true)
    /// When false, only configured or social graph approved npubs are served.
    #[serde(default = "default_public_plaintext_reads")]
    pub public_plaintext_reads: bool,
    /// Allow public access to social graph snapshot endpoint (default: false)
    #[serde(default = "default_socialgraph_snapshot_public")]
    pub socialgraph_snapshot_public: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerResourcePolicyConfig {
    /// Combined ceiling for transit and file replies, in payload bytes/s.
    pub shared_bytes_per_sec: u64,
    pub shared_admissions_per_sec: u64,
    /// Share a single budget across FIPS transit and blob serving.
    pub enabled: bool,
    /// Max free upload rate to a non-helpful stranger peer (bytes/sec; 0 = shared ceiling only).
    pub baseline_upload_bytes_per_sec: u64,
    /// Max token-bucket burst for a stranger peer (bytes).
    pub baseline_burst_bytes: u64,
    /// Max concurrent inbound blob reads per stranger peer.
    pub baseline_max_concurrent: usize,
    /// Whether strangers may trigger multihop forwarding (false = local cache only).
    pub baseline_allow_forwarding: bool,
    /// Aggregate free background upload cap across all stranger peers (bytes/sec; 0 = shared ceiling only).
    pub global_baseline_upload_bytes_per_sec: u64,
    /// Max upload rate for mutually helpful peers (bytes/sec; 0 = shared ceiling only).
    pub helpful_upload_bytes_per_sec: u64,
    /// Max token-bucket burst for mutually helpful peers (bytes).
    pub helpful_burst_bytes: u64,
    /// Max concurrent inbound blob reads per mutually helpful peer.
    pub helpful_max_concurrent: usize,
    /// Whether mutually helpful peers may use multihop forwarding.
    pub helpful_allow_forwarding: bool,
    /// Verified bytes a peer must deliver to us before entering the helpful tier.
    pub helpful_min_received_bytes: u64,
    /// Service bytes earned per verified received byte.
    pub reciprocity_multiplier: u64,
    /// Extra grace bytes above the exact reciprocity multiple.
    pub helpful_grace_bytes: u64,
    /// Max upload rate for paying/credited peers (bytes/sec; 0 = shared ceiling only).
    pub paying_upload_bytes_per_sec: u64,
    /// Max token-bucket burst for paying/credited peers (bytes).
    pub paying_burst_bytes: u64,
    /// Max concurrent inbound blob reads per paying/credited peer.
    pub paying_max_concurrent: usize,
    /// Whether paying/credited peers may use multihop forwarding.
    pub paying_allow_forwarding: bool,
}

impl Default for PeerResourcePolicyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            shared_bytes_per_sec: 16 << 20,
            shared_admissions_per_sec: 16_384,
            baseline_upload_bytes_per_sec: 8192,
            baseline_burst_bytes: 512 * 1024,
            baseline_max_concurrent: 1,
            baseline_allow_forwarding: false,
            global_baseline_upload_bytes_per_sec: 32 * 1024,
            helpful_upload_bytes_per_sec: 0,
            helpful_burst_bytes: 4 * 1024 * 1024,
            helpful_max_concurrent: 4,
            helpful_allow_forwarding: true,
            helpful_min_received_bytes: 64 * 1024,
            reciprocity_multiplier: 1,
            helpful_grace_bytes: 0,
            paying_upload_bytes_per_sec: 0,
            paying_burst_bytes: 16 * 1024 * 1024,
            paying_max_concurrent: 8,
            paying_allow_forwarding: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfiguredFipsPeer {
    pub npub: String,
    #[serde(default)]
    pub udp_addresses: Vec<String>,
}

fn default_public_writes() -> bool {
    true
}

fn default_public_plaintext_reads() -> bool {
    false
}

fn default_socialgraph_snapshot_public() -> bool {
    false
}

impl ServerConfig {
    pub fn resolved_fips_relays(&self, active_nostr_relays: &[String]) -> Vec<String> {
        match &self.fips_relays {
            // An explicit list is authoritative. This is required for private
            // relay deployments and deterministic local test networks; adding
            // public bootstrap relays here leaks signaling outside that scope.
            Some(relays) => normalize_fips_signal_relays(relays),
            None if active_nostr_relays == default_relays() => {
                merge_fips_signal_relays(&DEFAULT_FIPS_BASE_RELAYS.map(str::to_string))
            }
            None => merge_fips_signal_relays(active_nostr_relays),
        }
    }

    pub fn resolved_fips_websocket_seed_urls(&self) -> Vec<String> {
        match &self.fips_websocket_seed_urls {
            Some(seed_urls) => normalize_fips_signal_relays(seed_urls),
            None if self.enable_fips_webrtc => DEFAULT_FIPS_WEBSOCKET_SEED_URLS
                .into_iter()
                .map(str::to_string)
                .collect(),
            None => Vec::new(),
        }
    }
}

const DEFAULT_FIPS_SIGNAL_RELAYS: [&str; 2] = ["wss://temp.iris.to", "wss://relay.primal.net"];
// Keep the pre-Ditto effective private catalog independent of public defaults.
const DEFAULT_FIPS_BASE_RELAYS: [&str; 3] = [
    "wss://nos.lol",
    "wss://relay.snort.social",
    "wss://temp.iris.to",
];
const DEFAULT_FIPS_WEBSOCKET_SEED_URLS: [&str; 2] =
    ["wss://fips1.iris.to/fips", "wss://fips2.iris.to/fips"];

fn merge_fips_signal_relays(configured: &[String]) -> Vec<String> {
    normalize_fips_signal_relays(
        &configured
            .iter()
            .cloned()
            .chain(DEFAULT_FIPS_SIGNAL_RELAYS.into_iter().map(str::to_string))
            .collect::<Vec<_>>(),
    )
}

fn normalize_fips_signal_relays(configured: &[String]) -> Vec<String> {
    let mut relays = Vec::new();
    for relay in configured {
        let normalized = relay.trim().trim_end_matches('/').to_string();
        if normalized.is_empty() || relays.contains(&normalized) {
            continue;
        }
        relays.push(normalized);
    }
    relays
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    #[serde(default = "default_data_dir")]
    pub data_dir: String,
    #[serde(default = "default_max_size_gb")]
    pub max_size_gb: u64,
    #[serde(default = "default_storage_evict_orphans")]
    pub evict_orphans: bool,
    /// Optional S3/R2 backend for blob storage
    #[serde(default)]
    pub s3: Option<S3Config>,
    /// Physical headroom reserved for non-hosted (`own` / `cache`) buckets in GB.
    #[serde(default)]
    pub reserved_non_hosted_gb: u64,
    /// Optional explicit physical stores beyond `"default"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stores: Vec<hashtree_buckets::PhysicalStoreConfig>,
    /// Optional named logical allocations (`cache`, `own`, `hosted`) pointing
    /// at physical stores. When empty, defaults map onto `"default"` in place.
    /// Broad general policy DSLs remain deferred beyond v1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buckets: Vec<hashtree_buckets::BucketConfig>,
    /// Optional fixed-term prepaid logical storage lease plans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leases: Option<hashtree_buckets::LeaseOfferConfig>,
}

/// S3-compatible storage configuration (works with AWS S3, Cloudflare R2, MinIO, etc.)
#[derive(Clone, Serialize, Deserialize)]
pub struct S3Config {
    /// S3 endpoint URL (e.g., "https://<account_id>.r2.cloudflarestorage.com" for R2)
    pub endpoint: String,
    /// S3 bucket name
    pub bucket: String,
    /// Optional key prefix for all blobs (e.g., "blobs/")
    #[serde(default)]
    pub prefix: Option<String>,
    /// AWS region (use "auto" for R2)
    #[serde(default = "default_s3_region")]
    pub region: String,
    /// Access key ID (can also be set via AWS_ACCESS_KEY_ID env var)
    #[serde(default)]
    pub access_key: Option<String>,
    /// Secret access key (can also be set via AWS_SECRET_ACCESS_KEY env var)
    #[serde(default)]
    pub secret_key: Option<String>,
    /// Public URL for serving blobs (optional, for generating public URLs)
    #[serde(default)]
    pub public_url: Option<String>,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .field(
                "access_key",
                &self.access_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "secret_key",
                &self.secret_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("public_url", &self.public_url)
            .finish()
    }
}

fn default_s3_region() -> String {
    "auto".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum NostrEventTransport {
    #[default]
    Relay,
    FipsLocalOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NostrConfig {
    #[serde(default = "default_nostr_enabled")]
    pub enabled: bool,
    #[serde(default = "default_relays")]
    pub relays: Vec<String>,
    /// Provider used for Hashtree root/site event lookup and publication.
    #[serde(default)]
    pub event_transport: NostrEventTransport,
    /// Additional read-only relay for an exact public npub/tree. Never used for publication.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub public_root_read_relays: std::collections::BTreeMap<String, String>,
    /// List of npubs allowed to write (blossom uploads). If empty, uses public_writes setting.
    #[serde(default)]
    pub allowed_npubs: Vec<String>,
    /// Social graph root pubkey (npub). Defaults to own key if not set.
    #[serde(default)]
    pub socialgraph_root: Option<String>,
    /// Pubkeys to seed into contacts.json when a new identity is initialized.
    /// Set to [] to opt out.
    #[serde(default = "default_nostr_bootstrap_follows")]
    pub bootstrap_follows: Vec<String>,
    /// How many hops to crawl the social graph (default: 2)
    #[serde(default = "default_social_graph_crawl_depth", alias = "crawl_depth")]
    pub social_graph_crawl_depth: u32,
    /// Max follow distance to mirror into public event/profile indexes.
    /// Defaults to social_graph_crawl_depth when unset.
    #[serde(default)]
    pub mirror_max_follow_distance: Option<u32>,
    /// Max follow distance for write access (default: 3)
    #[serde(default = "default_max_write_distance")]
    pub max_write_distance: u32,
    /// Max size for the trusted social graph store in GB (default: 10)
    #[serde(default = "default_nostr_db_max_size_gb")]
    pub db_max_size_gb: u64,
    /// Max size for the social graph spambox in GB (default: 1)
    /// Set to 0 for memory-only spambox (no on-disk DB)
    #[serde(default = "default_nostr_spambox_max_size_gb")]
    pub spambox_max_size_gb: u64,
    /// Require relays to support NIP-77 negentropy for mirror history sync.
    #[serde(default)]
    pub negentropy_only: bool,
    /// Threshold for treating a user as overmuted in mirrored profile indexing/search.
    #[serde(default = "default_nostr_overmute_threshold")]
    pub overmute_threshold: f64,
    /// Kinds mirrored from upstream relays for the trusted hashtree index.
    #[serde(default = "default_nostr_mirror_kinds")]
    pub mirror_kinds: Vec<u16>,
    /// Authors per ordinary history chunk and between durable mirror-root publications.
    /// Archive sync caps each durable chunk to one configured relay author batch.
    #[serde(default = "default_nostr_history_sync_author_chunk_size")]
    pub history_sync_author_chunk_size: usize,
    /// Maximum mirrored history events to fetch per author during history sync.
    #[serde(default = "default_nostr_history_sync_per_author_event_limit")]
    pub history_sync_per_author_event_limit: usize,
    /// Run a catch-up history sync after relay reconnects.
    #[serde(default = "default_nostr_history_sync_on_reconnect")]
    pub history_sync_on_reconnect: bool,
    /// Legacy maximum follow distance for complete kind-1 and kind-30023 text history.
    /// Set to null to disable the legacy text-only archive pass.
    #[serde(default = "default_nostr_full_text_note_history_follow_distance")]
    pub full_text_note_history_follow_distance: Option<u32>,
    /// Legacy maximum relay pages per author and text kind for startup history fetches.
    /// Set to 0 to disable the legacy text-only archive pass.
    #[serde(default = "default_nostr_full_text_note_history_max_relay_pages")]
    pub full_text_note_history_max_relay_pages: usize,
    /// Maximum follow distance for the complete post, deletion, repost, reaction, zap,
    /// comment, picture, and article archive.
    /// Used instead of the legacy text-only settings when archive_history_max_relay_pages
    /// is greater than zero. Set to null to disable the complete archive pass.
    #[serde(default = "default_nostr_archive_history_follow_distance")]
    pub archive_history_follow_distance: Option<u32>,
    /// Maximum relay pages per author and kind for the complete startup archive pass.
    /// Set to 0 to leave the new archive pass disabled; bounded recent sync still runs.
    #[serde(default = "default_nostr_archive_history_max_relay_pages")]
    pub archive_history_max_relay_pages: usize,
    /// Enable experimental decentralized Nostr event pubsub when compiled with
    /// the experimental-decentralized-pubsub feature.
    #[serde(default, alias = "relayless_pubsub")]
    pub decentralized_pubsub: bool,
    /// Known Nostr pubsub service identities reachable through the FIPS mesh.
    /// These may be routed peers; physical transit peers and social follows do
    /// not imply pubsub support. The adapter validates and bounds this roster.
    #[serde(default)]
    pub fips_pubsub_peers: Vec<String>,
    /// Opt in to serving authenticated, previously unknown routed pubsub clients.
    /// Zero keeps admission closed; retained_roots alone never enables it.
    /// Must not exceed the adapter's total peer capacity (64 by default).
    #[serde(default)]
    pub fips_pubsub_max_inbound_routed_peers: usize,
    /// Public author/tree roots to retain across restarts and serve to late
    /// peers. Intake follows these exact keys on configured relays and FIPS.
    #[serde(default)]
    pub retained_roots: Vec<String>,
    /// Optional npub or hex identities whose signed machine ratings guide
    /// FIPS peer selection alongside local observations. Empty by default.
    #[serde(default)]
    pub fips_trusted_raters: Vec<String>,
    /// Maximum encoded Nostr event frame accepted on decentralized pubsub.
    /// Values above the authenticated FIPS datagram limit are clamped.
    #[serde(default = "default_nostr_decentralized_pubsub_max_event_bytes")]
    pub decentralized_pubsub_max_event_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlossomConfig {
    #[serde(default = "default_blossom_enabled")]
    pub enabled: bool,
    /// File servers for push/pull (legacy, both read and write)
    #[serde(default)]
    pub servers: Vec<String>,
    /// Read-only file servers (fallback for fetching content)
    #[serde(default = "default_read_servers")]
    pub read_servers: Vec<String>,
    /// Write-enabled file servers (for uploading)
    #[serde(default = "default_write_servers")]
    pub write_servers: Vec<String>,
    /// Maximum upload size in MB (default: 5)
    #[serde(default = "default_max_upload_mb")]
    pub max_upload_mb: u64,
    /// Require public Blossom and peer-fetched cached blobs to look encrypted.
    #[serde(default = "default_require_random_untrusted_ingest")]
    pub require_random_untrusted_ingest: bool,
    /// Queue public cache uploads in the background. Owned uploads wait for retention.
    #[serde(default = "default_optimistic_uploads")]
    pub optimistic_uploads: bool,
    /// Background write-behind targets for blobs accepted by this server.
    /// Useful for hot-cache origins that should ACK local writes quickly and
    /// replicate them to a larger origin without blocking the client.
    #[serde(
        default,
        alias = "write_behind_servers",
        alias = "mirror_write_servers"
    )]
    pub replicate_servers: Vec<String>,
    /// Maximum in-memory upload body bytes waiting for background replication.
    #[serde(default = "default_replicate_queue_mb")]
    pub replicate_queue_mb: u64,
    /// Discover read-only Blossom servers advertised by remote authors via BUD-03 (kind 10063).
    #[serde(default = "default_discover_author_servers")]
    pub discover_author_servers: bool,
    /// Discover write-enabled Blossom servers from the local signer's own BUD-03 (kind 10063) list.
    #[serde(default = "default_discover_own_servers")]
    pub discover_own_servers: bool,
    /// Optional bounded, priority-evicting plaintext/raw-media bucket for
    /// non-overmuted social-graph authors.
    #[serde(default)]
    pub social_plaintext: SocialPlaintextBucketConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocialPlaintextBucketConfig {
    /// Enable bounded plaintext/raw-media Blossom uploads for non-overmuted
    /// social-graph authors (default: false).
    #[serde(default)]
    pub enabled: bool,
    /// Total bucket storage budget in GiB (default: 1000 GiB / ~1 TB).
    #[serde(default = "default_social_plaintext_max_size_gb")]
    pub max_size_gb: u64,
    /// Soft per-author usage threshold in MiB. Authors above this threshold are
    /// quadratically deprioritized during eviction so heavy uploaders do not
    /// push out smaller authors' media (default: 2048 MiB = 2 GiB).
    #[serde(default = "default_social_plaintext_per_author_soft_cap_mb")]
    pub per_author_soft_cap_mb: u64,
    /// Hard per-author cap in MiB (default: 10240 MiB = 10 GiB; 0 disables).
    /// When an author exceeds this cap, their own coldest blobs in this bucket
    /// are evicted first so one account cannot flush other users' media.
    #[serde(default = "default_social_plaintext_per_author_hard_cap_mb")]
    pub per_author_hard_cap_mb: u64,
    /// Optional ordered social-graph allowlist URL (`http://`, `https://`,
    /// `file://`, or local path). Each line is a 64-char hex pubkey or npub
    /// ordered by social-graph priority (earlier line = higher trust; already
    /// excluding overmuted authors). When unset, uses the local social graph
    /// access controller (with overmute filtering).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowlist_url: Option<String>,
    /// Background refresh interval for `allowlist_url` in seconds (default: 300).
    #[serde(default = "default_social_plaintext_allowlist_refresh_secs")]
    pub allowlist_refresh_secs: u64,
    /// Background eviction and removed-author purge interval in seconds (default: 60).
    #[serde(default = "default_social_plaintext_eviction_interval_secs")]
    pub eviction_interval_secs: u64,
    /// Purge bucket claims (and unowned physical bytes) when an author drops
    /// out of the social-graph allowlist or becomes overmuted (default: true).
    #[serde(default = "default_social_plaintext_purge_removed_authors")]
    pub purge_removed_authors: bool,
}

fn default_social_plaintext_max_size_gb() -> u64 {
    1000
}

fn default_social_plaintext_per_author_soft_cap_mb() -> u64 {
    2048
}

fn default_social_plaintext_per_author_hard_cap_mb() -> u64 {
    10240
}

fn default_social_plaintext_allowlist_refresh_secs() -> u64 {
    300
}

fn default_social_plaintext_eviction_interval_secs() -> u64 {
    60
}

fn default_social_plaintext_purge_removed_authors() -> bool {
    true
}

impl Default for SocialPlaintextBucketConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_size_gb: default_social_plaintext_max_size_gb(),
            per_author_soft_cap_mb: default_social_plaintext_per_author_soft_cap_mb(),
            per_author_hard_cap_mb: default_social_plaintext_per_author_hard_cap_mb(),
            allowlist_url: None,
            allowlist_refresh_secs: default_social_plaintext_allowlist_refresh_secs(),
            eviction_interval_secs: default_social_plaintext_eviction_interval_secs(),
            purge_removed_authors: default_social_plaintext_purge_removed_authors(),
        }
    }
}

fn default_discover_author_servers() -> bool {
    true
}

fn default_discover_own_servers() -> bool {
    true
}

fn dedup_preserve_order(servers: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(servers.len());
    let mut out = Vec::with_capacity(servers.len());
    for server in servers {
        if seen.insert(server.clone()) {
            out.push(server);
        }
    }
    out
}

impl BlossomConfig {
    pub fn all_read_servers(&self) -> Vec<String> {
        if !self.enabled {
            return Vec::new();
        }
        let mut servers = self.read_servers.clone();
        servers.extend(self.servers.clone());
        servers.extend(self.write_servers.clone());
        if servers.is_empty() {
            servers = default_read_servers();
            servers.extend(default_write_servers());
        }
        dedup_preserve_order(servers)
    }

    /// Read alternatives for the daemon's HTTP server, excluding the server
    /// itself. CLI clients may intentionally use the local daemon as their
    /// configured Blossom endpoint, but the daemon must not recursively query
    /// that endpoint when a blob is absent locally.
    pub fn upstream_read_servers(&self, bind_address: &str) -> Vec<String> {
        let Some((bind_host, bind_port)) = parse_bind_authority(bind_address) else {
            return self.all_read_servers();
        };

        self.all_read_servers()
            .into_iter()
            .filter(|server| !is_bound_http_server(server, &bind_host, bind_port))
            .collect()
    }

    pub fn all_write_servers(&self) -> Vec<String> {
        if !self.enabled {
            return Vec::new();
        }
        let mut servers = self.servers.clone();
        servers.extend(self.write_servers.clone());
        if servers.is_empty() {
            servers = default_write_servers();
        }
        dedup_preserve_order(servers)
    }
}

fn parse_bind_authority(bind_address: &str) -> Option<(String, u16)> {
    if let Ok(address) = bind_address.parse::<SocketAddr>() {
        return Some((address.ip().to_string(), address.port()));
    }

    let url = reqwest::Url::parse(&format!("http://{bind_address}")).ok()?;
    Some((url.host_str()?.to_string(), url.port_or_known_default()?))
}

fn is_bound_http_server(server: &str, bind_host: &str, bind_port: u16) -> bool {
    let Ok(url) = reqwest::Url::parse(server) else {
        return false;
    };
    if url.scheme() != "http" || url.port_or_known_default() != Some(bind_port) {
        return false;
    }
    let Some(upstream_host) = url.host_str() else {
        return false;
    };
    let upstream_host = upstream_host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(upstream_host);
    if upstream_host.eq_ignore_ascii_case(bind_host) {
        return true;
    }

    let bind_ip = bind_host.parse::<IpAddr>().ok();
    let upstream_ip = upstream_host.parse::<IpAddr>().ok();
    let upstream_is_localhost = upstream_host.eq_ignore_ascii_case("localhost");
    match bind_ip {
        Some(ip) if ip.is_unspecified() => {
            upstream_is_localhost
                || upstream_ip
                    .is_some_and(|candidate| candidate.is_loopback() || candidate.is_unspecified())
        }
        Some(ip) if ip.is_loopback() => {
            upstream_is_localhost || upstream_ip.is_some_and(|candidate| candidate.is_loopback())
        }
        _ => false,
    }
}

impl NostrConfig {
    pub fn active_relays(&self) -> Vec<String> {
        if self.enabled && self.event_transport == NostrEventTransport::Relay {
            self.relays.clone()
        } else {
            Vec::new()
        }
    }

    pub fn decentralized_pubsub_enabled(&self) -> bool {
        self.enabled
            && self.decentralized_pubsub
            && cfg!(feature = "experimental-decentralized-pubsub")
    }
}

fn default_nostr_decentralized_pubsub_max_event_bytes() -> usize {
    nostr_pubsub_fips::FIPS_NOSTR_PUBSUB_MAX_FRAME_BYTES
}

// Keep in sync with hashtree-config/src/lib.rs
fn default_read_servers() -> Vec<String> {
    vec![
        "https://cdn.iris.to".to_string(),
        "https://blossom.primal.net".to_string(),
    ]
}

fn default_write_servers() -> Vec<String> {
    vec!["https://upload.iris.to".to_string()]
}

fn default_max_upload_mb() -> u64 {
    5
}

fn default_require_random_untrusted_ingest() -> bool {
    true
}

fn default_optimistic_uploads() -> bool {
    false
}

fn default_replicate_queue_mb() -> u64 {
    256
}

fn default_nostr_enabled() -> bool {
    true
}

fn default_blossom_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncConfig {
    /// Enable background sync (auto-pull trees)
    #[serde(default = "default_sync_enabled")]
    pub enabled: bool,
    /// Sync own trees (subscribed via Nostr)
    #[serde(default = "default_sync_own")]
    pub sync_own: bool,
    /// Sync followed users' public trees
    #[serde(default = "default_sync_followed")]
    pub sync_followed: bool,
    /// Max concurrent sync tasks
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    /// Blossom request timeout in milliseconds
    #[serde(default = "default_blossom_timeout_ms")]
    pub blossom_timeout_ms: u64,
}

pub use hashtree_config::CashuConfig;

fn default_sync_enabled() -> bool {
    true
}

fn default_sync_own() -> bool {
    true
}

fn default_sync_followed() -> bool {
    true
}

fn default_max_concurrent() -> usize {
    3
}

fn default_blossom_timeout_ms() -> u64 {
    10000
}

fn default_social_graph_crawl_depth() -> u32 {
    2
}

fn default_nostr_bootstrap_follows() -> Vec<String> {
    vec![hashtree_config::DEFAULT_SOCIALGRAPH_ENTRYPOINT_NPUB.to_string()]
}

fn default_max_write_distance() -> u32 {
    3
}

fn default_nostr_db_max_size_gb() -> u64 {
    10
}

fn default_nostr_spambox_max_size_gb() -> u64 {
    1
}

fn default_nostr_history_sync_on_reconnect() -> bool {
    true
}

fn default_nostr_overmute_threshold() -> f64 {
    1.0
}

fn default_nostr_mirror_kinds() -> Vec<u16> {
    vec![
        0, 1, 3, 5, 6, 7, 16, 20, 1_111, 9_735, 10_000, 30_000, 30_023,
    ]
}

fn default_nostr_history_sync_author_chunk_size() -> usize {
    5_000
}

fn default_nostr_history_sync_per_author_event_limit() -> usize {
    256
}

fn default_nostr_full_text_note_history_follow_distance() -> Option<u32> {
    Some(2)
}

fn default_nostr_full_text_note_history_max_relay_pages() -> usize {
    0
}

fn default_nostr_archive_history_follow_distance() -> Option<u32> {
    Some(2)
}

fn default_nostr_archive_history_max_relay_pages() -> usize {
    0
}

fn default_relays() -> Vec<String> {
    vec![
        "wss://relay.ditto.pub".to_string(),
        "wss://nos.lol".to_string(),
        "wss://relay.snort.social".to_string(),
        "wss://temp.iris.to".to_string(),
    ]
}

fn default_bind_address() -> String {
    "127.0.0.1:8080".to_string()
}

fn default_enable_auth() -> bool {
    true
}

fn default_enable_fips() -> bool {
    true
}

fn default_enable_fips_lan_discovery() -> bool {
    true
}

fn default_fips_discovery_scope() -> String {
    hashtree_fips_transport::DEFAULT_FIPS_DISCOVERY_SCOPE.to_string()
}

fn default_enable_fips_udp() -> bool {
    true
}

fn default_enable_fips_webrtc() -> bool {
    cfg!(feature = "fips-webrtc")
}

fn default_fips_webrtc_max_connections() -> usize {
    hashtree_fips_transport::DEFAULT_FIPS_WEBRTC_MAX_CONNECTIONS
}

fn default_fetch_from_fips_peers() -> bool {
    true
}

fn default_fips_request_timeout_ms() -> u64 {
    5_500
}

fn default_data_dir() -> String {
    hashtree_config::get_hashtree_dir()
        .join("data")
        .to_string_lossy()
        .to_string()
}

fn default_max_size_gb() -> u64 {
    10
}

fn default_storage_evict_orphans() -> bool {
    true
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            mode: ServerMode::default(),
            bind_address: default_bind_address(),
            enable_auth: default_enable_auth(),
            enable_fips: default_enable_fips(),
            fips_discovery_scope: default_fips_discovery_scope(),
            fips_open_discovery_max_pending: 0,
            fips_local_rendezvous_addr: None,
            enable_fips_lan_discovery: default_enable_fips_lan_discovery(),
            fips_relays: None,
            fips_websocket_seed_urls: None,
            fips_peers: Vec::new(),
            enable_fips_udp: default_enable_fips_udp(),
            fips_udp_bind_addr: None,
            fips_udp_public: false,
            fips_udp_external_addr: None,
            enable_fips_webrtc: default_enable_fips_webrtc(),
            fips_webrtc_max_connections: default_fips_webrtc_max_connections(),
            fips_ethernet_interfaces: Vec::new(),
            fetch_from_fips_peers: default_fetch_from_fips_peers(),
            fips_request_timeout_ms: default_fips_request_timeout_ms(),
            peer_budget: PeerResourcePolicyConfig::default(),
            public_writes: default_public_writes(),
            public_plaintext_reads: default_public_plaintext_reads(),
            socialgraph_snapshot_public: default_socialgraph_snapshot_public(),
        }
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
            max_size_gb: default_max_size_gb(),
            evict_orphans: default_storage_evict_orphans(),
            s3: None,
            reserved_non_hosted_gb: 0,
            stores: Vec::new(),
            buckets: Vec::new(),
            leases: None,
        }
    }
}

impl Default for NostrConfig {
    fn default() -> Self {
        Self {
            enabled: default_nostr_enabled(),
            relays: default_relays(),
            event_transport: NostrEventTransport::default(),
            public_root_read_relays: Default::default(),
            allowed_npubs: Vec::new(),
            socialgraph_root: None,
            bootstrap_follows: default_nostr_bootstrap_follows(),
            social_graph_crawl_depth: default_social_graph_crawl_depth(),
            mirror_max_follow_distance: None,
            max_write_distance: default_max_write_distance(),
            db_max_size_gb: default_nostr_db_max_size_gb(),
            spambox_max_size_gb: default_nostr_spambox_max_size_gb(),
            negentropy_only: false,
            overmute_threshold: default_nostr_overmute_threshold(),
            mirror_kinds: default_nostr_mirror_kinds(),
            history_sync_author_chunk_size: default_nostr_history_sync_author_chunk_size(),
            history_sync_per_author_event_limit: default_nostr_history_sync_per_author_event_limit(
            ),
            history_sync_on_reconnect: default_nostr_history_sync_on_reconnect(),
            full_text_note_history_follow_distance:
                default_nostr_full_text_note_history_follow_distance(),
            full_text_note_history_max_relay_pages:
                default_nostr_full_text_note_history_max_relay_pages(),
            archive_history_follow_distance: default_nostr_archive_history_follow_distance(),
            archive_history_max_relay_pages: default_nostr_archive_history_max_relay_pages(),
            decentralized_pubsub: false,
            fips_pubsub_peers: Vec::new(),
            fips_pubsub_max_inbound_routed_peers: 0,
            retained_roots: Vec::new(),
            fips_trusted_raters: Vec::new(),
            decentralized_pubsub_max_event_bytes:
                default_nostr_decentralized_pubsub_max_event_bytes(),
        }
    }
}

impl Default for BlossomConfig {
    fn default() -> Self {
        Self {
            enabled: default_blossom_enabled(),
            servers: Vec::new(),
            read_servers: default_read_servers(),
            write_servers: default_write_servers(),
            max_upload_mb: default_max_upload_mb(),
            require_random_untrusted_ingest: default_require_random_untrusted_ingest(),
            optimistic_uploads: default_optimistic_uploads(),
            replicate_servers: Vec::new(),
            replicate_queue_mb: default_replicate_queue_mb(),
            discover_author_servers: default_discover_author_servers(),
            discover_own_servers: default_discover_own_servers(),
            social_plaintext: SocialPlaintextBucketConfig::default(),
        }
    }
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            enabled: default_sync_enabled(),
            sync_own: default_sync_own(),
            sync_followed: default_sync_followed(),
            max_concurrent: default_max_concurrent(),
            blossom_timeout_ms: default_blossom_timeout_ms(),
        }
    }
}

impl Config {
    /// Load config from file, or create default if doesn't exist
    pub fn load() -> Result<Self> {
        let config_path = get_config_path();

        if config_path.exists() {
            let content = fs::read_to_string(&config_path).context("Failed to read config file")?;
            toml::from_str(&content).context("Failed to parse config file")
        } else {
            let config = Config::default();
            config.save()?;
            Ok(config)
        }
    }

    /// Save config to file
    pub fn save(&self) -> Result<()> {
        let config_path = get_config_path();

        // Ensure parent directory exists
        if let Some(parent) = config_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let content = toml::to_string_pretty(self)?;
        fs::write(&config_path, content)?;

        Ok(())
    }
}

// Re-export path functions from hashtree_config
pub use hashtree_config::{get_auth_cookie_path, get_config_path, get_hashtree_dir, get_keys_path};

fn resolve_entry_secret_to_keys(raw_token: &str) -> Result<Keys> {
    if let Some(npub) = hashtree_config::parse_keychain_ref(raw_token) {
        let expected = nostr::PublicKey::parse(npub).context("Invalid keychain npub format")?;
        let raw = hashtree_config::keychain_get(npub)?
            .with_context(|| format!("No signing key found in OS keychain for {npub}"))?;
        let secret_key = SecretKey::parse(raw.trim()).context("Invalid keychain secret format")?;
        let keys = Keys::new(secret_key);
        anyhow::ensure!(
            keys.public_key() == expected,
            "OS keychain secret for {npub} does not match its public key"
        );
        return Ok(keys);
    }
    let secret_key = SecretKey::parse(raw_token).context("Invalid nsec format")?;
    Ok(Keys::new(secret_key))
}

fn read_keys_from_path(keys_path: &Path) -> Result<Keys> {
    let content = fs::read_to_string(keys_path).context("Failed to read keys file")?;
    let entries = hashtree_config::parse_keys_file(&content);
    let token = entries
        .into_iter()
        .next()
        .map(|e| e.secret)
        .context("Keys file is empty")?;
    resolve_entry_secret_to_keys(&token)
}

fn seed_identity_defaults_if_needed(data_dir: Option<&Path>, config: Option<&Config>) {
    if let (Some(data_dir), Some(config)) = (data_dir, config) {
        let _ = crate::bootstrap::seed_identity_defaults(data_dir, config);
    }
}

fn write_secret_file(path: &Path, content: &[u8]) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(content)?;
    file.sync_all()?;
    Ok(())
}

fn write_keys_to_path(keys_path: &Path, keys: &Keys) -> Result<()> {
    let nsec = keys
        .secret_key()
        .to_bech32()
        .context("Failed to encode nsec")?;
    write_secret_file(keys_path, nsec.as_bytes())
}

/// Generate and save auth cookie if it doesn't exist
pub fn ensure_auth_cookie() -> Result<(String, String)> {
    let cookie_path = get_auth_cookie_path();

    if cookie_path.exists() {
        read_auth_cookie()
    } else {
        generate_auth_cookie()
    }
}

/// Read existing auth cookie
pub fn read_auth_cookie() -> Result<(String, String)> {
    let cookie_path = get_auth_cookie_path();
    let content = fs::read_to_string(&cookie_path).context("Failed to read auth cookie")?;

    let parts: Vec<&str> = content.trim().split(':').collect();
    if parts.len() != 2 {
        anyhow::bail!("Invalid auth cookie format");
    }

    Ok((parts[0].to_string(), parts[1].to_string()))
}

// One htree process runs one command. Share its resolved signer with workers
// (including background uploads) without changing config files or the environment.
static COMMAND_SIGNER: std::sync::OnceLock<Keys> = std::sync::OnceLock::new();

pub fn set_command_signer(keys: Keys) -> Result<()> {
    COMMAND_SIGNER
        .set(keys)
        .map_err(|_| anyhow::anyhow!("Command signer already selected"))
}

pub fn command_signer() -> Option<&'static Keys> {
    COMMAND_SIGNER.get()
}

/// Ensure keys file exists, generating one if not present
/// Returns (Keys, was_generated)
pub fn ensure_keys() -> Result<(Keys, bool)> {
    if let Some(keys) = command_signer() {
        return Ok((keys.clone(), false));
    }
    let config_dir = get_hashtree_dir();
    let config = Config::load().ok();
    let data_dir = config
        .as_ref()
        .map(|cfg| Path::new(cfg.storage.data_dir.as_str()));
    ensure_keys_in(&config_dir, data_dir, config.as_ref())
}

/// Ensure keys exist inside an explicit config directory.
/// Returns (Keys, was_generated)
pub fn ensure_keys_in(
    config_dir: &Path,
    data_dir: Option<&Path>,
    config: Option<&Config>,
) -> Result<(Keys, bool)> {
    let keys_path = config_dir.join("keys");

    if keys_path.exists() {
        Ok((read_keys_from_path(&keys_path)?, false))
    } else {
        let keys = generate_keys_in(config_dir, data_dir, config)?;
        Ok((keys, true))
    }
}

/// Read existing keys
pub fn read_keys() -> Result<Keys> {
    read_keys_in(&get_hashtree_dir())
}

/// Read keys from an explicit config directory.
pub fn read_keys_in(config_dir: &Path) -> Result<Keys> {
    read_keys_from_path(&config_dir.join("keys"))
}

/// Get nsec string, ensuring keys file exists (generate if needed)
/// Returns (nsec_string, was_generated)
pub fn ensure_keys_string() -> Result<(String, bool)> {
    if let Some(keys) = command_signer() {
        return Ok((keys.secret_key().to_bech32()?, false));
    }
    let config_dir = get_hashtree_dir();
    let config = Config::load().ok();
    let data_dir = config
        .as_ref()
        .map(|cfg| Path::new(cfg.storage.data_dir.as_str()));
    ensure_keys_string_in(&config_dir, data_dir, config.as_ref())
}

/// Ensure key material exists inside an explicit config directory.
/// Returns (nsec_string, was_generated)
pub fn ensure_keys_string_in(
    config_dir: &Path,
    data_dir: Option<&Path>,
    config: Option<&Config>,
) -> Result<(String, bool)> {
    let keys_path = config_dir.join("keys");

    if keys_path.exists() {
        let keys = read_keys_from_path(&keys_path)?;
        let nsec = keys
            .secret_key()
            .to_bech32()
            .context("Failed to encode nsec")?;
        Ok((nsec, false))
    } else {
        let keys = generate_keys_in(config_dir, data_dir, config)?;
        let nsec = keys
            .secret_key()
            .to_bech32()
            .context("Failed to encode nsec")?;
        Ok((nsec, true))
    }
}

/// Generate new keys and save to file
pub fn generate_keys() -> Result<Keys> {
    let config_dir = get_hashtree_dir();
    let config = Config::load().ok();
    let data_dir = config
        .as_ref()
        .map(|cfg| Path::new(cfg.storage.data_dir.as_str()));
    generate_keys_in(&config_dir, data_dir, config.as_ref())
}

/// Generate new keys in an explicit config directory and optionally seed
/// identity defaults into a caller-owned data directory.
pub fn generate_keys_in(
    config_dir: &Path,
    data_dir: Option<&Path>,
    config: Option<&Config>,
) -> Result<Keys> {
    let keys = Keys::generate();
    write_keys_to_path(&config_dir.join("keys"), &keys)?;
    seed_identity_defaults_if_needed(data_dir, config);
    Ok(keys)
}

/// Get 32-byte pubkey bytes from Keys.
pub fn pubkey_bytes(keys: &Keys) -> [u8; 32] {
    keys.public_key().to_bytes()
}

/// Parse npub to 32-byte pubkey
pub fn parse_npub(npub: &str) -> Result<[u8; 32]> {
    use nostr::PublicKey;
    let pk = PublicKey::from_bech32(npub).context("Invalid npub format")?;
    Ok(pk.to_bytes())
}

/// Generate new random auth cookie
pub fn generate_auth_cookie() -> Result<(String, String)> {
    use rand::Rng;

    let cookie_path = get_auth_cookie_path();

    // Ensure parent directory exists
    if let Some(parent) = cookie_path.parent() {
        fs::create_dir_all(parent)?;
    }

    // Generate random credentials
    let mut rng = rand::thread_rng();
    let username = format!("htree_{}", rng.gen::<u32>());
    let password: String = (0..32)
        .map(|_| {
            let idx = rng.gen_range(0..62);
            match idx {
                0..=25 => (b'a' + idx) as char,
                26..=51 => (b'A' + (idx - 26)) as char,
                _ => (b'0' + (idx - 52)) as char,
            }
        })
        .collect();

    // Save to file atomically with 0600 permissions
    let content = format!("{}:{}", username, password);
    write_secret_file(&cookie_path, content.as_bytes())?;

    Ok((username, password))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_env_lock, EnvVarGuard};
    use tempfile::TempDir;

    #[test]
    fn ditto_defaults_do_not_replace_saved_relay_choices() {
        assert_eq!(Config::default().nostr.relays[0], "wss://relay.ditto.pub");
        for relays in [
            Vec::<String>::new(),
            vec!["wss://custom.example".to_string()],
        ] {
            let serialized = format!(
                "[nostr]\nrelays = {}\n",
                serde_json::to_string(&relays).unwrap()
            );
            let config: Config = toml::from_str(&serialized).unwrap();
            assert_eq!(config.nostr.relays, relays);
        }
        assert_eq!(
            DEFAULT_FIPS_SIGNAL_RELAYS,
            ["wss://temp.iris.to", "wss://relay.primal.net"]
        );
    }

    #[test]
    fn ditto_public_defaults_preserve_effective_private_fips_relays() {
        let expected = vec![
            "wss://nos.lol",
            "wss://relay.snort.social",
            "wss://temp.iris.to",
            "wss://relay.primal.net",
        ];
        let saved_defaults = format!(
            "[nostr]\nrelays = {}\n",
            serde_json::to_string(&default_relays()).unwrap()
        );
        for config in [
            Config::default(),
            toml::from_str::<Config>("").unwrap(),
            toml::from_str::<Config>(&saved_defaults).unwrap(),
        ] {
            assert_eq!(config.nostr.relays, default_relays());
            assert_eq!(
                config
                    .server
                    .resolved_fips_relays(&config.nostr.active_relays()),
                expected
            );
        }
    }

    #[test]
    fn test_config_default() {
        let config = Config::default();
        assert_eq!(config.server.bind_address, "127.0.0.1:8080");
        assert!(config.server.enable_auth);
        assert!(!config.server.public_plaintext_reads);
        assert_eq!(config.storage.max_size_gb, 10);
        assert!(config.storage.evict_orphans);
        assert!(config.nostr.enabled);
        assert!(config
            .nostr
            .relays
            .contains(&"wss://temp.iris.to".to_string()));
        assert!(config.blossom.enabled);
        assert!(!config.blossom.optimistic_uploads);
        assert!(config.blossom.replicate_servers.is_empty());
        assert_eq!(config.blossom.replicate_queue_mb, 256);
        assert_eq!(config.nostr.social_graph_crawl_depth, 2);
        assert_eq!(config.nostr.mirror_max_follow_distance, None);
        assert_eq!(config.nostr.max_write_distance, 3);
        assert_eq!(config.nostr.db_max_size_gb, 10);
        assert_eq!(config.nostr.spambox_max_size_gb, 1);
        assert!(!config.nostr.negentropy_only);
        assert_eq!(config.nostr.overmute_threshold, 1.0);
        assert_eq!(
            config.nostr.mirror_kinds,
            vec![0, 1, 3, 5, 6, 7, 16, 20, 1_111, 9_735, 10_000, 30_000, 30_023]
        );
        assert_eq!(config.nostr.history_sync_author_chunk_size, 5_000);
        assert_eq!(config.nostr.history_sync_per_author_event_limit, 256);
        assert!(config.nostr.history_sync_on_reconnect);
        assert_eq!(config.nostr.full_text_note_history_follow_distance, Some(2));
        assert_eq!(config.nostr.full_text_note_history_max_relay_pages, 0);
        assert_eq!(config.nostr.archive_history_follow_distance, Some(2));
        assert_eq!(config.nostr.archive_history_max_relay_pages, 0);
        assert!(config.nostr.socialgraph_root.is_none());
        assert_eq!(
            config.nostr.bootstrap_follows,
            vec![hashtree_config::DEFAULT_SOCIALGRAPH_ENTRYPOINT_NPUB.to_string()]
        );
        assert!(!config.server.socialgraph_snapshot_public);
        assert!(config.cashu.accepted_mints.is_empty());
        assert!(config.cashu.default_mint.is_none());
    }

    #[test]
    fn test_blossom_optimistic_uploads_deserialize() {
        let toml_str = r#"
[blossom]
optimistic_uploads = true
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(config.blossom.optimistic_uploads);
        assert!(config.blossom.require_random_untrusted_ingest);
    }

    #[test]
    fn test_blossom_replication_deserialize() {
        let toml_str = r#"
[blossom]
replicate_servers = ["http://127.0.0.1:8081"]
replicate_queue_mb = 128
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.blossom.replicate_servers, ["http://127.0.0.1:8081"]);
        assert_eq!(config.blossom.replicate_queue_mb, 128);
    }

    #[test]
    fn test_server_public_plaintext_reads_deserialize() {
        let toml_str = r#"
[server]
public_plaintext_reads = false
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(!config.server.public_plaintext_reads);
        assert!(config.server.public_writes);
    }

    #[test]
    fn test_nostr_config_deserialize_with_defaults() {
        let toml_str = r#"
[nostr]
relays = ["wss://relay.damus.io"]
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(config.nostr.enabled);
        assert_eq!(config.nostr.relays, vec!["wss://relay.damus.io"]);
        assert!(config.storage.evict_orphans);
        assert_eq!(config.nostr.social_graph_crawl_depth, 2);
        assert_eq!(config.nostr.mirror_max_follow_distance, None);
        assert_eq!(config.nostr.max_write_distance, 3);
        assert_eq!(config.nostr.db_max_size_gb, 10);
        assert_eq!(config.nostr.spambox_max_size_gb, 1);
        assert!(!config.nostr.negentropy_only);
        assert_eq!(config.nostr.overmute_threshold, 1.0);
        assert_eq!(
            config.nostr.mirror_kinds,
            vec![0, 1, 3, 5, 6, 7, 16, 20, 1_111, 9_735, 10_000, 30_000, 30_023]
        );
        assert_eq!(config.nostr.history_sync_author_chunk_size, 5_000);
        assert_eq!(config.nostr.history_sync_per_author_event_limit, 256);
        assert!(config.nostr.history_sync_on_reconnect);
        assert_eq!(config.nostr.full_text_note_history_follow_distance, Some(2));
        assert_eq!(config.nostr.full_text_note_history_max_relay_pages, 0);
        assert_eq!(config.nostr.archive_history_follow_distance, Some(2));
        assert_eq!(config.nostr.archive_history_max_relay_pages, 0);
        assert!(config.nostr.socialgraph_root.is_none());
        assert_eq!(
            config.nostr.bootstrap_follows,
            vec![hashtree_config::DEFAULT_SOCIALGRAPH_ENTRYPOINT_NPUB.to_string()]
        );
    }

    #[test]
    fn test_nostr_config_deserialize_with_socialgraph() {
        let toml_str = r#"
[nostr]
relays = ["wss://relay.damus.io"]
socialgraph_root = "npub1test"
bootstrap_follows = []
social_graph_crawl_depth = 3
mirror_max_follow_distance = 2
max_write_distance = 5
negentropy_only = true
overmute_threshold = 2.5
mirror_kinds = [0, 10000]
history_sync_author_chunk_size = 250
history_sync_per_author_event_limit = 128
history_sync_on_reconnect = false
full_text_note_history_follow_distance = 1
full_text_note_history_max_relay_pages = 64
archive_history_follow_distance = 2
archive_history_max_relay_pages = 32
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(config.nostr.enabled);
        assert!(config.storage.evict_orphans);
        assert_eq!(config.nostr.socialgraph_root, Some("npub1test".to_string()));
        assert!(config.nostr.bootstrap_follows.is_empty());
        assert_eq!(config.nostr.social_graph_crawl_depth, 3);
        assert_eq!(config.nostr.mirror_max_follow_distance, Some(2));
        assert_eq!(config.nostr.max_write_distance, 5);
        assert_eq!(config.nostr.db_max_size_gb, 10);
        assert_eq!(config.nostr.spambox_max_size_gb, 1);
        assert!(config.nostr.negentropy_only);
        assert_eq!(config.nostr.overmute_threshold, 2.5);
        assert_eq!(config.nostr.mirror_kinds, vec![0, 10_000]);
        assert_eq!(config.nostr.history_sync_author_chunk_size, 250);
        assert_eq!(config.nostr.history_sync_per_author_event_limit, 128);
        assert!(!config.nostr.history_sync_on_reconnect);
        assert_eq!(config.nostr.full_text_note_history_follow_distance, Some(1));
        assert_eq!(config.nostr.full_text_note_history_max_relay_pages, 64);
        assert_eq!(config.nostr.archive_history_follow_distance, Some(2));
        assert_eq!(config.nostr.archive_history_max_relay_pages, 32);
    }

    #[test]
    fn test_nostr_config_deserialize_legacy_crawl_depth_alias() {
        let toml_str = r#"
[nostr]
relays = ["wss://relay.damus.io"]
crawl_depth = 4
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.nostr.social_graph_crawl_depth, 4);
    }

    #[test]
    fn test_storage_config_disables_orphan_eviction_when_requested() {
        let toml_str = r#"
[storage]
evict_orphans = false
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(!config.storage.evict_orphans);
    }

    #[test]
    fn test_cashu_config_keeps_wallet_mints_and_ignores_removed_paid_blob_settings() {
        let toml_str = r#"
[cashu]
accepted_mints = ["https://mint1.example", "http://127.0.0.1:3338"]
default_mint = "https://mint1.example"
quote_payment_offer_sat = 5
quote_ttl_ms = 2500
settlement_timeout_ms = 7000
mint_failure_block_threshold = 3
peer_suggested_mint_base_cap_sat = 4
peer_suggested_mint_success_step_sat = 2
peer_suggested_mint_receipt_step_sat = 3
peer_suggested_mint_max_cap_sat = 34
payment_default_block_threshold = 2
chunk_target_bytes = 65536
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(
            config.cashu.accepted_mints,
            vec![
                "https://mint1.example".to_string(),
                "http://127.0.0.1:3338".to_string()
            ]
        );
        assert_eq!(
            config.cashu.default_mint,
            Some("https://mint1.example".to_string())
        );
    }

    #[test]
    fn test_auth_cookie_generation() -> Result<()> {
        let _lock = test_env_lock().blocking_lock();
        let temp_dir = TempDir::new()?;
        let _guard = EnvVarGuard::set("HTREE_CONFIG_DIR", temp_dir.path());

        let (username, password) = generate_auth_cookie()?;

        assert!(username.starts_with("htree_"));
        assert_eq!(password.len(), 32);

        // Verify cookie file exists
        let cookie_path = get_auth_cookie_path();
        assert!(cookie_path.exists());

        // Verify reading works
        let (u2, p2) = read_auth_cookie()?;
        assert_eq!(username, u2);
        assert_eq!(password, p2);

        Ok(())
    }

    #[test]
    fn test_blossom_read_servers_include_write_only_servers_as_fresh_fallbacks() {
        let config = BlossomConfig {
            servers: vec!["https://legacy.server".to_string()],
            ..BlossomConfig::default()
        };

        let read = config.all_read_servers();
        assert!(read.contains(&"https://legacy.server".to_string()));
        assert!(read.contains(&"https://cdn.iris.to".to_string()));
        assert!(read.contains(&"https://blossom.primal.net".to_string()));
        assert!(read.contains(&"https://upload.iris.to".to_string()));

        let write = config.all_write_servers();
        assert!(write.contains(&"https://legacy.server".to_string()));
        assert!(write.contains(&"https://upload.iris.to".to_string()));
    }

    #[test]
    fn daemon_blossom_upstreams_exclude_its_own_loopback_http_endpoint() {
        let config = BlossomConfig {
            servers: Vec::new(),
            read_servers: vec![
                "http://127.0.0.1:19092".to_string(),
                "http://localhost:19092/".to_string(),
                "http://127.0.0.1:19093".to_string(),
                "https://127.0.0.1:19092".to_string(),
                "https://read.example".to_string(),
            ],
            write_servers: Vec::new(),
            ..BlossomConfig::default()
        };

        let upstreams = config.upstream_read_servers("127.0.0.1:19092");

        assert!(!upstreams
            .iter()
            .any(|server| server == "http://127.0.0.1:19092"));
        assert!(!upstreams
            .iter()
            .any(|server| server == "http://localhost:19092/"));
        assert!(upstreams
            .iter()
            .any(|server| server == "http://127.0.0.1:19093"));
        assert!(upstreams
            .iter()
            .any(|server| server == "https://127.0.0.1:19092"));
        assert!(upstreams
            .iter()
            .any(|server| server == "https://read.example"));
    }

    #[test]
    fn wildcard_daemon_bind_excludes_loopback_self_but_keeps_remote_upstreams() {
        let config = BlossomConfig {
            servers: Vec::new(),
            read_servers: vec![
                "http://localhost:8080".to_string(),
                "http://[::1]:8080".to_string(),
                "http://192.0.2.10:8080".to_string(),
            ],
            write_servers: Vec::new(),
            ..BlossomConfig::default()
        };

        let upstreams = config.upstream_read_servers("0.0.0.0:8080");

        assert!(!upstreams
            .iter()
            .any(|server| server == "http://localhost:8080"));
        assert!(!upstreams.iter().any(|server| server == "http://[::1]:8080"));
        assert!(upstreams
            .iter()
            .any(|server| server == "http://192.0.2.10:8080"));
    }

    #[test]
    fn test_blossom_servers_fall_back_to_defaults_when_explicitly_empty() {
        let config = BlossomConfig {
            enabled: true,
            servers: Vec::new(),
            read_servers: Vec::new(),
            write_servers: Vec::new(),
            max_upload_mb: default_max_upload_mb(),
            require_random_untrusted_ingest: default_require_random_untrusted_ingest(),
            optimistic_uploads: default_optimistic_uploads(),
            replicate_servers: Vec::new(),
            replicate_queue_mb: default_replicate_queue_mb(),
            discover_author_servers: default_discover_author_servers(),
            discover_own_servers: default_discover_own_servers(),
            social_plaintext: SocialPlaintextBucketConfig::default(),
        };

        let read = config.all_read_servers();
        let mut expected = default_read_servers();
        expected.extend(default_write_servers());
        let expected = dedup_preserve_order(expected);
        assert_eq!(read, expected);
        assert_eq!(
            read.first().map(String::as_str),
            Some("https://cdn.iris.to")
        );

        let write = config.all_write_servers();
        assert_eq!(write, default_write_servers());
    }

    #[test]
    fn test_disabled_sources_preserve_lists_but_return_no_active_endpoints() {
        let nostr = NostrConfig {
            enabled: false,
            relays: vec!["wss://relay.example".to_string()],
            ..NostrConfig::default()
        };
        assert!(nostr.active_relays().is_empty());

        let blossom = BlossomConfig {
            enabled: false,
            servers: vec!["https://legacy.server".to_string()],
            read_servers: vec!["https://read.example".to_string()],
            write_servers: vec!["https://write.example".to_string()],
            max_upload_mb: default_max_upload_mb(),
            require_random_untrusted_ingest: default_require_random_untrusted_ingest(),
            optimistic_uploads: default_optimistic_uploads(),
            replicate_servers: Vec::new(),
            replicate_queue_mb: default_replicate_queue_mb(),
            discover_author_servers: default_discover_author_servers(),
            discover_own_servers: default_discover_own_servers(),
            social_plaintext: SocialPlaintextBucketConfig::default(),
        };
        assert!(blossom.all_read_servers().is_empty());
        assert!(blossom.all_write_servers().is_empty());
    }

    #[test]
    fn fips_local_only_event_transport_never_exposes_direct_relays() {
        let nostr = NostrConfig {
            relays: vec!["wss://must-not-open.example".to_string()],
            event_transport: NostrEventTransport::FipsLocalOnly,
            ..NostrConfig::default()
        };

        assert!(nostr.active_relays().is_empty());
    }

    #[test]
    fn retained_roots_do_not_implicitly_open_routed_pubsub_admission() {
        assert_eq!(
            NostrConfig::default().fips_pubsub_max_inbound_routed_peers,
            0
        );
        let closed: NostrConfig =
            toml::from_str("retained_roots = ['author/releases/app']").unwrap();
        assert_eq!(closed.fips_pubsub_max_inbound_routed_peers, 0);
        let open: NostrConfig =
            toml::from_str("fips_pubsub_max_inbound_routed_peers = 16").unwrap();
        let roundtrip: NostrConfig = toml::from_str(&toml::to_string(&open).unwrap()).unwrap();
        assert_eq!(roundtrip.fips_pubsub_max_inbound_routed_peers, 16);
    }

    #[test]
    fn fips_trusted_raters_are_optional_and_preserved_as_configured() {
        let defaults = toml::Value::try_from(NostrConfig::default()).unwrap();
        assert_eq!(
            defaults
                .get("fips_trusted_raters")
                .and_then(toml::Value::as_array),
            Some(&Vec::new()),
            "external raters must be explicit and default to an empty list"
        );
        let keys = nostr::Keys::generate();
        let hex = keys.public_key().to_hex();
        let npub = nostr::nips::nip19::ToBech32::to_bech32(&keys.public_key()).unwrap();
        let config: NostrConfig =
            toml::from_str(&format!("fips_trusted_raters = [\"{hex}\", \"{npub}\"]")).unwrap();
        let encoded = toml::Value::try_from(config).unwrap();
        assert_eq!(
            encoded
                .get("fips_trusted_raters")
                .and_then(toml::Value::as_array),
            Some(&vec![toml::Value::String(hex), toml::Value::String(npub)])
        );
    }

    #[test]
    fn nostr_decentralized_pubsub_requires_config_and_feature() {
        let default_nostr = NostrConfig::default();
        assert!(!default_nostr.decentralized_pubsub);
        assert!(!default_nostr.decentralized_pubsub_enabled());
        assert!(default_nostr.fips_pubsub_peers.is_empty());

        let enabled: NostrConfig = toml::from_str("decentralized_pubsub = true")
            .expect("parse decentralized pubsub nostr config");
        assert!(enabled.decentralized_pubsub);
        assert_eq!(
            enabled.decentralized_pubsub_max_event_bytes,
            nostr_pubsub_fips::FIPS_NOSTR_PUBSUB_MAX_FRAME_BYTES
        );
        assert_eq!(
            enabled.decentralized_pubsub_enabled(),
            cfg!(feature = "experimental-decentralized-pubsub")
        );

        let disabled: NostrConfig = toml::from_str(
            r#"
enabled = false
decentralized_pubsub = true
"#,
        )
        .expect("parse disabled decentralized pubsub nostr config");
        assert!(!disabled.decentralized_pubsub_enabled());

        let alias: NostrConfig =
            toml::from_str("relayless_pubsub = true").expect("parse compatibility pubsub alias");
        assert!(alias.decentralized_pubsub);

        let tuned: NostrConfig = toml::from_str(
            r#"
decentralized_pubsub = true
decentralized_pubsub_max_event_bytes = 4096
fips_pubsub_peers = ["known-service-identity"]
"#,
        )
        .expect("parse tuned decentralized pubsub config");
        assert_eq!(tuned.decentralized_pubsub_max_event_bytes, 4096);
        assert_eq!(tuned.fips_pubsub_peers, ["known-service-identity"]);
    }

    #[test]
    fn server_defaults_enable_fips_udp_and_feature_gated_webrtc() {
        let server = ServerConfig::default();

        assert!(server.enable_fips);
        assert!(server.enable_fips_udp);
        assert!(server.fips_udp_bind_addr.is_none());
        assert!(!server.fips_udp_public);
        assert!(server.fips_udp_external_addr.is_none());
        assert_eq!(server.enable_fips_webrtc, cfg!(feature = "fips-webrtc"));
        assert!(server.fips_ethernet_interfaces.is_empty());
        assert!(server.fetch_from_fips_peers);
        assert!(server.fips_relays.is_none());
        assert!(server.fips_websocket_seed_urls.is_none());
        assert_eq!(
            server.resolved_fips_websocket_seed_urls(),
            if cfg!(feature = "fips-webrtc") {
                vec![
                    "wss://fips1.iris.to/fips".to_string(),
                    "wss://fips2.iris.to/fips".to_string(),
                ]
            } else {
                Vec::new()
            }
        );
        assert!(server.fips_peers.is_empty());
        assert_eq!(server.fips_discovery_scope, "fips-overlay-v1");
        assert_eq!(server.fips_open_discovery_max_pending, 0);
        assert!(server.fips_local_rendezvous_addr.is_none());
        assert!(server.enable_fips_lan_discovery);
        assert_eq!(server.fips_request_timeout_ms, 5_500);
    }

    #[test]
    fn server_config_reads_fips_overrides() {
        let config: Config = toml::from_str(
            r#"
[server]
enable_fips = true
fips_discovery_scope = "test-hashtree"
fips_open_discovery_max_pending = 32
fips_local_rendezvous_addr = "127.0.0.1:32111"
enable_fips_lan_discovery = false
fips_relays = ["wss://fips.example"]
fips_websocket_seed_urls = ["wss://seed.example/fips", "wss://seed.example/fips/"]
fips_peers = [
  { npub = "npub1origin", udp_addresses = ["udp:192.0.2.10:2121"] },
  { npub = "npub1cache" },
]
enable_fips_udp = false
fips_udp_bind_addr = "0.0.0.0:2121"
fips_udp_public = true
fips_udp_external_addr = "198.19.77.10:2121"
enable_fips_webrtc = true
fips_ethernet_interfaces = ["eth0"]
fetch_from_fips_peers = false
fips_request_timeout_ms = 42
"#,
        )
        .unwrap();

        assert!(config.server.enable_fips);
        assert_eq!(config.server.fips_discovery_scope, "test-hashtree");
        assert_eq!(config.server.fips_open_discovery_max_pending, 32);
        assert_eq!(
            config.server.fips_local_rendezvous_addr.as_deref(),
            Some("127.0.0.1:32111")
        );
        assert!(!config.server.enable_fips_lan_discovery);
        assert_eq!(
            config.server.fips_relays,
            Some(vec!["wss://fips.example".to_string()])
        );
        assert_eq!(
            config.server.resolved_fips_websocket_seed_urls(),
            ["wss://seed.example/fips"]
        );
        assert_eq!(
            config.server.fips_peers,
            [
                ConfiguredFipsPeer {
                    npub: "npub1origin".to_string(),
                    udp_addresses: vec!["udp:192.0.2.10:2121".to_string()],
                },
                ConfiguredFipsPeer {
                    npub: "npub1cache".to_string(),
                    udp_addresses: Vec::new(),
                },
            ]
        );
        assert!(!config.server.enable_fips_udp);
        assert_eq!(
            config.server.fips_udp_bind_addr.as_deref(),
            Some("0.0.0.0:2121")
        );
        assert!(config.server.fips_udp_public);
        assert_eq!(
            config.server.fips_udp_external_addr.as_deref(),
            Some("198.19.77.10:2121")
        );
        assert!(config.server.enable_fips_webrtc);
        assert_eq!(config.server.fips_ethernet_interfaces, ["eth0"]);
        assert!(!config.server.fetch_from_fips_peers);
        assert_eq!(config.server.fips_request_timeout_ms, 42);
    }

    #[test]
    fn server_config_accepts_legacy_http_fips_fetch_name() {
        let config: Config = toml::from_str(
            r#"
[server]
http_fips_fetch = false
"#,
        )
        .unwrap();

        assert!(!config.server.fetch_from_fips_peers);
    }

    #[test]
    fn fips_relay_resolution_prefers_fips_relays_then_nostr() {
        let active_nostr = vec!["wss://nostr.example".to_string()];
        let mut server = ServerConfig::default();

        assert_eq!(
            server.resolved_fips_relays(&active_nostr),
            [
                "wss://nostr.example",
                "wss://temp.iris.to",
                "wss://relay.primal.net"
            ]
        );

        server.fips_relays = Some(vec!["wss://fips.example".to_string()]);
        assert_eq!(
            server.resolved_fips_relays(&["wss://ignored.example".to_string()]),
            ["wss://fips.example"]
        );
    }

    #[test]
    fn explicit_fips_relay_resolution_is_exact_and_normalized() {
        let server = ServerConfig {
            fips_relays: Some(vec![
                "wss://temp.iris.to/".to_string(),
                " wss://relay.primal.net ".to_string(),
                "wss://temp.iris.to".to_string(),
                "wss://extra.example".to_string(),
            ]),
            ..ServerConfig::default()
        };

        assert_eq!(
            server.resolved_fips_relays(&[]),
            [
                "wss://temp.iris.to",
                "wss://relay.primal.net",
                "wss://extra.example"
            ]
        );
    }

    #[test]
    fn explicit_empty_fips_relays_disable_all_relay_discovery() {
        let config: Config = toml::from_str(
            r#"
[server]
enable_fips = true
enable_fips_udp = false
enable_fips_webrtc = false
fips_ethernet_interfaces = ["eth0"]
fips_relays = []

[nostr]
relays = ["wss://must-not-open.example"]
event_transport = "fips-local-only"
"#,
        )
        .unwrap();

        assert_eq!(config.server.fips_relays, Some(Vec::new()));
        assert_eq!(
            config.nostr.event_transport,
            NostrEventTransport::FipsLocalOnly
        );
        assert!(config.nostr.active_relays().is_empty());
        assert!(config
            .server
            .resolved_fips_relays(&["wss://must-not-open.example".to_string()])
            .is_empty());
    }

    #[test]
    fn social_plaintext_bucket_config_defaults_and_toml_parse() {
        let default_cfg: Config = toml::from_str("").unwrap();
        assert!(!default_cfg.blossom.social_plaintext.enabled);
        assert_eq!(default_cfg.blossom.social_plaintext.max_size_gb, 1000);
        assert_eq!(
            default_cfg.blossom.social_plaintext.per_author_soft_cap_mb,
            2048
        );
        assert_eq!(
            default_cfg.blossom.social_plaintext.per_author_hard_cap_mb,
            10240
        );
        assert!(default_cfg.blossom.social_plaintext.purge_removed_authors);
        assert!(default_cfg.blossom.social_plaintext.allowlist_url.is_none());

        let parsed: Config = toml::from_str(
            r#"
[blossom.social_plaintext]
enabled = true
max_size_gb = 1000
per_author_soft_cap_mb = 4096
per_author_hard_cap_mb = 20480
allowlist_url = "http://127.0.0.1:3001/allowlist"
allowlist_refresh_secs = 120
eviction_interval_secs = 30
purge_removed_authors = true
"#,
        )
        .unwrap();
        let sp = &parsed.blossom.social_plaintext;
        assert!(sp.enabled);
        assert_eq!(sp.max_size_gb, 1000);
        assert_eq!(sp.per_author_soft_cap_mb, 4096);
        assert_eq!(sp.per_author_hard_cap_mb, 20480);
        assert_eq!(
            sp.allowlist_url.as_deref(),
            Some("http://127.0.0.1:3001/allowlist")
        );
        assert_eq!(sp.allowlist_refresh_secs, 120);
        assert_eq!(sp.eviction_interval_secs, 30);
        assert!(sp.purge_removed_authors);
    }
}
