use clap::{Args, Subcommand, ValueEnum};
use std::{net::SocketAddr, path::PathBuf};

#[derive(Subcommand)]
pub(crate) enum TorrentCommand {
    /// List files in a .torrent without opening network connections
    Inspect { torrent: PathBuf },
    /// Create torrent metadata from a locally available immutable snapshot
    Export {
        #[command(flatten)]
        snapshot: SnapshotArgs,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Seed a locally available immutable snapshot until interrupted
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
        paid: PaidClientArgs,
    },
    /// Import one file into normal encrypted hashtree storage and pin it
    Import {
        source: String,
        file: String,
        /// Store imported content publicly, without hashtree encryption
        #[arg(long)]
        unencrypted: bool,
        #[command(flatten)]
        network: NetworkArgs,
        #[command(flatten)]
        paid: PaidClientArgs,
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
    /// Public torrent file/directory name
    #[arg(long)]
    pub name: String,
    /// Explicitly publish decrypted bytes from encrypted content
    #[arg(long)]
    pub allow_plaintext: bool,
    #[arg(long, value_enum, default_value = "hybrid")]
    pub format: TorrentFormat,
    #[arg(long, default_value_t = 262144)]
    pub piece_size: usize,
}

#[derive(Args)]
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
    /// Maximum bytes retained in the in-memory piece cache
    #[arg(long, default_value_t = 67108864)]
    pub cache_bytes: usize,
    /// Timeout for each range/metadata request, in seconds
    #[arg(long, default_value_t = 60)]
    pub timeout: u64,
    #[arg(long, default_value_t = 40)]
    pub connections: u16,
    /// Bytes per second; 0 is unlimited
    #[arg(long, default_value_t = 0)]
    pub upload_limit: u32,
    /// Bytes per second; 0 is unlimited
    #[arg(long, default_value_t = 0)]
    pub download_limit: u32,
}

impl NetworkArgs {
    pub fn options(self) -> hashtree_bittorrent::NetworkOptions {
        hashtree_bittorrent::NetworkOptions {
            listen: self.listen,
            peers: self.peer,
            dht: self.dht,
            bootstrap: self.bootstrap,
            trackers: self.trackers,
            cache_bytes: self.cache_bytes,
            timeout: std::time::Duration::from_secs(self.timeout),
            connections: self.connections,
            upload_limit: self.upload_limit,
            download_limit: self.download_limit,
        }
    }
}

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
