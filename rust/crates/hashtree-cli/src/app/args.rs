use super::deferred_subcommand::DeferredSubcommand;
use clap::{Args, Parser, Subcommand, ValueEnum};
use git_remote_htree::nostr_client::{IssueStateFilter, PullRequestStateFilter};
use std::path::PathBuf;

const CLI_HELP_TEMPLATE: &str = "\
{about-with-newline}\
\n{usage-heading} {usage}\n\n\
Options:\n\
{options}\
{after-help}";

#[cfg(feature = "fuse")]
const CLI_GROUPED_COMMANDS: &str = "\
\nDaemon Commands:
  start        Start the hashtree daemon
  reload       Reload daemon config by restarting with saved launch args
  stop         Stop the hashtree daemon
  status       Show daemon status (peers, storage, etc.)
  peer         Show connected P2P peers

Content Commands:
  add          Add file or directory to hashtree (like ipfs add)
  pwa          Capture an installable web app into hashtree
  load         Load/prefetch content into local hashtree storage
  get          Download content by CID, URL or name
  search       Find public trees in your social graph
  cat          Output file content to stdout (like cat)
  push         Push content to file servers (Blossom)
  blossom      Inspect or publish BUD-03 (kind 10063) Blossom server lists
  info         Get information about a CID

Storage Commands:
  pin          Pin content
  unpin        Unpin content
  pins         List all pinned content
  stats        Get storage statistics
  gc           Run garbage collection
  storage      Manage storage limits and eviction
  mount        Mount a hashtree via FUSE
  mounts       List active hashtree mounts

Publishing & Git Commands:
  clone        Find and clone a Git repository
  publish      Publish a hash to Nostr under a ref name
  release      Manage published release trees
  repos        List published git repositories for yourself or another user
  pr           Pull request management
  issue        Issue management
  ci           Inspect and trigger Nostr CI checks

Update Commands:
  install      Install or upgrade an app from a hashtree release
  update       Self-update the htree binary itself

Identity & Social Commands:
  user         Show, list or add Nostr identities
  profile      Show or update your Nostr profile
  mirror       Manage mirrored authors
  nostr-index  Query local Nostr event indexes
  follow       Follow a user (adds to your contact list)
  unfollow     Unfollow a user (removes from your contact list)
  following    List users you follow
  mute         Mute a user (adds to your mute list)
  unmute       Unmute a user (removes from your mute list)
  muted        List users you mute
  socialgraph  Social graph utilities

Wallet Commands:
  cashu        Manage Cashu wallet and accepted mints
  paid         Show and settle paid retrieval accounts

General Commands:
  help         Print this message or the help of the given subcommand(s)";

#[cfg(not(feature = "fuse"))]
const CLI_GROUPED_COMMANDS: &str = "\
\nDaemon Commands:
  start        Start the hashtree daemon
  reload       Reload daemon config by restarting with saved launch args
  stop         Stop the hashtree daemon
  status       Show daemon status (peers, storage, etc.)
  peer         Show connected P2P peers

Content Commands:
  add          Add file or directory to hashtree (like ipfs add)
  pwa          Capture an installable web app into hashtree
  load         Load/prefetch content into local hashtree storage
  get          Download content by CID, URL or name
  search       Find public trees in your social graph
  cat          Output file content to stdout (like cat)
  push         Push content to file servers (Blossom)
  blossom      Inspect or publish BUD-03 (kind 10063) Blossom server lists
  info         Get information about a CID

Storage Commands:
  pin          Pin content
  unpin        Unpin content
  pins         List all pinned content
  stats        Get storage statistics
  gc           Run garbage collection
  storage      Manage storage limits and eviction
  mounts       List active hashtree mounts

Publishing & Git Commands:
  clone        Find and clone a Git repository
  publish      Publish a hash to Nostr under a ref name
  release      Manage published release trees
  repos        List published git repositories for yourself or another user
  pr           Pull request management
  issue        Issue management
  ci           Inspect and trigger Nostr CI checks

Update Commands:
  install      Install or upgrade an app from a hashtree release
  update       Self-update the htree binary itself

Identity & Social Commands:
  user         Show, list or add Nostr identities
  profile      Show or update your Nostr profile
  mirror       Manage mirrored authors
  nostr-index  Query local Nostr event indexes
  follow       Follow a user (adds to your contact list)
  unfollow     Unfollow a user (removes from your contact list)
  following    List users you follow
  mute         Mute a user (adds to your mute list)
  unmute       Unmute a user (removes from your mute list)
  muted        List users you mute
  socialgraph  Social graph utilities

Wallet Commands:
  cashu        Manage Cashu wallet and accepted mints
  paid         Show and settle paid retrieval accounts

General Commands:
  help         Print this message or the help of the given subcommand(s)";

#[derive(Parser)]
#[command(name = "htree")]
#[command(version)]
#[command(about = "Content-addressed filesystem", long_about = None)]
#[command(help_template = CLI_HELP_TEMPLATE)]
#[command(after_help = grouped_commands())]
pub(crate) struct Cli {
    /// Data directory (default: ~/.hashtree/data)
    #[arg(long, global = true, env = "HTREE_DATA_DIR")]
    pub(crate) data_dir: Option<PathBuf>,

    /// Sign once with a saved npub, alias or 'project' (local htree.publisher)
    #[arg(long = "as", global = true, value_name = "NPUB_OR_ALIAS")]
    pub(crate) signer: Option<String>,

    /// Sign once with a Nostr secret (nsec1... or 64-hex) read from a regular file (or HTREE_NSEC_FILE)
    #[arg(long = "nsec-file", global = true, value_name = "PATH")]
    pub(crate) nsec_file: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Commands,
}

fn grouped_commands() -> String {
    #[cfg(feature = "bittorrent")]
    {
        format!("{CLI_GROUPED_COMMANDS}\n\nOptional Commands:\n  torrent      Import torrents or seed an immutable snapshot")
    }
    #[cfg(not(feature = "bittorrent"))]
    {
        CLI_GROUPED_COMMANDS.to_owned()
    }
}

