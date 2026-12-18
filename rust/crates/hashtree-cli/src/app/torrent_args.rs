use clap::{Args, Subcommand, ValueEnum};
use std::{net::SocketAddr, path::PathBuf};

#[derive(Subcommand)]
pub(crate) enum TorrentCommand {
    /// Discover and rank live Nostr VPN paid exit offers (kind 37196 + kind 7368 ratings)
    Exits {
        /// Override Nostr relay URL for exit discovery (repeatable)
        #[arg(long)]
        relay: Vec<String>,
        /// Maximum price in msat/GB for automatic ranking (default: 100000 = 100 sat/GB)
        #[arg(long, default_value_t = hashtree_nvpn_exit::AUTO_EXIT_MAX_PRICE_MSAT_PER_GB)]
        max_price_msat_per_gb: u64,
        /// Discovery query timeout in seconds
        #[arg(long, default_value_t = 6)]
        timeout: u64,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Reclaim unspent Cashu Spilman exit channel change or refund expired channels
    Reclaim {
        /// Minimum seconds after cooperative close before polling mint restore
        #[arg(long, default_value_t = 5)]
        min_close_age_secs: u64,
        /// Print reclaimed cashuA tokens to stdout instead of depositing into htree-cashu
        #[arg(long)]
        print_tokens: bool,
    },
    /// List files in a .torrent (offline) or inspect a magnet URI via Nostr VPN exits / peers
    Inspect {
        /// Local .torrent file path, magnet:? URI, or 40/64-char hex infohash
        torrent: String,
        #[command(flatten)]
        network: NetworkArgs,
        #[command(flatten)]
        nvpn: NvpnExitArgs,
    },
    /// Create torrent metadata from a locally available immutable snapshot
    Export {
        #[command(flatten)]
        snapshot: SnapshotArgs,
        #[arg(short, long)]
        output: PathBuf,
        /// Publish an interoperable NIP-35 kind:2003 listing with Hashtree bridge tags to Nostr relays
        #[arg(long)]
        announce: bool,
    },
    /// Seed a locally available immutable snapshot over BitTorrent until interrupted (requires --features bittorrent)
    #[cfg(feature = "bittorrent")]
    Seed {
        #[command(flatten)]
        snapshot: SnapshotArgs,
        /// Optional .torrent destination (must not already exist)
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[command(flatten)]
        network: NetworkArgs,
        #[command(flatten)]
        paid: PaidSeedArgs,
    },
    /// Read a selected file or byte range from a .torrent or magnet
    Get {
        source: String,
        /// Exact path from 'torrent inspect', or numeric file index
        file: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        /// Byte count; omitted means through the end of the file
        #[arg(long)]
        length: Option<u64>,
        /// Destination must not exist; omitted writes binary data to stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[command(flatten)]
        network: NetworkArgs,
        #[command(flatten)]
        nvpn: NvpnExitArgs,
        #[cfg(feature = "bittorrent")]
        #[command(flatten)]
        paid: PaidClientArgs,
    },
    /// Import one file (or the entire torrent tree) into Hashtree storage and pin it
    Import {
        source: String,
        /// Exact path or file index; omit to import the entire torrent file/directory tree
        file: Option<String>,
        /// Store imported content publicly, without hashtree encryption
        #[arg(long)]
        unencrypted: bool,
        /// Publish the imported root under a mutable Nostr name (npub/<name>)
        #[arg(long)]
        publish: Option<String>,
        /// Publish an interoperable NIP-35 kind:2003 mirror hint to configured Nostr relays
        #[arg(long)]
        announce: bool,
        /// After importing, keep serving blobs on the Hashtree FIPS network with pay-to-retrieve Cashu earnings
        #[arg(long)]
        share_paid: bool,
        #[command(flatten)]
        share: SharePaidArgs,
        #[command(flatten)]
        network: NetworkArgs,
        #[command(flatten)]
        nvpn: NvpnExitArgs,
        #[cfg(feature = "bittorrent")]
        #[command(flatten)]
        paid: PaidClientArgs,
    },
    /// Import a torrent (via nvpn exits or peers) or take an existing nhash and share it on the Hashtree network with pay-to-retrieve earnings
    Share {
        /// Magnet URI, .torrent file, or local immutable nhash/hash to share
        source: String,
        /// Optional exact path or file index when importing a torrent
        file: Option<String>,
        /// Store imported content publicly, without hashtree encryption
        #[arg(long)]
        unencrypted: bool,
        /// Publish the shared root under a mutable Nostr name (npub/<name>)
        #[arg(long)]
        publish: Option<String>,
        /// Publish an interoperable NIP-35 kind:2003 mirror hint to configured Nostr relays
        #[arg(long)]
        announce: bool,
        #[command(flatten)]
        share: SharePaidArgs,
        #[command(flatten)]
        network: NetworkArgs,
        #[command(flatten)]
        nvpn: NvpnExitArgs,
    },
    /// Zero-copy index an existing downloads/seedbox directory (qBittorrent/Transmission/rTorrent) for seeding without copying bytes into LMDB
    Watch {
        /// Directory or file path to index zero-copy and register as a watch directory
        path: PathBuf,
        /// Only index once without registering as a persistent watch directory
        #[arg(long)]
        once: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect or manage zero-copy seeded torrents in the local htree seedbox index
    Seedbox {
        #[command(subcommand)]
        action: SeedboxCommand,
    },
}

#[derive(Subcommand)]
pub(crate) enum SeedboxCommand {
    /// List all zero-copy and manual seeded torrents
    List {
        #[arg(long)]
        json: bool,
    },
    /// Scan all configured watch directories now
    Scan {
        #[arg(long)]
        json: bool,
    },
    /// Remove a torrent entry from the seedbox index (never deletes user files on disk)
    Remove {
        id: String,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum TorrentFormat {
    V1,
    V2,
    Hybrid,
}

#[derive(Args)]
pub(crate) struct SnapshotArgs {
    /// Immutable nhash or raw hash; mutable names must first be resolved explicitly
    pub cid: String,
    /// Public file/folder name, or org/repo@commit for a pinned hybrid release
    #[arg(long)]
    pub name: String,
    /// Explicitly publish decrypted bytes from encrypted content
    #[arg(long)]
    pub allow_plaintext: bool,
    #[arg(long, value_enum, default_value = "hybrid")]
    pub format: TorrentFormat,
    /// Override automatic sizing and use the legacy layout to reproduce older exports
    #[arg(long)]
    pub piece_size: Option<usize>,
}

impl SnapshotArgs {
    pub fn root_name(&self) -> String {
        if matches!(self.format, TorrentFormat::Hybrid) && self.piece_size.is_none() {
            hashtree_bittorrent::metainfo::packing_name(&self.name)
        } else {
            self.name.clone()
        }
    }
}

#[derive(Args, Clone, Debug)]
pub(crate) struct NetworkArgs {
    /// TCP/uTP listen address; set a reachable interface for public seeding
    #[arg(long, default_value = "127.0.0.1:0")]
    pub listen: SocketAddr,
    /// Connect to a numeric peer address (repeatable)
    #[arg(long)]
    pub peer: Vec<SocketAddr>,
    /// Enable DHT discovery
    #[arg(long)]
    pub dht: bool,
    /// Numeric DHT bootstrap address (repeatable; requires --dht)
    #[arg(long, requires = "dht")]
    pub bootstrap: Vec<SocketAddr>,
    /// Allow tracker URLs supplied by the torrent or magnet
    #[arg(long)]
    pub trackers: bool,
    /// Optional HTTP BEP 19 web seed URL (repeatable)
    #[arg(long)]
    pub web_seed: Vec<String>,
    /// Maximum bytes retained in the in-memory piece cache
    #[arg(long, default_value_t = 67108864)]
    pub cache_bytes: usize,
    /// Timeout for each range/metadata request, in seconds
    #[arg(long, default_value_t = 60)]
    pub timeout: u64,
    /// Maximum concurrent peer connections
    #[arg(long, default_value_t = 40)]
    pub connections: u16,
    /// Bytes per second; 0 is unlimited
    #[arg(long, default_value_t = 0)]
    pub upload_limit: u32,
    /// Bytes per second; 0 is unlimited
    #[arg(long, default_value_t = 0)]
    pub download_limit: u32,
    /// Skip Hashtree / FIPS lookup and go directly to BitTorrent peers
    #[arg(long)]
    pub no_hashtree: bool,
}

impl NetworkArgs {
    pub fn options(&self) -> hashtree_bittorrent::NetworkOptions {
        hashtree_bittorrent::NetworkOptions {
            listen: self.listen,
            peers: self.peer.clone(),
            dht: self.dht,
            bootstrap: self.bootstrap.clone(),
            trackers: self.trackers,
            cache_bytes: self.cache_bytes,
            timeout: std::time::Duration::from_secs(self.timeout),
            connections: self.connections,
            upload_limit: self.upload_limit,
            download_limit: self.download_limit,
        }
    }
}

#[derive(Args, Clone, Debug, Default)]
pub(crate) struct NvpnExitArgs {
    /// Tunnel BitTorrent peers, trackers, DHT, and HTTP web seeds through Nostr VPN paid exit nodes (userspace FIPS + Cashu Spilman; no root/TUN)
    #[arg(long)]
    pub via_nvpn: bool,
    /// Preferred exit seller npub or hex pubkey (repeatable; implies --via-nvpn)
    #[arg(long = "exit")]
    pub exits_preferred: Vec<String>,
    /// Number of concurrent Nostr VPN exit legs (1..=4; defaults to 2 in auto mode)
    #[arg(long)]
    pub exits: Option<usize>,
    /// Maximum exit price in msat/GB for automatic selection (default: 100000 = 100 sat/GB)
    #[arg(long, default_value_t = hashtree_nvpn_exit::AUTO_EXIT_MAX_PRICE_MSAT_PER_GB)]
    pub max_exit_price_msat_per_gb: u64,
    /// Per-leg Spilman channel capacity cap in sat (default: 8 multi-exit, 16 single-exit)
    #[arg(long)]
    pub exit_capacity_sat: Option<u64>,
    /// Fund exit Spilman channel directly with a Cashu token (cashuA.../cashuB...) instead of htree-cashu
    #[arg(long)]
    pub cashu_token: Option<String>,
    /// Override Nostr relay URL for kind 37196 / 7368 exit discovery (repeatable)
    #[arg(long = "exit-relay")]
    pub exit_relays: Vec<String>,
    /// Override FIPS WebSocket bootstrap seed URL (repeatable)
    #[arg(long = "fips-seed")]
    pub fips_seeds: Vec<String>,
}

impl NvpnExitArgs {
    pub fn enabled(&self) -> bool {
        self.via_nvpn
            || !self.exits_preferred.is_empty()
            || self.exits.is_some()
            || self.cashu_token.is_some()
    }
}

#[derive(Args, Clone, Debug, Default)]
pub(crate) struct SharePaidArgs {
    /// Serve only paying peers over hashtree.paid-blob/1 (disable free hashtree.blob/1 responses)
    #[arg(long)]
    pub paying_only: bool,
    /// Accepted Cashu mint URL for paid retrieval sharing (repeatable; defaults to configured mints)
    #[arg(long = "share-mint")]
    pub share_mint: Vec<String>,
    /// Tariff numerator in msat for paid Hashtree sharing
    #[arg(long)]
    pub share_price_msat: Option<u64>,
    /// Tariff denominator in bytes for paid Hashtree sharing
    #[arg(long)]
    pub share_price_per_bytes: Option<u64>,
    /// Minimum price per blob in msat for paid Hashtree sharing
    #[arg(long)]
    pub share_min_price_msat: Option<u64>,
    /// Smallest Cashu top-up accepted in sat for paid Hashtree sharing
    #[arg(long)]
    pub share_min_topup_sat: Option<u64>,
    /// Grace in msat served before payment to authenticated FIPS peers
    #[arg(long)]
    pub share_grace_msat: Option<u64>,
}

#[cfg(feature = "bittorrent")]
#[derive(Args, Default)]
pub(crate) struct PaidSeedArgs {
    /// Enable opt-in BEP 10 ht_pay paid seeding (zero grace for strangers)
    #[arg(long)]
    pub paid: bool,
    /// Also serve ordinary BitTorrent peers without ht_pay for free
    #[arg(long, requires = "paid")]
    pub allow_free_peers: bool,
    /// Accepted Cashu mint URL (repeatable; defaults to configured mints)
    #[arg(long, requires = "paid")]
    pub mint: Vec<String>,
    /// Tariff numerator in msat (defaults to [paid_retrieval.provider] or 1)
    #[arg(long, requires = "paid")]
    pub price_msat: Option<u64>,
    /// Tariff denominator in bytes (defaults to [paid_retrieval.provider] or 10240)
    #[arg(long, requires = "paid")]
    pub price_per_bytes: Option<u64>,
    /// Minimum price per paid piece or block in msat
    #[arg(long, requires = "paid")]
    pub min_price_msat: Option<u64>,
    /// Smallest Cashu top-up accepted, in sat
    #[arg(long, requires = "paid")]
    pub min_topup_sat: Option<u64>,
    /// Private file storing the seller's static X25519 identity key
    #[arg(long, requires = "paid")]
    pub seller_key_file: Option<PathBuf>,
    /// Directory for the paid BitTorrent seller ledger
    #[arg(long, requires = "paid")]
    pub ledger_dir: Option<PathBuf>,
}

#[cfg(feature = "bittorrent")]
#[derive(Args, Default)]
pub(crate) struct PaidClientArgs {
    /// Enable opt-in BEP 10 ht_pay purchasing when free peers do not supply data
    #[arg(long)]
    pub pay: bool,
    /// Pin the seller's X25519 public key (64 hex chars) before authenticating
    #[arg(long, requires = "pay")]
    pub seller_key: Option<String>,
    /// Trusted Cashu mint URL (repeatable; defaults to configured mints)
    #[arg(long, requires = "pay")]
    pub mint: Vec<String>,
    /// Maximum accepted tariff numerator in msat
    #[arg(long, requires = "pay")]
    pub max_price_msat: Option<u64>,
    /// Maximum accepted tariff denominator in bytes
    #[arg(long, requires = "pay")]
    pub max_price_per_bytes: Option<u64>,
    /// Maximum accepted minimum price per paid piece or block in msat
    #[arg(long, requires = "pay")]
    pub max_min_price_msat: Option<u64>,
    /// Cashu top-up size per funding request, in sat
    #[arg(long, requires = "pay")]
    pub topup_sat: Option<u64>,
    /// Maximum prepaid balance held with one seller, in msat
    #[arg(long, requires = "pay")]
    pub max_prepaid_msat: Option<u64>,
    /// Maximum unexplained loss with one seller before blocking, in msat
    #[arg(long, requires = "pay")]
    pub max_loss_msat: Option<u64>,
    /// Cumulative lifetime spending limit for paid BitTorrent, in sat
    #[arg(long, requires = "pay")]
    pub spending_limit_sat: Option<u64>,
    /// On hybrid torrents, buy verified 16 KiB BEP 52 v2 leaves instead of v1 pieces
    #[arg(long, requires = "pay")]
    pub prefer_v2_blocks: bool,
}
