//! Pure-Rust BitTorrent v1/v2/hybrid engine (usable over Nostr VPN exits or direct sockets
//! with zero C++ dependencies) plus the optional native `libtorrent` adapter for direct-socket
//! BitTorrent seeding and BEP 10 `ht_pay`.

pub mod bencode;
mod config;
pub mod dht;
pub mod engine;
pub mod merkle;
pub mod metainfo;
mod snapshot;

pub use config::{NetworkOptions, MAX_METADATA_BYTES, MAX_READ_BYTES};
pub use dht::{
    is_routable_ipv4, parse_compact_peers, run_dht_get_peers, DiscoveredPeer,
    DEFAULT_DHT_BOOTSTRAP_NODES,
};
pub use engine::{
    PureBlobMapping, PureEngineOptions, PureEngineStats, PureTorrentEngine, PureTorrentRoute,
    FALLBACK_UDP_TRACKERS,
};
pub use merkle::{
    compute_file_v2_hashes, compute_merkle_root, compute_piece_merkle_hash, merkle_pad_hash,
    FileMerkleVerifier, HashRequestParams, HASH_CHUNK_MAX, MERKLE_BLOCK_SIZE,
};
pub use metainfo::{
    create_torrent_from_snapshot, is_magnet_or_infohash, parse_info_dict, parse_magnet,
    parse_torrent_bytes, ParsedMagnet, PureFormat, PureMetadata, RawSpanFile, TorrentFileEntry,
    TorrentVersion, V2PieceInfo, MAX_TORRENT_FILE_BYTES,
};
pub use snapshot::{File, Snapshot};

#[cfg(feature = "libtorrent")]
mod ffi;
#[cfg(feature = "libtorrent")]
mod paid;
#[cfg(feature = "libtorrent")]
mod route;
#[cfg(feature = "libtorrent")]
mod torrent;
#[cfg(feature = "libtorrent")]
pub use paid::{PaidClientConfig, PaidPeerStats, PaidSeedConfig, SellerIdentity, SellerPublicKey};
#[cfg(feature = "libtorrent")]
pub use route::{BlobMapping, TorrentRoute};
#[cfg(feature = "libtorrent")]
pub use torrent::{Format, Metadata, Seed, Stats, Torrent};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("BitTorrent: {0}")]
    Engine(String),
    #[error("torrent read timed out; content availability is unknown")]
    Timeout,
    #[error("torrent operation cancelled")]
    Cancelled,
    #[error("encrypted content requires explicit plaintext export permission")]
    PlaintextPermission,
    #[error("hashtree content is missing or invalid")]
    Content,
    #[error(transparent)]
    Store(#[from] hashtree_core::StoreError),
    #[error(transparent)]
    Tree(#[from] hashtree_core::HashTreeError),
    #[error("background torrent operation failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

pub type Result<T> = std::result::Result<T, Error>;