impl Cli {
    /// Get the data directory, defaulting to ~/.hashtree/data
    pub(crate) fn data_dir(&self) -> PathBuf {
        self.data_dir
            .clone()
            .unwrap_or_else(|| hashtree_cli::config::get_hashtree_dir().join("data"))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum StartMode {
    Normal,
    #[value(alias = "signal-only")]
    Assist,
}

impl From<StartMode> for hashtree_cli::config::ServerMode {
    fn from(value: StartMode) -> Self {
        match value {
            StartMode::Normal => Self::Normal,
            StartMode::Assist => Self::Assist,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// BitTorrent import/get via Nostr VPN exits, paid Hashtree sharing, and optional libtorrent seeding
    Torrent {
        #[command(subcommand)]
        command: super::torrent_args::TorrentCommand,
    },
    // ── Daemon ──────────────────────────────────────────────
    /// Start the hashtree daemon
    Start {
        /// Override daemon bind address from config
        #[arg(long)]
        addr: Option<String>,
        /// Override Nostr relays (comma-separated)
        #[arg(long)]
        relays: Option<String>,
        /// Override daemon mode (`normal` or `assist`)
        #[arg(long, value_enum)]
        mode: Option<StartMode>,
        /// Run in background (daemonize)
        #[arg(long)]
        daemon: bool,
        /// Log file for daemon mode (default: ~/.hashtree/logs/htree.log)
        #[arg(long, requires = "daemon")]
        log_file: Option<PathBuf>,
        /// PID file for daemon mode (default: ~/.hashtree/htree.pid)
        #[arg(long, requires = "daemon")]
        pid_file: Option<PathBuf>,
    },

    /// Stop the hashtree daemon
    Stop {
        /// PID file (default: ~/.hashtree/htree.pid)
        #[arg(long)]
        pid_file: Option<PathBuf>,
    },

    /// Reload the hashtree daemon config by restarting the daemon
    Reload {
        /// PID file (default: ~/.hashtree/htree.pid)
        #[arg(long)]
        pid_file: Option<PathBuf>,
    },

    /// Show daemon status (peers, storage, etc.)
    Status {
        /// Daemon address (default: 127.0.0.1:8080)
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: String,
    },

    /// Show connected P2P peers
    Peer {
        /// Daemon address (default: 127.0.0.1:8080)
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: String,
    },

    // ── Content ─────────────────────────────────────────────
    /// Add file or directory to hashtree (like ipfs add)
    Add {
        /// Path to file or directory
        path: PathBuf,
        /// Only compute hash, don't store
        #[arg(long)]
        only_hash: bool,
        /// Store as raw plaintext blobs without CHK encryption
        #[arg(long = "unencrypted", alias = "public")]
        unencrypted: bool,
        /// Write 32-byte CHK keys, which readers older than suite-prefixed
        /// keys can open
        #[arg(long, conflicts_with_all = ["unencrypted", "cache"])]
        legacy_keys: bool,
        /// Include files ignored by .gitignore and common OS junk filters
        #[arg(long)]
        no_ignore: bool,
        /// Publish to Nostr under this ref name (e.g., "mydata" -> npub.../mydata)
        #[arg(long)]
        publish: Option<String>,
        /// Override content chunk size in bytes for stored files
        #[arg(long)]
        chunk_size: Option<usize>,
        /// Store locally only; skip configured Blossom/file-server pushes
        #[arg(long, alias = "no-blossom-push")]
        local: bool,
        /// Private unchanged-file CID cache outside the input directory (Unix).
        /// Trusts file identity/change metadata and immutable local CAS retention.
        #[arg(long, conflicts_with = "only_hash")]
        cache: Option<PathBuf>,
    },

    /// Capture an installable web app into hashtree
    Pwa {
        #[command(subcommand)]
        command: PwaCommands,
    },

    /// Download content by CID, URL or a name in your social graph
    Get {
        /// CID, htree:// URL, tree name or publisher/tree[/path]
        cid: String,
        /// Output path (default: current dir, uses CID as filename)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Print choices instead of prompting when a publisher must be selected
        #[arg(long)]
        non_interactive: bool,
        /// Link key for link-visible trees (hex); a URL may carry it as #k=<hex>
        #[arg(long)]
        link_key: Option<String>,
    },

    /// Find public trees in your social graph without downloading
    Search {
        /// Tree name or publisher/tree
        query: String,
        /// Only show Git repositories
        #[arg(long)]
        git: bool,
        /// Seconds to observe live results (a quiet source is not a miss)
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=60))]
        wait: u64,
    },

    /// Find and clone a Git repository, keeping origin tied to its publisher
    Clone {
        /// htree:// URL, repository name or publisher/repository
        repository: String,
        /// Destination directory (defaults to the selected repository name)
        directory: Option<PathBuf>,
        /// Print choices instead of prompting when a publisher must be selected
        #[arg(long)]
        non_interactive: bool,
    },

    /// Load/prefetch content into local hashtree storage
    Load {
        /// CID or htree:// target to retrieve into local storage
        cid: String,
    },

    /// Output file content to stdout (like cat)
    Cat {
        /// CID, htree:// URL or publisher/tree/path to read
        cid: String,
        /// Link key for link-visible trees (hex); a URL may carry it as #k=<hex>
        #[arg(long)]
        link_key: Option<String>,
    },

    /// Push content to file servers (Blossom)
    Push {
        /// CID (hash or hash:key) to push
        cid: String,
        /// File server URL (overrides config)
        #[arg(long, short)]
        server: Option<String>,
        /// Send blob bodies even when the server's preflight says they exist
        #[arg(long)]
        force: bool,
        /// Push only the root blob, not the full reachable DAG
        #[arg(long)]
        shallow: bool,
        /// Upload changed DAG blocks relative to a root already retained by this server
        #[arg(long, conflicts_with = "shallow")]
        previous_root: Option<String>,
    },

    /// Inspect or publish BUD-03 (kind 10063) Blossom server lists
    Blossom {
        #[command(subcommand)]
        command: BlossomCommands,
    },

    /// Get information about a CID
    Info {
        /// CID to inspect
        cid: String,
    },

    // ── Pinning ─────────────────────────────────────────────
    /// Pin content
    Pin {
        /// CID, npub/repo, or htree:// target to pin
        cid: String,
    },

    /// Unpin content
    Unpin {
        /// CID, npub/repo, or htree:// target to unpin
        cid: String,
    },

    /// List all pinned content
    Pins,

    // ── Storage ─────────────────────────────────────────────
    /// Get storage statistics
    Stats {
        /// Daemon address for peer/network stats (default: 127.0.0.1:8080)
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: String,
    },

    /// Run garbage collection
    Gc,

    /// Manage storage limits and eviction
    Storage {
        #[command(subcommand)]
        command: DeferredSubcommand<StorageCommands>,
    },

    /// Mount a hashtree via FUSE
    #[cfg(feature = "fuse")]
    Mount {
        /// Target to mount (nhash, self/tree, npub/tree, or htree:// URL)
        target: String,
        /// Mount point directory (defaults to a new ./<target-name> directory; explicit mountpoints may be missing or empty)
        mountpoint: Option<PathBuf>,
        /// Visibility: public, link-visible, or private
        #[arg(long)]
        visibility: Option<String>,
        /// Link key for link-visible trees (hex)
        #[arg(long)]
        link_key: Option<String>,
        /// Use private visibility (NIP-44 to self)
        #[arg(long)]
        private: bool,
        /// Override Nostr relays (comma-separated)
        #[arg(long)]
        relays: Option<String>,
        /// Allow other users to access the mount
        #[arg(long)]
        allow_other: bool,
    },

    /// List active hashtree mounts
    Mounts {
        /// Print registry entries as JSON
        #[arg(long)]
        json: bool,
    },

    // ── Publishing & Git ────────────────────────────────────
    /// Publish a hash to Nostr under a ref name
    Publish {
        /// The ref name to publish under (e.g., "mydata" -> npub.../mydata)
        ref_name: String,
        /// The hash to publish (hex encoded)
        hash: String,
        /// Optional decryption key (hex encoded, for encrypted content)
        #[arg(long)]
        key: Option<String>,
    },

    /// Manage published release trees
    Release {
        #[command(subcommand)]
        command: ReleaseCommands,
    },

    /// Install or upgrade an app from a hashtree release reference
    Install {
        /// htree:// reference to the release latest pointer
        reference: String,
        /// Where to install (default: ~/.local/bin/<asset name> for plain
        /// binaries / binary-archives, current_exe()'s parent for app-bundle
        /// and appimage when in place)
        #[arg(long)]
        to: Option<PathBuf>,
        /// Don't download or install — just print the matched asset
        #[arg(long, conflicts_with = "download_only")]
        check: bool,
        /// Download only, don't install. Implies --to is the file path
        #[arg(long, conflicts_with = "check")]
        download_only: bool,
        /// Current installed version (used to compute "newer than" / skip
        /// re-install when --only-if-newer is set)
        #[arg(long, default_value = "0.0.0")]
        current_version: String,
        /// Override the target triple (defaults to the current host)
        #[arg(long)]
        target: Option<String>,
        /// Path within the release dir to read the manifest from
        #[arg(long, default_value = "release.json")]
        manifest_path: String,
        /// Override the asset kind (binary, app-bundle, appimage,
        /// binary-archive). Default: from manifest.
        #[arg(long)]
        kind: Option<String>,
        /// Set the executable bit after install (binary kind only)
        #[arg(long)]
        executable: bool,
        /// For binary-archive kind: name of the entry inside the archive
        /// to extract (eg `iris/iris`). Overrides manifest's `executable`.
        #[arg(long = "archive-entry")]
        archive_entry: Option<String>,
        /// Skip install if the manifest version is not newer than current
        #[arg(long)]
        only_if_newer: bool,
    },

    /// Self-update the htree binary itself.
    ///
    /// Refuses by default when the binary lives under a package-manager
    /// path (cargo, brew) so the package manager's metadata stays in sync.
    /// Pass `--force` to bypass and replace the binary directly.
    Update {
        /// Don't install, just print what would happen
        #[arg(long)]
        check: bool,
        /// Replace the binary in place even if it lives under cargo/brew
        #[arg(long)]
        force: bool,
    },

    /// Internal: detached background self-update check. Spawned by the
    /// startup hook; not meant to be run by users.
    #[command(hide = true, name = "__bg_check")]
    BgCheck,

    /// List published git repositories for yourself or another user
    Repos {
        /// Owner identity (defaults to self). Accepts alias, npub, or hex pubkey.
        owner: Option<String>,
    },

    /// Pull request management
    Pr {
        #[command(subcommand)]
        command: PrCommands,
    },

    /// Issue management
    Issue {
        #[command(subcommand)]
        command: IssueCommands,
    },

    /// Inspect and trigger Nostr CI checks
    Ci {
        #[command(subcommand)]
        command: CiCommands,
    },

    // ── Identity & Social ───────────────────────────────────
    /// Show your default identity (generate if absent), list saved identities or add one
    User {
        #[command(subcommand)]
        command: Option<UserCommands>,
        // Consume legacy arguments without echoing a secret in a Clap error.
        #[arg(hide = true)]
        identity: Option<String>,
    },

    /// Show or update your Nostr profile
    Profile {
        /// Set display name
        #[arg(long)]
        name: Option<String>,
        /// Set about/bio
        #[arg(long)]
        about: Option<String>,
        /// Set profile picture URL
        #[arg(long)]
        picture: Option<String>,
    },

    /// Manage mirrored authors
    Mirror {
        #[command(subcommand)]
        command: MirrorCommands,
    },

    /// Query local hashtree-backed Nostr event indexes
    NostrIndex {
        #[command(subcommand)]
        command: DeferredSubcommand<Box<NostrIndexCommands>>,
    },

    /// Follow a user (adds to your contact list)
    Follow {
        /// npub of user to follow
        npub: String,
    },

    /// Unfollow a user (removes from your contact list)
    Unfollow {
        /// npub of user to unfollow
        npub: String,
    },

    /// List users you follow
    Following,

    /// Mute a user (adds to your mute list)
    Mute {
        /// npub of user to mute
        npub: String,
        /// Optional reason to include in the mute list
        #[arg(long)]
        reason: Option<String>,
    },

    /// Unmute a user (removes from your mute list)
    Unmute {
        /// npub of user to unmute
        npub: String,
    },

    /// List users you mute
    Muted,

    /// Social graph utilities
    Socialgraph {
        #[command(subcommand)]
        command: DeferredSubcommand<SocialGraphCommands>,
    },

    // ── Wallet ──────────────────────────────────────────────
    /// Manage Cashu wallet and accepted mints
    Cashu {
        #[command(subcommand)]
        command: CashuCommands,
    },
    /// Show and settle paid retrieval accounts
    Paid {
        #[command(subcommand)]
        command: PaidCommands,
    },
}

#[derive(Subcommand)]
pub(crate) enum PaidCommands {
    /// Use peer credit earned from paid services
    Credit {
        #[command(subcommand)]
        command: CreditCommands,
    },
    /// Show balances, the spending limit, unresolved tokens and blocks
    Status {
        /// Daemon address (default: server.bind_address)
        #[arg(long)]
        addr: Option<String>,
    },
    /// Pay a blocked provider again, writing off the loss it was blocked for
    ClearBlock {
        /// The provider's name in [paid_retrieval.client]
        provider: String,
    },
    /// Resend unacknowledged payments and try unresolved tokens again
    Settle,
    /// Serve locally stored blobs over FIPS with pay-to-retrieve Cashu earnings (like web)
    Serve {
        /// Serve only paying peers (disable free hashtree.blob/1 responses)
        #[arg(long)]
        paying_only: bool,
        /// Accepted Cashu mint URL (repeatable; defaults to configured mints)
        #[arg(long)]
        mint: Vec<String>,
        /// Tariff numerator in msat (defaults to [paid_retrieval.provider] or 1 msat)
        #[arg(long)]
        price_msat: Option<u64>,
        /// Tariff denominator in bytes (defaults to [paid_retrieval.provider] or 10240 bytes)
        #[arg(long)]
        price_per_bytes: Option<u64>,
        /// Minimum price per blob in msat (defaults to [paid_retrieval.provider] or 10 msat)
        #[arg(long)]
        min_price_msat: Option<u64>,
        /// Smallest Cashu top-up accepted, in sat (default: 1)
        #[arg(long)]
        min_topup_sat: Option<u64>,
        /// Grace in msat served before payment to authenticated FIPS peers (default: 0)
        #[arg(long)]
        grace_msat: Option<u64>,
    },
}

#[derive(Subcommand)]
pub(crate) enum CreditCommands {
    /// Check the connection to your own Core Lightning wallet
    WalletStatus {
        #[arg(long)]
        receive_rpc: Option<std::path::PathBuf>,
    },
    /// Show earned credit, obligations and conversion fees
    Balance,
    /// Create the account once. Limits are amounts of issuer-local credit in sats.
    Init {
        #[arg(long)]
        trust: Vec<String>,
        #[arg(long, default_value_t = 0)]
        per_peer_sat: u64,
        #[arg(long, default_value_t = 0)]
        total_sat: u64,
        #[arg(long, default_value_t = 0)]
        lifetime_spend_sat: u64,
        /// Initial per-identity trial credit in sats; requires a global trial pool
        #[arg(long, requires = "trial_pool_sat")]
        trial_peer_sat: Option<u64>,
        #[arg(long, requires = "trial_peer_sat")]
        trial_pool_sat: Option<u64>,
    },
    /// Describe the available private conversion for a Lightning invoice
    Quote { invoice: String },
    /// Show the quote, then ask for confirmation before spending
    Pay {
        invoice: String,
        /// Verify an incoming settlement with your own Core Lightning node
        #[arg(long)]
        receive_rpc: Option<std::path::PathBuf>,
    },
    /// Privately advertise payout availability to a connected creditor
    OfferPayout { peer: String },
    /// Resume an already confirmed invoice
    Resume {
        payment_hash: String,
        #[arg(long)]
        receive_rpc: Option<std::path::PathBuf>,
    },
    /// Resend the exact receipt for a verified delivery
    Reconcile { provider: String, hash: String },
}

#[derive(Subcommand)]
pub(crate) enum UserCommands {
    /// List saved public identities without creating keys
    List {
        /// Print npub, alias, default and can_sign for each entry
        #[arg(long)]
        json: bool,
    },
    /// Import an nsec at a hidden prompt, preserving existing identities
    Add {
        /// Optional local name for --as
        alias: Option<String>,
        /// Read the nsec from a pipe instead of prompting
        #[arg(long)]
        stdin: bool,
        /// Store the secret in the OS keychain (service 'nostr', opt-in) instead of ~/.hashtree/keys
        #[arg(long)]
        keychain: bool,
        /// Link an existing OS keychain identity (service 'nostr') by npub without prompting
        #[arg(long = "from-keychain", value_name = "NPUB")]
        from_keychain: Option<String>,
    },
    /// Serve saved htree signing identities over a NIP-5F local Unix socket (for ngit and other Nostr tools)
    SignerSocket {
        /// Unix socket path (default: $NOSTR_SIGNER_SOCKET or ~/.local/share/nostr/signer.sock)
        #[arg(long, value_name = "PATH")]
        socket: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub(crate) enum PrCommands {
    /// Create a pull request
    Create {
        /// Target repository (git remote alias, npub/reponame, or htree:// URL of the repo to PR into)
        repo: Option<String>,
        /// PR title
        #[arg(long, short)]
        title: String,
        /// PR description
        #[arg(long, short)]
        description: Option<String>,
        /// Source branch name (default: current branch)
        #[arg(long)]
        branch: Option<String>,
        /// Target branch (default: master)
        #[arg(long, default_value = "master")]
        target_branch: String,
        /// Clone URL for source repo (default: htree://self/<reponame>)
        #[arg(long)]
        clone_url: Option<String>,
    },
    /// List pull requests
    List {
        /// Target repository (git remote alias, npub/reponame, or htree:// URL)
        repo: Option<String>,
        /// PR state filter (default: open)
        #[arg(long, value_enum, default_value_t = PrListState::Open)]
        state: PrListState,
        /// Override Nostr relay URL(s) to query (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Only include authors within this follow distance in the local social graph
        #[arg(long)]
        max_distance: Option<u32>,
        /// Include all authors without adaptive social-graph truncation
        #[arg(long, conflicts_with = "max_distance")]
        all: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// View a pull request and its comment thread
    View {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) to query (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Only include comments from authors within this follow distance in the local social graph
        #[arg(long)]
        max_distance: Option<u32>,
        /// Include all comments without adaptive social-graph truncation
        #[arg(long, conflicts_with = "max_distance")]
        all: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Add a comment to a pull request (NIP-22 kind 1111)
    Comment {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Comment body
        #[arg(long, short)]
        body: String,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Mark a pull request as merged/applied (NIP-34 kind 1631)
    #[command(alias = "apply", alias = "applied")]
    Merge {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Optional merged commit SHA (40-char hex, attached as NIP-34 merge-commit tag)
        #[arg(long = "merge-commit", alias = "commit")]
        merge_commit: Option<String>,
        /// Optional merge note
        #[arg(long)]
        reason: Option<String>,
        /// Require passing maintainer-directed CI checks before merging
        #[arg(long = "require-ci")]
        require_ci: bool,
        /// Require passing CI checks at or above this trust level before merging
        #[arg(long = "require-ci-trust", value_enum)]
        require_ci_trust: Option<CiTrustFloorArg>,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Close a pull request without merging (NIP-34 kind 1632)
    Close {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Optional closing reason
        #[arg(long)]
        reason: Option<String>,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Reopen a closed or draft pull request (NIP-34 kind 1630)
    Reopen {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Optional reopen note
        #[arg(long)]
        reason: Option<String>,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Mark a pull request as draft (NIP-34 kind 1633)
    Draft {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Optional draft note
        #[arg(long)]
        reason: Option<String>,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum IssueCommands {
    /// List issues
    List {
        /// Target repository (git remote alias, npub/reponame, or htree:// URL)
        repo: Option<String>,
        /// Issue state filter (default: open)
        #[arg(long, value_enum, default_value_t = IssueListState::Open)]
        state: IssueListState,
        /// Filter by label (case-insensitive)
        #[arg(long)]
        label: Option<String>,
        /// Override Nostr relay URL(s) to query (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Only include authors within this follow distance in the local social graph
        #[arg(long)]
        max_distance: Option<u32>,
        /// Include all authors without adaptive social-graph truncation
        #[arg(long, conflicts_with = "max_distance")]
        all: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// View an issue and its comment thread
    View {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) to query (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Only include comments from authors within this follow distance in the local social graph
        #[arg(long)]
        max_distance: Option<u32>,
        /// Include all comments without adaptive social-graph truncation
        #[arg(long, conflicts_with = "max_distance")]
        all: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a new issue (NIP-34 kind 1621)
    Create {
        /// Target repository (git remote alias, npub/reponame, or htree:// URL)
        repo: Option<String>,
        /// Issue title/subject
        #[arg(long, short, alias = "subject")]
        title: String,
        /// Issue body/description
        #[arg(long, short, alias = "body")]
        description: Option<String>,
        /// Label to attach (repeatable)
        #[arg(long = "label", short = 'l')]
        labels: Vec<String>,
        /// Override Nostr relay URL(s) to publish to (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Add a comment to an issue (NIP-22 kind 1111)
    Comment {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Comment body
        #[arg(long, short)]
        body: String,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Close an issue (NIP-34 kind 1632)
    Close {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Optional closing reason
        #[arg(long)]
        reason: Option<String>,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Mark an issue as resolved (NIP-34 kind 1631)
    #[command(alias = "resolved")]
    Resolve {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Optional resolution note
        #[arg(long)]
        reason: Option<String>,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Reopen a closed or resolved issue (NIP-34 kind 1630)
    Reopen {
        /// Event ID (nevent1..., note1..., hex ID, or hex prefix)
        id: String,
        /// Optional reopen note
        #[arg(long)]
        reason: Option<String>,
        /// Target repository (optional for exact IDs; used to resolve hex prefixes)
        repo: Option<String>,
        /// Override Nostr relay URL(s) (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum CiCommands {
    /// Show Nostr CI status for HEAD, a commit SHA/ref, or a pull request
    Status {
        /// Target (commit SHA/ref or PR event ID/nevent; defaults to HEAD)
        target: Option<String>,
        /// Target repository (git remote alias, npub/reponame, or htree:// URL)
        repo: Option<String>,
        /// Override Nostr relay URL(s) to query (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Exit non-zero unless CI passed at or above this trust floor
        #[arg(long = "require-ci-trust", value_enum)]
        require_ci_trust: Option<CiTrustFloorArg>,
        /// Social graph max follow distance for seen-in-your-network classification
        #[arg(long)]
        max_distance: Option<u32>,
        /// Include all signers regardless of follow distance
        #[arg(long, conflicts_with = "max_distance")]
        all: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect detailed jobs, logs, artifacts, outputs, and trust evidence for a CI event or target
    Inspect {
        /// CI event ID (nevent1..., note1..., 64-char hex), commit SHA/ref, or PR ID
        target: String,
        /// Target repository (git remote alias, npub/reponame, or htree:// URL)
        repo: Option<String>,
        /// Override Nostr relay URL(s) to query (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Publish a maintainer manual workflow trigger (kind 9840)
    Trigger {
        /// Workflow path (e.g. .ngit/act/workflows/ci.yml)
        workflow: String,
        /// Target repository (git remote alias, npub/reponame, or htree:// URL)
        repo: Option<String>,
        /// Commit SHA or git ref to run against (defaults to PR tip or HEAD)
        #[arg(long)]
        commit: Option<String>,
        /// Optional git ref (e.g. refs/heads/master)
        #[arg(long = "ref")]
        git_ref: Option<String>,
        /// Optional pull request event ID to replay
        #[arg(long)]
        pr: Option<String>,
        /// Optional target coordinator npub, alias, or hex pubkey
        #[arg(long)]
        coordinator: Option<String>,
        /// Override Nostr relay URL(s) to publish to (repeatable)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum CiTrustFloorArg {
    #[value(name = "maintainer-directed")]
    MaintainerDirected,
    #[value(name = "network", alias = "seen-in-your-network")]
    Network,
    #[value(name = "any")]
    Any,
}

impl CiTrustFloorArg {
    pub(crate) fn to_floor(self) -> git_remote_htree::nostr_client::ci::CiTrustFloor {
        match self {
            Self::MaintainerDirected => {
                git_remote_htree::nostr_client::ci::CiTrustFloor::MaintainerDirected
            }
            Self::Network => git_remote_htree::nostr_client::ci::CiTrustFloor::Network,
            Self::Any => git_remote_htree::nostr_client::ci::CiTrustFloor::Any,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum MirrorCommands {
    /// Mirror all readable hashtree trees for an author
    Add {
        /// npub of author to mirror continuously
        npub: String,
    },
    /// Stop mirroring an author's hashtree trees
    #[command(name = "rm", alias = "remove")]
    Rm {
        /// npub of author to stop mirroring
        npub: String,
    },
    /// List authors whose hashtree trees are mirrored continuously
    #[command(name = "ls", alias = "list")]
    Ls,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum PrListState {
    Open,
    Applied,
    Closed,
    Draft,
    All,
}

impl PrListState {
    pub(crate) fn to_filter(self) -> PullRequestStateFilter {
        match self {
            Self::Open => PullRequestStateFilter::Open,
            Self::Applied => PullRequestStateFilter::Applied,
            Self::Closed => PullRequestStateFilter::Closed,
            Self::Draft => PullRequestStateFilter::Draft,
            Self::All => PullRequestStateFilter::All,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum IssueListState {
    Open,
    Resolved,
    Closed,
    Draft,
    All,
}

impl IssueListState {
    pub(crate) fn to_filter(self) -> IssueStateFilter {
        match self {
            Self::Open => IssueStateFilter::Open,
            Self::Resolved => IssueStateFilter::Resolved,
            Self::Closed => IssueStateFilter::Closed,
            Self::Draft => IssueStateFilter::Draft,
            Self::All => IssueStateFilter::All,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum StorageCommands {
    /// Show storage usage statistics by priority tier
    Stats,
    /// List all indexed trees
    Trees,
    /// Manually trigger eviction
    Evict,
    /// Compact LMDB environments to reclaim freed pages on disk
    Compact {
        /// Specific LMDB environment directory to compact (repeatable)
        #[arg(long = "env-dir")]
        env_dirs: Vec<PathBuf>,
        /// Build and retain the recovery copy under this directory before replacing data.mdb
        #[arg(long)]
        scratch_dir: Option<PathBuf>,
        /// Keep the original data.mdb as a .bak file after swapping
        #[arg(long)]
        keep_backup: bool,
    },
    /// Remove blobs unreachable from the root in a closed, dedicated Nostr index store
    RetainNostrRoot {
        /// Durable crawl-state JSON whose root is authoritative
        #[arg(long)]
        state_file: PathBuf,
        /// Delete unreachable blobs; without this flag the command is a dry run
        #[arg(long)]
        apply: bool,
    },
    /// Trim a specific LMDB blob environment down to a logical size limit
    TrimLmdb {
        /// LMDB environment directory to trim
        #[arg(long = "env-dir")]
        env_dir: PathBuf,
        /// Logical size target in GB
        #[arg(long = "max-gb")]
        max_gb: u64,
    },
    /// Verify blob integrity and delete corrupted entries
    Verify {
        /// Actually delete corrupted entries (default: dry-run)
        #[arg(long)]
        delete: bool,
        /// Also verify R2/S3 storage (slower)
        #[arg(long)]
        r2: bool,
    },
    /// Import missing blobs from configured R2/S3 storage into local storage
    ImportR2 {
        /// Concurrent object downloads for missing blobs
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        /// Only list/compare source objects against local storage; do not download
        #[arg(long)]
        check_only: bool,
        /// Resume an interrupted scan from the saved last key
        #[arg(long)]
        resume: bool,
        /// Load the local blob list once and compare in memory
        #[arg(long)]
        fast_list: bool,
        /// Compare each R2 listing page against LMDB with bounded range scans
        #[arg(long)]
        stream_merge: bool,
        /// Import one explicit blob key or bare SHA-256 hash; repeatable
        #[arg(long = "key")]
        keys: Vec<String>,
        /// Import explicit blob keys or bare SHA-256 hashes from a newline-delimited file
        #[arg(long)]
        keys_file: Option<PathBuf>,
        /// Explicit R2/S3 key to start after
        #[arg(long)]
        start_after: Option<String>,
        /// Only scan R2/S3 keys whose names start with this prefix after the configured bucket prefix
        #[arg(long)]
        scan_prefix: Option<String>,
        /// Persist scan progress here
        #[arg(long)]
        state_file: Option<PathBuf>,
        /// Stop after this many listed objects, useful for spot checks
        #[arg(long)]
        max_objects: Option<usize>,
        /// Print progress every N listed objects
        #[arg(long, default_value_t = 5_000)]
        progress_every: usize,
        /// Sleep this many milliseconds between canonical object checks
        #[arg(long, default_value_t = 0)]
        scan_delay_ms: u64,
    },
    /// Manage the local adaptive LMDB storage pool
    Pool {
        #[command(subcommand)]
        command: PoolCommands,
    },
    /// Manage the disposable persistent NVMe tree-node blob cache
    Cache {
        #[command(subcommand)]
        command: CacheCommands,
    },
    /// Show configured storage buckets and physical store capacity
    Buckets {
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage operator-issued storage quota grants
    Grant {
        #[command(subcommand)]
        command: GrantCommands,
    },
    /// Query, purchase, renew, and audit fixed-term prepaid storage leases
    Lease {
        #[command(subcommand)]
        command: LeaseCommands,
    },
}

#[derive(Subcommand)]
pub(crate) enum LeaseCommands {
    /// Fetch advertised fixed-term storage lease plans and restore/grace terms from a node
    Terms {
        /// Storage provider HTTP URL
        server: String,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Purchase a new fixed-term storage lease from a node using Cashu
    Buy {
        /// Storage provider HTTP URL
        server: String,
        /// Plan ID from `htree storage lease terms`
        #[arg(long)]
        plan: String,
        /// Optional Cashu mint URL (defaults to provider's first accepted mint)
        #[arg(long)]
        mint: Option<String>,
        /// Maximum Cashu send fee in sats (default: 1)
        #[arg(long, default_value_t = 1)]
        max_fee_sat: u64,
        /// Optional explicit idempotency purchase ID (for resuming/retrying)
        #[arg(long)]
        purchase_id: Option<String>,
    },
    /// Renew an existing fixed-term storage lease
    Renew {
        /// Storage provider HTTP URL
        server: String,
        /// Existing grant ID to renew
        #[arg(long)]
        grant_id: String,
        /// Plan ID to renew under
        #[arg(long)]
        plan: String,
        /// Optional Cashu mint URL
        #[arg(long)]
        mint: Option<String>,
        /// Maximum Cashu send fee in sats (default: 1)
        #[arg(long, default_value_t = 1)]
        max_fee_sat: u64,
        /// Optional explicit idempotency purchase ID
        #[arg(long)]
        purchase_id: Option<String>,
    },
    /// Inspect your storage grants on a node and local lease purchase history
    Status {
        /// Optional storage provider HTTP URL to query live grant status
        #[arg(long)]
        server: Option<String>,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum GrantCommands {
    /// Issue an operator-authorized logical quota grant for a Blossom uploader
    Issue {
        /// Uploader npub or 64-char hex pubkey
        #[arg(long)]
        npub: String,
        /// Logical byte quota allocated to this grant
        #[arg(long)]
        quota_bytes: u64,
        /// Target hosted bucket name (default: hosted)
        #[arg(long, default_value = "hosted")]
        bucket: String,
        /// Optional explicit grant ID
        #[arg(long)]
        grant_id: Option<String>,
        /// Optional fixed term in seconds from now (omit for non-expiring operator grant)
        #[arg(long)]
        term_secs: Option<u64>,
        /// Restore grace period in seconds after expiry (default: 86400)
        #[arg(long, default_value_t = 86_400)]
        grace_secs: u64,
        /// Optional operator note
        #[arg(long)]
        note: Option<String>,
    },
    /// List storage quota grants
    List {
        /// Filter by uploader npub or 64-char hex pubkey
        #[arg(long)]
        npub: Option<String>,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Revoke an existing storage quota grant
    Revoke {
        /// Grant ID to revoke
        grant_id: String,
    },
    /// Sweep expired/revoked grants past grace and release unclaimed blobs
    Sweep,
}

#[derive(Subcommand)]
pub(crate) enum CacheCommands {
    /// Pre-warm a disposable 2-generation NVMe blob cache with all Merkle directory/index nodes of a tree root
    WarmTree {
        /// Exact root CID / nhash to pre-warm
        #[arg(long)]
        root: Option<String>,
        /// Read the exact `root` field from a catchup-state.json file
        #[arg(long)]
        state_file: Option<PathBuf>,
        /// Directory on NVMe for the disposable 2-generation blob cache
        #[arg(long, env = "HTREE_NVME_BLOB_CACHE_DIR")]
        cache_dir: PathBuf,
        /// Total NVMe cache budget across both generations in GiB
        #[arg(long, env = "HTREE_NVME_BLOB_CACHE_GIB", default_value_t = 96, value_parser = clap::value_parser!(u16).range(1..=2048))]
        cache_gib: u16,
        /// Optional maximum BFS depth to warm (default: all Merkle directory/index levels)
        #[arg(long)]
        max_depth: Option<usize>,
        /// Nodes fetched per unified elevator-sorted batch wave
        #[arg(long, default_value_t = 32_768)]
        wave_size: usize,
        /// Maximum single blob size cached in KiB (default: 64 KiB, excluding large media)
        #[arg(long, default_value_t = 64)]
        max_item_kib: usize,
    },
}

#[derive(Subcommand)]
pub(crate) enum PoolCommands {
    /// Show members, placement usage, lifecycle state, and configured limits
    Status,
    /// Durably reject logical deletion while continuing reads and writes
    ProtectDeletes {
        /// Exact 64-character lowercase SHA-256 lease identity
        #[arg(long)]
        lease_id: String,
        /// Short safe-ASCII operator reason recorded in the Pool catalog
        #[arg(long)]
        reason: String,
    },
    /// Release deletion protection using both exact stored identities
    ReleaseDeleteProtection {
        /// Exact lease identity returned by protect-deletes
        #[arg(long)]
        lease_id: String,
        /// Exact protection-record SHA-256 returned by protect-deletes
        #[arg(long)]
        record_sha256: String,
    },
    /// Add one empty storage member; creates the pool catalog if needed
    Add {
        /// Empty LMDB directory for this member
        path: PathBuf,
        /// Logical member capacity in GB
        #[arg(long)]
        capacity_gb: u64,
        /// LMDB virtual map size in GB (defaults to capacity)
        #[arg(long)]
        map_size_gb: Option<u64>,
        /// Optional directory for large external blob packs
        #[arg(long)]
        external_dir: Option<PathBuf>,
        /// Spill blobs at or above this size
        #[arg(long, default_value_t = 65_536, requires = "external_dir")]
        external_min_bytes: u64,
        /// Target size in MiB for external pack files
        #[arg(long, requires = "external_dir")]
        external_pack_mib: Option<u64>,
        /// Do not fsync external blob files before committing their references
        #[arg(long, requires = "external_dir")]
        external_no_sync: bool,
        /// Per-process concurrent read limit for this member
        #[arg(long, default_value_t = 64)]
        max_reads: u32,
        /// Per-process concurrent write limit for this member
        #[arg(long, default_value_t = 16)]
        max_writes: u32,
        /// Prefer writes elsewhere and stop promotion at this fill percentage
        #[arg(long, default_value_t = 85)]
        temperature_high_percent: u8,
        /// Under pressure, demote cold blobs until this fill percentage
        #[arg(long, default_value_t = 70)]
        temperature_low_percent: u8,
    },
    /// Change capacity, concurrency, and/or temperature watermarks
    Configure {
        /// Stable member UUID from `storage pool status`
        id: String,
        /// New logical member capacity in GB
        #[arg(long)]
        capacity_gb: Option<u64>,
        /// New per-process concurrent read limit
        #[arg(long)]
        max_reads: Option<u32>,
        /// New per-process concurrent write limit
        #[arg(long)]
        max_writes: Option<u32>,
        /// New automatic promotion high watermark percentage
        #[arg(long)]
        temperature_high_percent: Option<u8>,
        /// New automatic cold-demotion low watermark percentage
        #[arg(long)]
        temperature_low_percent: Option<u8>,
    },
    /// Stop new placement on a member and begin verified evacuation
    Drain { id: String },
    /// Run a bounded drain/rebalance maintenance pass
    Maintain {
        #[arg(long, default_value_t = 1_000)]
        max_items: usize,
        /// Maximum blobs committed together; memory is also capped internally
        #[arg(long, default_value_t = 256)]
        batch_items: usize,
    },
    /// Run one bounded automatic temperature-balancing cycle now
    BalanceTemperature {
        /// Maximum blobs attempted in this cycle
        #[arg(long)]
        max_moves: Option<usize>,
        /// Maximum GiB streamed in this cycle
        #[arg(long)]
        max_bytes_gb: Option<u64>,
        /// Maximum simultaneous streamed moves
        #[arg(long)]
        max_concurrency: Option<usize>,
    },
    /// Hash-verified, resumable copy from an existing LMDB into the pool
    MigrateLmdb {
        /// Exact v3 controller request to validate and acknowledge before opening the Pool
        #[arg(long)]
        launch_request: PathBuf,
        /// Bounded rendezvous for the invocation-bound controller request
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=300))]
        launch_request_wait_seconds: u64,
        /// Existing source LMDB directory
        #[arg(long)]
        source: PathBuf,
        /// Existing source external-blob directory, if configured
        #[arg(long)]
        source_external_dir: Option<PathBuf>,
        /// Durable cursor file unique to this source
        #[arg(long)]
        state_file: PathBuf,
        /// Blobs per committed migration batch
        #[arg(long, default_value_t = 256)]
        batch_size: usize,
        /// Maximum MiB of complete blob payloads retained per pool write
        #[arg(long, default_value_t = 64)]
        max_buffer_mib: u64,
        /// Concurrent reads for distinct unpacked source external-blob files
        #[arg(long, default_value_t = 4)]
        source_read_concurrency: usize,
        /// Close and reopen source/target LMDB mappings after this many batches
        #[arg(long, default_value_t = 256)]
        reopen_batches: usize,
        /// Stop after this many blobs in this invocation
        #[arg(long)]
        max_items: Option<usize>,
        /// Continue an interrupted pass; the v3 controller must allocate a fresh attempt
        #[arg(long)]
        resume: bool,
    },
    /// Root controller for one invocation-bound Pool migration v3 attempt
    LaunchMigrateLmdbV3(Box<PoolMigrationControllerArgs>),
    /// Remove a fully drained member from the manifest
    Remove { id: String },
    /// Export a strictly read-only, SHA-256 verified mirror recovery snapshot
    ExportMirrorRecovery {
        /// Fresh destination directory on mirrored storage for the snapshot
        #[arg(long)]
        out: PathBuf,
        /// Optional source catalog directory override (defaults to `<data_dir>/blob-pool-v1`)
        #[arg(long)]
        catalog_path: Option<PathBuf>,
        /// Specific member UUID(s) whose legacy locator table to export (defaults to all external-backed members)
        #[arg(long = "member", value_name = "UUID")]
        members: Vec<String>,
        /// Override a member's LMDB read directory during export as UUID=PATH (repeatable)
        #[arg(long = "member-path", value_name = "UUID=PATH")]
        member_paths: Vec<String>,
    },
    /// Rebuild missing member LMDB(s) and the global catalog LMDB from a mirrored recovery snapshot
    RebuildFromMirror {
        /// Mirrored recovery snapshot directory created by `export-mirror-recovery`
        #[arg(long)]
        recovery_dir: PathBuf,
        /// Optional destination catalog directory (defaults to `<data_dir>/blob-pool-v1`)
        #[arg(long)]
        catalog_path: Option<PathBuf>,
        /// Override a member's LMDB destination directory as UUID=PATH (repeatable)
        #[arg(long = "member-path", value_name = "UUID=PATH")]
        member_paths: Vec<String>,
        /// Override a member's external blob directory as UUID=PATH (repeatable)
        #[arg(long = "member-external-dir", value_name = "UUID=PATH")]
        member_external_dirs: Vec<String>,
        /// Re-encode the catalog manifest with overridden member paths instead of preserving exact manifest bytes
        #[arg(long)]
        update_manifest_paths: bool,
        /// SHA-256 verify every post-snapshot external pack and loose blob discovered on disk
        #[arg(long)]
        verify_new_payloads: bool,
        /// Skip post-rebuild full catalog and member state validation
        #[arg(long)]
        skip_validation: bool,
    },
}

#[derive(Args)]
pub(crate) struct PoolMigrationControllerArgs {
    /// Validate every authority without creating files or starting systemd
    #[arg(long)]
    pub(crate) preflight: bool,
    /// Existing root-owned rollout directory (its name must equal --rollout-id)
    #[arg(long)]
    pub(crate) rollout_dir: PathBuf,
    /// Stable safe component identifying this audited rollout
    #[arg(long)]
    pub(crate) rollout_id: String,
    /// Migration safety phase attested by the controller state
    #[arg(long, value_enum)]
    pub(crate) phase: PoolMigrationControllerPhase,
    /// Exact currently-running controller executable
    #[arg(long)]
    pub(crate) controller_executable: PathBuf,
    /// Exact dedicated controller systemd service instance running this process
    #[arg(long)]
    pub(crate) controller_systemd_unit: String,
    /// Exact loaded dedicated controller systemd fragment
    #[arg(long)]
    pub(crate) controller_systemd_fragment: PathBuf,
    /// Exact root-owned environment file consumed by the controller service
    #[arg(long)]
    pub(crate) controller_systemd_environment_file: PathBuf,
    /// Root-owned audited controller-state JSON to copy into the fresh attempt authority
    #[arg(long)]
    pub(crate) controller_state_input: PathBuf,
    /// Root-owned source baseline evidence to copy into the fresh attempt authority
    #[arg(long)]
    pub(crate) source_baseline_input: PathBuf,
    /// Root-owned strict Pool topology v3 JSON to copy into the fresh attempt authority
    #[arg(long)]
    pub(crate) pool_topology_input: PathBuf,
    /// Additional immutable authority as LABEL=/absolute/path (repeatable; at least one)
    #[arg(long = "cas", value_name = "LABEL=/ABSOLUTE/PATH", required = true)]
    pub(crate) additional_cas: Vec<String>,
    /// Complete sorted systemd writer-unit set fenced by a stopped phase
    #[arg(long = "writer-unit", value_name = "UNIT.service")]
    pub(crate) writer_units: Vec<String>,
    /// Exact fresh systemd service instance to start
    #[arg(long)]
    pub(crate) systemd_unit: String,
    /// Exact trusted systemctl executable
    #[arg(long)]
    pub(crate) systemctl: PathBuf,
    /// Exact loaded hashtree-pool-migration-worker@.service fragment
    #[arg(long)]
    pub(crate) systemd_fragment: PathBuf,
    /// Fresh root-owned environment file consumed by this service instance
    #[arg(long)]
    pub(crate) systemd_environment_file: PathBuf,
    /// Numeric service group that owns the sticky attempt directory
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) service_gid: u32,
    /// Exact immutable htree binary executed by the systemd unit
    #[arg(long)]
    pub(crate) migration_binary: PathBuf,
    /// Exact target Hashtree data directory passed to the worker
    #[arg(long)]
    pub(crate) target_data_dir: PathBuf,
    /// Exact target Pool catalog directory
    #[arg(long)]
    pub(crate) pool: PathBuf,
    /// Exact active Pool delete-protection lease held for an online retirement audit
    #[arg(long, requires = "delete_protection_record_sha256")]
    pub(crate) delete_protection_lease_id: Option<String>,
    /// SHA-256 of the exact durable Pool delete-protection record
    #[arg(long, requires = "delete_protection_lease_id")]
    pub(crate) delete_protection_record_sha256: Option<String>,
    /// Exact existing source LMDB directory
    #[arg(long)]
    pub(crate) source: PathBuf,
    /// Exact existing source external-blob directory, when present
    #[arg(long)]
    pub(crate) source_external_dir: Option<PathBuf>,
    /// Exact durable migration cursor path
    #[arg(long)]
    pub(crate) state_file: PathBuf,
    /// Blobs per committed migration batch
    #[arg(long)]
    pub(crate) batch_size: usize,
    /// Maximum MiB of complete blob payloads retained per Pool write
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub(crate) max_buffer_mib: u64,
    /// Concurrent source external-blob reads
    #[arg(long)]
    pub(crate) source_read_concurrency: usize,
    /// Reopen source and Pool mappings after this many batches
    #[arg(long)]
    pub(crate) reopen_batches: usize,
    /// Required for online-bounded and forbidden for stopped final passes
    #[arg(long)]
    pub(crate) max_items: Option<usize>,
    /// Worker rendezvous timeout encoded into the immutable argv/environment
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=300))]
    pub(crate) launch_request_wait_seconds: u64,
    /// Controller timeout for the exact durable acknowledgement
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=300))]
    pub(crate) acknowledgement_wait_seconds: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum PoolMigrationControllerPhase {
    OnlineBounded,
    FinalStoppedSource,
    FinalStoppedFull,
}

#[cfg(target_os = "linux")]
impl PoolMigrationControllerPhase {
    pub(crate) fn as_protocol_str(self) -> &'static str {
        match self {
            Self::OnlineBounded => "online-bounded",
            Self::FinalStoppedSource => "final-stopped-source",
            Self::FinalStoppedFull => "final-stopped-full",
        }
    }

    pub(crate) fn is_final_stopped(self) -> bool {
        matches!(self, Self::FinalStoppedSource | Self::FinalStoppedFull)
    }
}

#[derive(Subcommand)]
pub(crate) enum CashuCommands {
    /// Show Cashu wallet balances
    #[command(visible_alias = "status")]
    Balance {
        /// Show only one mint
        #[arg(long)]
        mint: Option<String>,
    },
    /// Create a Cashu top-up quote from the selected mint
    #[command(visible_alias = "load")]
    Topup {
        /// Amount in satoshis
        amount_sat: u64,
        /// Mint to use (defaults to configured default mint)
        #[arg(long)]
        mint: Option<String>,
    },
    /// Manage accepted Cashu mints
    Mint {
        #[command(subcommand)]
        command: CashuMintCommands,
    },
}

#[derive(Subcommand)]
pub(crate) enum PwaCommands {
    /// Export an installable web app into a pinned htree:// bundle
    Export {
        /// The source web app URL
        url: String,
        /// Print the export result as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum CashuMintCommands {
    /// List accepted mints
    List,
    /// Add an accepted mint
    Add {
        /// Mint base URL
        url: String,
        /// Also set as default mint
        #[arg(long = "default")]
        make_default: bool,
    },
    /// Remove an accepted mint
    Remove {
        /// Mint base URL
        url: String,
    },
    /// Set the default mint
    Default {
        /// Mint base URL
        url: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum SocialGraphCommands {
    /// Filter JSONL Nostr events to those within the social graph
    Filter {
        /// Max follow distance to allow (default: config nostr.max_write_distance)
        #[arg(long)]
        max_distance: Option<u32>,
        /// Overmute threshold (muters * threshold > followers)
        #[arg(long, default_value_t = 1.0)]
        overmute_threshold: f64,
    },
    /// Show local social graph statistics
    Stats,
    /// Warm the local social graph without building a post index
    Warm {
        /// Warm the social graph for this many seconds
        #[arg(long, default_value_t = 60)]
        secs: u64,
        /// Graph crawl depth to use while warming (default: config nostr.social_graph_crawl_depth)
        #[arg(long)]
        crawl_depth: Option<u32>,
        /// Ignore existing graph frontier state and refetch from the root
        #[arg(long, default_value_t = false)]
        full_graph_recrawl: bool,
        /// Relay URLs to use for this warm run (repeatable, overrides config relays)
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Relay query author batch size
        #[arg(long, default_value_t = 64)]
        author_batch_size: usize,
        /// Number of relay author batches to fetch concurrently
        #[arg(long, default_value_t = 4)]
        concurrent_batches: usize,
    },
    /// Save a social graph snapshot (nostr-social-graph binary format)
    Snapshot {
        /// Output file path (use "-" for stdout)
        #[arg(long, short)]
        out: PathBuf,
        /// Maximum number of nodes
        #[arg(long)]
        max_nodes: Option<usize>,
        /// Maximum number of edges
        #[arg(long)]
        max_edges: Option<usize>,
        /// Maximum follow distance
        #[arg(long)]
        max_distance: Option<u32>,
        /// Maximum edges per node
        #[arg(long)]
        max_edges_per_node: Option<usize>,
    },
    /// Rebuild the profile search index from trusted locally stored kind-0 events
    RebuildProfileIndex,
    /// Publish existing profile index roots without rebuilding them
    PublishProfileIndexes,
    /// Rebuild stored Nostr event indexes from trusted local event blobs
    RebuildEventIndex,
    /// Crawl and index Nostr events for authors in the social graph
    Index {
        #[command(flatten)]
        options: Box<SocialGraphIndexArgs>,
    },
    /// Continuously or one-shot build, compact, upload, pin, and publish a routed post-search catalog
    SyncPostSearch {
        #[command(flatten)]
        options: Box<super::post_search_sync::PostSearchSyncArgs>,
    },
    /// Remove excluded authors from local routed post-search runs, update state.sqlite, and republish
    PrunePostSearch {
        #[command(flatten)]
        options: Box<super::post_search_sync::PostSearchPruneArgs>,
    },
}

#[derive(clap::Args)]
pub(crate) struct SocialGraphIndexArgs {
    /// Warm the social graph for this many seconds before indexing
    #[arg(long, default_value_t = 0)]
    pub(crate) warm_secs: u64,
    /// Graph crawl depth to use while warming (default: config nostr.social_graph_crawl_depth)
    #[arg(long)]
    pub(crate) crawl_depth: Option<u32>,
    /// Ignore existing graph frontier state and refetch from the root
    #[arg(long, default_value_t = false)]
    pub(crate) full_graph_recrawl: bool,
    /// Maximum follow distance to include in the post index (default: config nostr.social_graph_crawl_depth)
    #[arg(long)]
    pub(crate) max_follow_distance: Option<u32>,
    /// Maximum number of authors to crawl from the graph
    #[arg(long, default_value_t = 64)]
    pub(crate) max_authors: usize,
    /// Maximum authors processed by this process before a durable resumable exit
    #[arg(long)]
    pub(crate) max_authors_per_run: Option<usize>,
    /// Maximum live index size in MiB
    #[arg(long, default_value_t = 256)]
    pub(crate) max_live_mb: u64,
    /// Maximum number of kept events per author
    #[arg(long, default_value_t = 256)]
    pub(crate) per_author_event_limit: usize,
    /// Maximum kept events per author and kind (overrides the aggregate author limit)
    #[arg(long)]
    pub(crate) per_author_kind_event_limit: Option<usize>,
    /// Maximum kept bytes per author before the global live cap is applied
    #[arg(long)]
    pub(crate) per_author_live_bytes: Option<u64>,
    /// Relay query author batch size
    #[arg(long, default_value_t = 64)]
    pub(crate) author_batch_size: usize,
    /// Authors committed to the resumable index root per durable checkpoint
    #[arg(long, default_value_t = 8)]
    pub(crate) checkpoint_authors: usize,
    /// Events applied per bounded Hashtree index commit
    #[arg(long, default_value_t = 32_768)]
    pub(crate) index_commit_batch_size: usize,
    /// Fetch and durably stage individual events without building query indexes
    #[arg(long, default_value_t = false)]
    pub(crate) stage_only: bool,
    /// Build query indexes from durably staged events without contacting relays
    #[arg(long, default_value_t = false)]
    pub(crate) project_staged: bool,
    /// Build a staged corpus through a disk-backed ordered spool, then
    /// stream each final index once instead of incrementally rewriting it
    #[arg(long, default_value_t = false, requires = "project_staged")]
    pub(crate) bulk_project_staged: bool,
    /// Separate Hashtree data directory for staged event blobs and fetch state
    #[arg(long)]
    pub(crate) staging_data_dir: Option<PathBuf>,
    /// Maximum staged authors combined into one projection batch
    #[arg(long, default_value_t = 64)]
    pub(crate) projection_authors: usize,
    /// Soft maximum staged events combined into one projection batch
    #[arg(long, default_value_t = 65_536)]
    pub(crate) projection_event_limit: usize,
    /// Wait for the staging watermark when projection catches up
    #[arg(long, default_value_t = false)]
    pub(crate) projection_follow: bool,
    /// Maximum children per Hashtree B-tree node
    #[arg(long, default_value_t = 256)]
    pub(crate) btree_order: usize,
    /// Maximum independent B-tree subtrees updated concurrently
    #[arg(long, default_value_t = 4)]
    pub(crate) btree_update_concurrency: usize,
    /// Number of graph-crawl author batches to fetch concurrently during warmup
    #[arg(long, default_value_t = 4)]
    pub(crate) concurrent_batches: usize,
    /// Relay fetch timeout in seconds
    #[arg(long, default_value_t = 10)]
    pub(crate) fetch_timeout_secs: u64,
    /// Maximum event size accepted from relays, in bytes
    #[arg(long)]
    pub(crate) relay_event_max_bytes: Option<u32>,
    /// Fetch recent relay pages without author filters and filter locally by social graph
    #[arg(long, default_value_t = false)]
    pub(crate) global_relay_scan: bool,
    /// Page each author's relay history until exhausted instead of keeping only the newest per-author window
    #[arg(long, default_value_t = false)]
    pub(crate) full_author_history: bool,
    /// HTTP URL returning newline-delimited author pubkeys to index
    #[arg(long)]
    pub(crate) author_allowlist_url: Option<String>,
    /// Only use relays that advertise NIP-77 negentropy support via NIP-11
    #[arg(long, default_value_t = false)]
    pub(crate) negentropy_only: bool,
    /// Number of events to request per relay page in global relay scan mode
    #[arg(long, default_value_t = 1_000)]
    pub(crate) relay_page_size: usize,
    /// Maximum pages to fetch per relay in global relay scan mode
    #[arg(long, default_value_t = 10)]
    pub(crate) max_relay_pages: usize,
    /// Stop after seeing at least this many raw relay events
    #[arg(long)]
    pub(crate) max_events_seen: Option<usize>,
    /// Restrict indexing to these kinds (repeatable)
    #[arg(long = "kind")]
    pub(crate) kinds: Vec<u16>,
    /// Relay URLs to use for this index run (repeatable, overrides config relays)
    #[arg(long = "relay")]
    pub(crate) relays: Vec<String>,
}

#[derive(Subcommand)]
pub(crate) enum NostrIndexCommands {
    /// Durably append a bounded public forward batch without advancing historical coverage
    AppendForward {
        #[command(flatten)]
        options: super::nostr_index::catchup::forward::AppendForwardArgs,
    },
    /// Restore one proven missing by-ID entry without advancing catch-up state
    RepairId {
        #[command(flatten)]
        options: super::nostr_index::repair_id::RepairIdArgs,
    },
    /// Remove excluded authors across all 9 Nostr event index projections locally without recrawling
    PruneAuthors {
        #[command(flatten)]
        options: super::nostr_index::prune_authors::PruneAuthorsArgs,
    },
    /// Resume the missing time interval into an exact existing archive root
    CatchUp {
        #[command(flatten)]
        options: super::nostr_index::catchup::CatchupArgs,
    },
    /// Continuously subscribe to relays, index directly to local storage, verify, and publish roots
    Sync {
        #[command(flatten)]
        options: super::nostr_index::sync::SyncArgs,
    },
    /// Import signed Nostr events into the local hashtree-backed index
    Import {
        /// Stored event index root to append to (nhash or raw CID; defaults to latest local index root)
        #[arg(long)]
        root: Option<String>,
        /// JSON file containing an event array or object with an events array
        #[arg(long = "events")]
        events_file: PathBuf,
        /// Output path for the import report (default stdout; use "-" for stdout)
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Query stored events with normal Nostr filter JSON
    Query {
        /// Stored event index root (nhash or raw CID; defaults to latest local index root)
        #[arg(long)]
        root: Option<String>,
        /// Nostr filter JSON object, filter array, or REQ envelope
        #[arg(
            long,
            required_unless_present = "filter_file",
            conflicts_with = "filter_file"
        )]
        filter: Option<String>,
        /// Path to a Nostr filter JSON file
        #[arg(
            long = "filter-file",
            required_unless_present = "filter",
            conflicts_with = "filter"
        )]
        filter_file: Option<PathBuf>,
        /// Maximum events to return after merging all matching filters
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Output path (default stdout; use "-" for stdout)
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Exhaustively audit a completed bulk projection using read-only live-data views
    AuditBulkProjection {
        /// Durable staging directory whose exact frozen state produced the candidate
        #[arg(long = "staging-data-dir")]
        staging_data_dir: PathBuf,
        /// Required CAS pin for the selected v2 or v3 bulk-projection state
        #[arg(long = "expected-state-sha256")]
        expected_state_sha256: String,
        /// Audit the exact v3 Candidate and derive all authority from its sealed state
        #[arg(long = "v3-candidate")]
        v3_candidate: bool,
        /// Required CAS pin for nostr-stage/crawl-state.json
        #[arg(
            long = "expected-stage-state-sha256",
            required_unless_present = "v3_candidate",
            conflicts_with = "v3_candidate"
        )]
        expected_stage_state_sha256: Option<String>,
        /// Required SHA-256 of canonical JSON for the trusted crawl policy
        #[arg(
            long = "expected-policy-sha256",
            required_unless_present = "v3_candidate",
            conflicts_with = "v3_candidate"
        )]
        expected_policy_sha256: Option<String>,
        /// Optional additional pin for the retained v2 profile-distance seal
        #[arg(
            long = "expected-profile-distance-seal-sha256",
            conflicts_with = "v3_candidate"
        )]
        expected_profile_distance_seal_sha256: Option<String>,
        /// Canonical profile-search v3 rank-decisions JSONL
        #[arg(
            long = "profile-rank-decisions-file",
            required_unless_present_any = ["allow_recovery_tranche", "v3_candidate"],
            conflicts_with = "v3_candidate"
        )]
        profile_rank_decisions_file: Option<PathBuf>,
        /// Exact SHA-256 of the rank-decisions JSONL bytes
        #[arg(
            long = "expected-profile-rank-decisions-file-sha256",
            required_unless_present_any = ["allow_recovery_tranche", "v3_candidate"],
            conflicts_with = "v3_candidate"
        )]
        expected_profile_rank_decisions_file_sha256: Option<String>,
        /// Profile-search v3 rank-decision provenance report
        #[arg(
            long = "profile-rank-decisions-report",
            required_unless_present_any = ["allow_recovery_tranche", "v3_candidate"],
            conflicts_with = "v3_candidate"
        )]
        profile_rank_decisions_report: Option<PathBuf>,
        /// Exact SHA-256 of the rank-decision report bytes
        #[arg(
            long = "expected-profile-rank-decisions-report-sha256",
            required_unless_present_any = ["allow_recovery_tranche", "v3_candidate"],
            conflicts_with = "v3_candidate"
        )]
        expected_profile_rank_decisions_report_sha256: Option<String>,
        /// Trusted complete allowlist author count
        #[arg(
            long = "expected-full-author-count",
            required_unless_present = "v3_candidate",
            conflicts_with = "v3_candidate"
        )]
        expected_full_author_count: Option<usize>,
        /// Permit a non-cutover internal recovery-tranche audit
        #[arg(long = "allow-recovery-tranche", conflicts_with = "v3_candidate")]
        allow_recovery_tranche: bool,
        /// B-tree order used by a v2 bulk projection (v3 derives it from sealed state)
        #[arg(long, conflicts_with = "v3_candidate")]
        btree_order: Option<usize>,
        /// Maximum exact key/CID rows read per parity page
        #[arg(long, default_value_t = 4096)]
        page_size: usize,
        /// Number of real events compared for each deterministic list query
        #[arg(long, default_value_t = 32)]
        query_limit: usize,
        /// New absolute output path outside both audited data trees
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Repair the complete v2 profile root pair from its exact retained spool
    RepairBulkProjectionProfiles {
        /// Durable staging directory whose terminal state produced the spool
        #[arg(long = "staging-data-dir")]
        staging_data_dir: PathBuf,
        /// Exact SHA-256 of nostr-index/bulk-projection-v2/state.json
        #[arg(long = "expected-state-sha256")]
        expected_state_sha256: String,
        /// Exact SHA-256 of nostr-stage/crawl-state.json
        #[arg(long = "expected-stage-state-sha256")]
        expected_stage_state_sha256: String,
        /// Exact SHA-256 of canonical JSON for the crawl policy
        #[arg(long = "expected-policy-sha256")]
        expected_policy_sha256: String,
        /// Exact SHA-256 of bulk-projection-v2/spool/data.mdb
        #[arg(long = "expected-spool-data-sha256")]
        expected_spool_data_sha256: String,
        /// Immutable receipt from the completed exact event-blob repair
        #[arg(long = "event-blob-repair-receipt")]
        event_blob_repair_receipt: PathBuf,
        /// Exact SHA-256 of the event-blob repair receipt bytes
        #[arg(long = "expected-event-blob-repair-receipt-sha256")]
        expected_event_blob_repair_receipt_sha256: String,
        /// Canonical Iris Social profile rank-decisions JSONL
        #[arg(long = "profile-rank-decisions-file")]
        profile_rank_decisions_file: PathBuf,
        /// Exact SHA-256 of the rank-decisions JSONL bytes
        #[arg(long = "expected-profile-rank-decisions-file-sha256")]
        expected_profile_rank_decisions_file_sha256: String,
        /// Canonical Iris Social rank-decisions provenance report
        #[arg(long = "profile-rank-decisions-report")]
        profile_rank_decisions_report: PathBuf,
        /// Exact SHA-256 of the rank-decisions report bytes
        #[arg(long = "expected-profile-rank-decisions-report-sha256")]
        expected_profile_rank_decisions_report_sha256: String,
        /// Exact durable author watermark represented by the retained spool
        #[arg(long = "expected-replayed-author-count")]
        expected_replayed_author_count: usize,
        /// Exact complete ordered allowlist author count
        #[arg(long = "expected-full-author-count")]
        expected_full_author_count: usize,
        /// SHA-256 of the pre-repair profiles-by-pubkey root-file bytes
        #[arg(long = "expected-profiles-by-pubkey-root-file-sha256")]
        expected_profiles_by_pubkey_root_file_sha256: String,
        /// SHA-256 of the pre-repair profile-search root-file bytes
        #[arg(long = "expected-profile-search-root-file-sha256")]
        expected_profile_search_root_file_sha256: String,
        /// Pubkey that must be explicitly proven in both repaired roots
        #[arg(long = "required-profile-pubkey", required = true)]
        required_profile_pubkeys: Vec<String>,
        /// B-tree order used by the retained v2 event roots
        #[arg(long, default_value_t = 64)]
        btree_order: usize,
        /// Immutable receipt output path (default stdout; use "-" for stdout)
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Restore every missing v2 event blob from the exact retained signed spool
    RepairBulkProjectionEventBlobs {
        /// Durable staging directory whose terminal state produced the spool
        #[arg(long = "staging-data-dir")]
        staging_data_dir: PathBuf,
        /// Exact SHA-256 of nostr-index/bulk-projection-v2/state.json
        #[arg(long = "expected-state-sha256")]
        expected_state_sha256: String,
        /// Exact SHA-256 of nostr-stage/crawl-state.json
        #[arg(long = "expected-stage-state-sha256")]
        expected_stage_state_sha256: String,
        /// Exact SHA-256 of canonical JSON for the crawl policy
        #[arg(long = "expected-policy-sha256")]
        expected_policy_sha256: String,
        /// Exact SHA-256 of bulk-projection-v2/spool/data.mdb
        #[arg(long = "expected-spool-data-sha256")]
        expected_spool_data_sha256: String,
        /// Exact SHA-256 of the existing profile-repair retention lease
        #[arg(long = "expected-profile-repair-retention-lease-sha256")]
        expected_profile_repair_retention_lease_sha256: String,
        /// Exact durable author watermark represented by the retained spool
        #[arg(long = "expected-replayed-author-count")]
        expected_replayed_author_count: usize,
        /// Exact complete ordered allowlist author count
        #[arg(long = "expected-full-author-count")]
        expected_full_author_count: usize,
        /// B-tree order used by the retained v2 event roots
        #[arg(long, default_value_t = 64)]
        btree_order: usize,
        /// Maximum event records read or written per bounded page
        #[arg(long, default_value_t = 1024)]
        page_size: usize,
        /// Persist an immutable intent and restore the exact missing set
        #[arg(long)]
        apply: bool,
        /// Immutable receipt output path (default stdout; use "-" for stdout)
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Pin an audited v2 candidate and rotate into crash-safe v3 append mode
    PrepareBulkTranche {
        /// Durable staging directory containing the immutable author segments
        #[arg(long = "staging-data-dir")]
        staging_data_dir: PathBuf,
        /// Exact ordered author allowlist used by the pinned crawl policy
        #[arg(long = "eligible-authors")]
        eligible_authors: PathBuf,
        /// Required CAS pin for nostr-index/bulk-projection-v2/state.json
        #[arg(long = "expected-v2-state-sha256")]
        expected_v2_state_sha256: String,
        /// Required CAS pin for nostr-stage/crawl-state.json
        #[arg(long = "expected-stage-state-sha256")]
        expected_stage_state_sha256: String,
        /// Exhaustive audit JSON for the exact terminal v2 candidate
        #[arg(long = "audit-evidence")]
        audit_evidence: PathBuf,
        /// Canonical Iris Social profile rank-decisions JSONL
        #[arg(long = "profile-rank-decisions-file")]
        profile_rank_decisions_file: PathBuf,
        /// Exact SHA-256 of the profile rank-decisions JSONL bytes
        #[arg(long = "expected-profile-rank-decisions-file-sha256")]
        expected_profile_rank_decisions_file_sha256: String,
        /// Canonical Iris Social rank-decisions provenance report
        #[arg(long = "profile-rank-decisions-report")]
        profile_rank_decisions_report: PathBuf,
        /// Exact SHA-256 of the profile rank-decisions report bytes
        #[arg(long = "expected-profile-rank-decisions-report-sha256")]
        expected_profile_rank_decisions_report_sha256: String,
        /// Actual root resolved from the externally serving network event
        #[arg(long = "serving-root")]
        serving_root: String,
        /// Exact signed externally resolved serving event JSON
        #[arg(long = "serving-event")]
        serving_event: PathBuf,
        /// Exact event id returned by the external resolver
        #[arg(long = "serving-event-id")]
        serving_event_id: String,
        /// Authoritative publisher pubkey expected to own the serving pointer
        #[arg(long = "serving-publisher-pubkey")]
        serving_publisher_pubkey: String,
        /// Tree name resolved by the serving event
        #[arg(long = "serving-tree-name")]
        serving_tree_name: String,
        /// B-tree order pinned for subsequent tranche builds
        #[arg(long, default_value_t = 64)]
        btree_order: usize,
        /// Maximum independent B-tree subtree updates pinned for later builds
        #[arg(long, default_value_t = 4)]
        btree_update_concurrency: usize,
        /// Maximum staged events durably replayed before a cursor checkpoint
        #[arg(long, default_value_t = 8192)]
        index_commit_batch_size: usize,
        /// Output path for transition evidence (default stdout; use "-" for stdout)
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Replay immutable staged segments into the v3 working spool and stores
    AppendBulkTranche {
        /// Durable staging directory containing the immutable author segments
        #[arg(long = "staging-data-dir")]
        staging_data_dir: PathBuf,
        /// Required CAS pin for nostr-index/bulk-projection-v3/state.json
        #[arg(long = "expected-state-sha256")]
        expected_state_sha256: String,
        /// Maximum complete staged segments to append in this invocation
        #[arg(long = "max-segments", default_value_t = 1024)]
        max_segments: usize,
        /// Output path for transition evidence (default stdout; use "-" for stdout)
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Freeze the exact durable v3 working prefix before index construction
    FreezeBulkTranche {
        /// Durable staging directory containing the immutable author segments
        #[arg(long = "staging-data-dir")]
        staging_data_dir: PathBuf,
        /// Required CAS pin for nostr-index/bulk-projection-v3/state.json
        #[arg(long = "expected-state-sha256")]
        expected_state_sha256: String,
        /// Exact durable author boundary to freeze
        #[arg(long = "through-author")]
        through_author: usize,
        /// Output path for transition evidence (default stdout; use "-" for stdout)
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Build a frozen v3 tranche into a crash-resumable canonical candidate
    BuildBulkTranche {
        /// Durable staging directory containing the frozen author segments
        #[arg(long = "staging-data-dir")]
        staging_data_dir: PathBuf,
        /// Required CAS pin for nostr-index/bulk-projection-v3/state.json
        #[arg(long = "expected-state-sha256")]
        expected_state_sha256: String,
        /// Maximum missing index roots to build in this invocation
        #[arg(long = "max-indexes", default_value_t = 9)]
        max_indexes: usize,
        /// Output path for transition evidence (default stdout; use "-" for stdout)
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Detach damaged derived indexes before closed-store retention and rebuild
    PrepareTimeRepair {
        /// Durable crawl state whose root will be replaced atomically
        #[arg(long = "state-file")]
        state_file: PathBuf,
        /// Publish the prepared root; without this flag the command only validates inputs
        #[arg(long)]
        apply: bool,
    },
    /// Rebuild every derived event index from the authoritative durable index
    RepairReplaceable {
        /// Durable crawl state whose root will be replaced atomically
        #[arg(long = "state-file")]
        state_file: PathBuf,
        /// Durable staging store used to recover any missing indexed events
        #[arg(long = "staging-data-dir")]
        staging_data_dir: PathBuf,
        /// Ordered author allowlist used by the durable crawl state
        #[arg(long = "eligible-authors")]
        eligible_authors: PathBuf,
        /// Maximum author/kind/time entries held per scan page
        #[arg(long, default_value_t = 8192)]
        page_size: usize,
        /// B-tree order used for the rebuilt index
        #[arg(long, default_value_t = 64)]
        btree_order: usize,
        /// Apply the repair; without this flag the command only validates inputs
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum BlossomCommands {
    /// Show published BUD-03 (kind 10063) Blossom servers for yourself or an author
    List {
        /// Target author (npub, hex pubkey, alias, or "self"; defaults to self)
        author: Option<String>,
        /// Override Nostr relays (comma-separated)
        #[arg(long)]
        relays: Option<String>,
        /// Relay lookup timeout in seconds
        #[arg(long, default_value_t = 5)]
        timeout_secs: u64,
    },
    /// Publish a BUD-03 (kind 10063) Blossom server list to Nostr (merges existing by default)
    Publish {
        /// Public HTTPS Blossom server URLs to publish (defaults to configured write servers)
        servers: Vec<String>,
        /// Replace the existing published kind 10063 server list instead of merging into it
        #[arg(long)]
        replace: bool,
        /// Show the resulting server list without signing or publishing to relays
        #[arg(long)]
        dry_run: bool,
        /// Override Nostr relays (comma-separated)
        #[arg(long)]
        relays: Option<String>,
        /// Timeout in seconds when reading existing kind 10063 before merging
        #[arg(long, default_value_t = 3)]
        timeout_secs: u64,
    },
}

#[derive(Subcommand)]
pub(crate) enum ReleaseCommands {
    /// Publish a version directory CID into a mutable release tree
    Publish {
        /// Mutable release tree name (repo releases usually use "releases/<repo>")
        tree_name: String,
        /// Version path within the release tree (for example: "v0.2.3" or "releases/v0.2.3")
        version_path: String,
        /// CID or nhash for the release directory to publish
        cid: String,
        /// Previous release tree CID to preserve; refuse a conflicting observed root
        #[arg(long, value_parser = hashtree_core::Cid::parse)]
        expected_root: Option<hashtree_core::Cid>,
        /// Publish the version and repoint the sibling draft pointer instead of latest
        #[arg(long)]
        draft: bool,
        /// Don't push the updated release root to file servers
        #[arg(long)]
        local: bool,
        /// Write the release tree with 32-byte CHK keys, which readers older
        /// than suite-prefixed keys can open
        #[arg(long)]
        legacy_keys: bool,
    },
}

/// htree's own published release reference for self-update.
pub(crate) const HTREE_SELF_REFERENCE: &str =
    "htree://npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/releases%2Fhashtree/latest";
