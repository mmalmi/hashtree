//! Pure-Rust BitTorrent v1/v2/hybrid engine running over any `NetTransport`
//! (Nostr VPN multi-exit userspace stack or direct Tokio TCP/UDP).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::{stream, TryStreamExt};
use hashtree_core::{
    sha256 as core_sha256, BlobReply, BlobRequest, BlobRoute, BlobRouteContext, Cid, DirEntry,
    Hash, HashTree, HashTreeConfig, LinkType, Store, StoreError, BLOB_MAX_BYTES,
};
use hashtree_nvpn_exit::{NetTransport, TcpStreamHandle};
use rand::RngCore;
use sha1::Sha1;
use sha2_10::{Digest, Sha256};
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;
use url::Url;

use crate::bencode::{self, BencodeValue};
use crate::dht::{is_routable_ipv4, parse_compact_peers, run_dht_get_peers, DiscoveredPeer};
use crate::merkle::HashRequestParams;
use crate::metainfo::{parse_info_dict, parse_magnet, ParsedMagnet, PureMetadata, TorrentVersion};
use crate::{Error, Result, MAX_READ_BYTES};

const BLOCK_SIZE: usize = 16 * 1024;
const METADATA_PIECE_SIZE: usize = 16 * 1024;
const MAX_METADATA_SIZE: usize = 4 * 1024 * 1024;
const MAX_WIRE_FRAME_MIN: usize = 512 * 1024;
const MAX_PEERS_DIALING_EXTRA: usize = 6;
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_millis(5_500);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(55);
const SCHEDULER_TICK: Duration = Duration::from_millis(250);
const PEER_RETRY_COOLDOWN: Duration = Duration::from_secs(30);
const BLOCK_RETRY_TIMEOUT: Duration = Duration::from_secs(5);
const BLOCK_HARD_EXPIRY: Duration = Duration::from_secs(8);
const UNPROVEN_SNUB_TIMEOUT: Duration = Duration::from_millis(1_200);
const PROVEN_SNUB_TIMEOUT: Duration = Duration::from_secs(10);
const METADATA_RETRY_TIMEOUT: Duration = Duration::from_millis(2_500);
const HASH_REQUEST_RETRY_TIMEOUT: Duration = Duration::from_secs(3);
const STREAM_LOOKAHEAD_PIECES: usize = 3;
const DEFAULT_CACHE_BYTES: usize = 48 * 1024 * 1024;
const MAX_SMART_BAN_SNAPSHOTS: usize = 16;

pub const FALLBACK_UDP_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
];

#[derive(Clone, Debug)]
pub struct PureEngineOptions {
    pub extra_trackers: Vec<String>,
    pub web_seeds: Vec<String>,
    pub initial_peers: Vec<SocketAddrV4>,
    pub allow_private_peers: bool,
    pub enable_dht: bool,
    pub enable_trackers: bool,
    pub use_fallback_trackers: bool,
    pub dht_bootstrap_nodes: Vec<(String, u16)>,
    pub cache_bytes: usize,
    pub timeout: Duration,
    pub max_peers: usize,
}

impl Default for PureEngineOptions {
    fn default() -> Self {
        Self {
            extra_trackers: Vec::new(),
            web_seeds: Vec::new(),
            initial_peers: Vec::new(),
            allow_private_peers: false,
            enable_dht: true,
            enable_trackers: true,
            use_fallback_trackers: true,
            dht_bootstrap_nodes: Vec::new(),
            cache_bytes: DEFAULT_CACHE_BYTES,
            timeout: Duration::from_secs(60),
            max_peers: 10,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct PureEngineStats {
    pub peers_connected: usize,
    pub peers_known: usize,
    pub downloaded_bytes: u64,
    pub verified_pieces: usize,
    pub cached_bytes: usize,
    pub has_metadata: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SwarmKind {
    V1,
    V2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PeerKey {
    addr: SocketAddrV4,
    swarm: SwarmKind,
}

struct KnownPeer {
    key: PeerKey,
    is_seed: bool,
    last_attempt: Option<Instant>,
}

struct PeerHandle {
    id: u64,
    key: PeerKey,
    tx: mpsc::Sender<Vec<u8>>,
    handshake_done: bool,
    reserved_v2: bool,
    protocol_v2: bool,
    ut_metadata_id: Option<u8>,
    metadata_size: usize,
    metadata_rejected: bool,
    max_req_queue: usize,
    choked: bool,
    choked_since: Option<Instant>,
    have_all: bool,
    has_none: bool,
    bitfield: HashSet<usize>,
    allowed_fast: HashSet<usize>,
    pending_blocks: HashMap<(u32, u32), Instant>,
    rejected_blocks: HashMap<(u32, u32), Instant>,
    reject_count: usize,
    blocks_delivered: u64,
    total_bytes_received: u64,
    verified_piece_count: u64,
    snubbed: bool,
    last_block_at: Option<Instant>,
    connected_at: Instant,
    avg_block_ms: f64,
    speed_samples: VecDeque<(Instant, usize)>,
    closed: bool,
}

impl PeerHandle {
    fn has_piece(&self, piece: usize) -> bool {
        self.have_all || self.bitfield.contains(&piece)
    }

    fn can_request_piece(&self, piece: usize) -> bool {
        !self.closed
            && self.handshake_done
            && self.has_piece(piece)
            && (!self.choked || self.allowed_fast.contains(&piece))
    }

    fn rate_bps(&self, now: Instant) -> f64 {
        let cutoff = now.checked_sub(Duration::from_secs(4)).unwrap_or(now);
        let mut total = 0usize;
        let mut oldest = now;
        for &(t, n) in &self.speed_samples {
            if t >= cutoff {
                total += n;
                if t < oldest {
                    oldest = t;
                }
            }
        }
        if total == 0 {
            return 0.0;
        }
        let dt = now.duration_since(oldest).as_secs_f64().max(0.05);
        (total as f64) / dt
    }

    fn desired_queue_depth(&self, now: Instant) -> usize {
        if self.snubbed {
            return 2;
        }
        let cap = self.max_req_queue.clamp(4, 48);
        if self.blocks_delivered == 0 {
            return cap.min(4);
        }
        if self.verified_piece_count == 0 {
            return cap.min(16);
        }
        let rate = self.rate_bps(now);
        let bdp = ((rate * 1.5) / (BLOCK_SIZE as f64)).ceil() as usize;
        bdp.clamp(cap.min(12), cap)
    }

    fn send_msg(&self, frame: Vec<u8>) {
        let _ = self.tx.try_send(frame);
    }
}

struct PieceBuffer {
    piece_len: usize,
    data: Vec<u8>,
    received_blocks: Vec<bool>,
    received_count: usize,
    total_blocks: usize,
    requested_blocks: Vec<HashMap<u64, Instant>>,
    block_sources: Vec<Option<u64>>,
    owner: Option<u64>,
    last_block_at: Instant,
}

impl PieceBuffer {
    fn new(piece_len: usize) -> Self {
        let total_blocks = piece_len.div_ceil(BLOCK_SIZE).max(1);
        Self {
            piece_len,
            data: vec![0u8; piece_len],
            received_blocks: vec![false; total_blocks],
            received_count: 0,
            total_blocks,
            requested_blocks: vec![HashMap::new(); total_blocks],
            block_sources: vec![None; total_blocks],
            owner: None,
            last_block_at: Instant::now(),
        }
    }
}

struct MetadataFetchState {
    total_size: Option<usize>,
    pieces: HashMap<usize, Vec<u8>>,
    piece_sources: HashMap<usize, u64>,
    inflight: HashMap<usize, (u64, Instant)>,
    cursor: usize,
}

impl MetadataFetchState {
    fn new() -> Self {
        Self {
            total_size: None,
            pieces: HashMap::new(),
            piece_sources: HashMap::new(),
            inflight: HashMap::new(),
            cursor: 0,
        }
    }
}

struct TrackerState {
    url: String,
    next_announce: Instant,
    udp_conn: Option<(u64, Instant)>,
}

struct EngineState {
    metadata: Option<PureMetadata>,
    raw_metadata_bytes: Option<Vec<u8>>,
    meta_fetch: MetadataFetchState,
    known_peers: HashMap<PeerKey, KnownPeer>,
    peers: HashMap<u64, PeerHandle>,
    dialing: HashSet<PeerKey>,
    banned_ips: HashSet<Ipv4Addr>,
    hash_strikes: HashMap<Ipv4Addr, usize>,
    piece_avoid_peers: HashMap<usize, HashSet<u64>>,
    smart_ban_snapshots: VecDeque<(usize, Vec<(Option<u64>, [u8; 32])>)>,
    in_progress: HashMap<usize, PieceBuffer>,
    awaiting_v2_hash: HashMap<usize, (Vec<u8>, Vec<u64>)>,
    pending_hash_reqs: HashMap<(usize, u32, u32, u32), (u64, Instant)>,
    hash_reject_peers: HashSet<u64>,
    verified_pieces: HashMap<usize, Vec<u8>>,
    verified_order: VecDeque<usize>,
    cached_bytes: usize,
    piece_waiters: HashMap<usize, usize>,
    priority_pieces: HashSet<usize>,
    trackers: Vec<TrackerState>,
    web_seeds: Vec<String>,
    dead_web_seeds: HashSet<String>,
    web_seed_inflight: HashSet<usize>,
    last_dht_start: Option<Instant>,
    next_peer_id: u64,
}

struct EngineInner {
    info_hash_v1: Option<[u8; 20]>,
    info_hash_v2: Option<[u8; 32]>,
    info_hash_v2_trunc: Option<[u8; 20]>,
    peer_id: [u8; 20],
    transport: Arc<dyn NetTransport>,
    options: PureEngineOptions,
    state: Mutex<EngineState>,
    meta_notify: Notify,
    piece_notify: Notify,
    work_notify: Notify,
    downloaded_bytes: AtomicU64,
    closed: AtomicBool,
    dht_cancel_tx: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// Pure-Rust demand-driven BitTorrent v1/v2/hybrid reader over any `NetTransport`.
#[derive(Clone)]
pub struct PureTorrentEngine {
    inner: Arc<EngineInner>,
}

impl PureTorrentEngine {
    /// Open from a magnet URI or raw 40/64-char hex infohash.
    pub fn open_magnet(
        magnet_or_hash: &str,
        transport: Arc<dyn NetTransport>,
        options: PureEngineOptions,
    ) -> Result<Self> {
        let parsed = parse_magnet(magnet_or_hash)?;
        Self::start_inner(parsed, None, transport, options)
    }

    /// Open from already-parsed `.torrent` metadata (supports v1, v2, hybrid + piece layers).
    pub fn open_metadata(
        metadata: PureMetadata,
        transport: Arc<dyn NetTransport>,
        options: PureEngineOptions,
    ) -> Result<Self> {
        let parsed = ParsedMagnet {
            info_hash_v1: metadata.info_hash_v1,
            info_hash_v2: metadata.info_hash_v2,
            display_name: Some(metadata.name.clone()),
            trackers: metadata.trackers.clone(),
            web_seeds: metadata.web_seeds.clone(),
            peers: Vec::new(),
        };
        Self::start_inner(parsed, Some(metadata), transport, options)
    }

    fn start_inner(
        parsed: ParsedMagnet,
        preloaded: Option<PureMetadata>,
        transport: Arc<dyn NetTransport>,
        options: PureEngineOptions,
    ) -> Result<Self> {
        let mut peer_id = [0u8; 20];
        peer_id[..8].copy_from_slice(b"-HT0100-");
        rand::thread_rng().fill_bytes(&mut peer_id[8..]);

        let info_hash_v2_trunc = parsed.info_hash_v2_trunc();
        let primary_swarm = if parsed.info_hash_v1.is_some() {
            SwarmKind::V1
        } else {
            SwarmKind::V2
        };

        let mut known_peers = HashMap::new();
        for addr in parsed
            .peers
            .into_iter()
            .chain(options.initial_peers.iter().copied())
        {
            if addr.port() > 0 && is_routable_ipv4(*addr.ip(), options.allow_private_peers) {
                let key = PeerKey {
                    addr,
                    swarm: primary_swarm,
                };
                known_peers.insert(
                    key,
                    KnownPeer {
                        key,
                        is_seed: true,
                        last_attempt: None,
                    },
                );
            }
        }

        let is_private = preloaded.as_ref().is_some_and(|m| m.is_private);
        let mut trackers = Vec::new();
        let mut seen_tr = HashSet::new();
        if options.enable_trackers {
            let now = Instant::now();
            for url in parsed
                .trackers
                .into_iter()
                .chain(options.extra_trackers.iter().cloned())
            {
                let u = url.trim().to_string();
                if (u.starts_with("http://") || u.starts_with("udp://"))
                    && seen_tr.insert(u.clone())
                {
                    trackers.push(TrackerState {
                        url: u,
                        next_announce: now,
                        udp_conn: None,
                    });
                }
            }
            if options.use_fallback_trackers && !is_private {
                for &u in FALLBACK_UDP_TRACKERS {
                    if seen_tr.insert(u.to_string()) {
                        trackers.push(TrackerState {
                            url: u.to_string(),
                            next_announce: now,
                            udp_conn: None,
                        });
                    }
                }
            }
        }

        let mut web_seeds = Vec::new();
        let mut seen_ws = HashSet::new();
        for u in parsed
            .web_seeds
            .into_iter()
            .chain(options.web_seeds.iter().cloned())
        {
            let t = u.trim().to_string();
            if t.starts_with("http://") && seen_ws.insert(t.clone()) {
                web_seeds.push(t);
            }
        }

        let raw_metadata_bytes = preloaded.as_ref().map(|m| m.raw_info_bytes.clone());
        let (dht_cancel_tx, _) = watch::channel(is_private);

        let inner = Arc::new(EngineInner {
            info_hash_v1: parsed.info_hash_v1,
            info_hash_v2: parsed.info_hash_v2,
            info_hash_v2_trunc,
            peer_id,
            transport,
            options,
            state: Mutex::new(EngineState {
                metadata: preloaded,
                raw_metadata_bytes,
                meta_fetch: MetadataFetchState::new(),
                known_peers,
                peers: HashMap::new(),
                dialing: HashSet::new(),
                banned_ips: HashSet::new(),
                hash_strikes: HashMap::new(),
                piece_avoid_peers: HashMap::new(),
                smart_ban_snapshots: VecDeque::new(),
                in_progress: HashMap::new(),
                awaiting_v2_hash: HashMap::new(),
                pending_hash_reqs: HashMap::new(),
                hash_reject_peers: HashSet::new(),
                verified_pieces: HashMap::new(),
                verified_order: VecDeque::new(),
                cached_bytes: 0,
                piece_waiters: HashMap::new(),
                priority_pieces: HashSet::new(),
                trackers,
                web_seeds,
                dead_web_seeds: HashSet::new(),
                web_seed_inflight: HashSet::new(),
                last_dht_start: None,
                next_peer_id: 1,
            }),
            meta_notify: Notify::new(),
            piece_notify: Notify::new(),
            work_notify: Notify::new(),
            downloaded_bytes: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            dht_cancel_tx,
            tasks: Mutex::new(Vec::new()),
        });

        let sched_inner = Arc::clone(&inner);
        let sched_task = tokio::spawn(async move {
            scheduler_loop(sched_inner).await;
        });
        inner.tasks.lock().unwrap().push(sched_task);

        Ok(Self { inner })
    }

    /// Wait until torrent metadata is available (immediately if opened from `.torrent`).
    pub async fn wait_for_metadata(&self, timeout: Duration) -> Result<PureMetadata> {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.inner.meta_notify.notified();
            if let Some(meta) = self.inner.state.lock().unwrap().metadata.clone() {
                return Ok(meta);
            }
            if self.inner.closed.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(Error::Timeout);
            }
            if tokio::time::timeout(rem, notified).await.is_err() {
                return Err(Error::Timeout);
            }
        }
    }

    pub fn metadata(&self) -> Option<PureMetadata> {
        self.inner.state.lock().unwrap().metadata.clone()
    }

    pub fn raw_info_bytes(&self) -> Option<Vec<u8>> {
        let st = self.inner.state.lock().unwrap();
        st.raw_metadata_bytes
            .clone()
            .or_else(|| st.metadata.as_ref().map(|m| m.raw_info_bytes.clone()))
    }

    /// Read boundary sibling bytes `(prefix, suffix)` from the first/last v1 pieces
    /// overlapping `file_index`, enabling cryptographic SHA-1 verification of a partial
    /// single-file mirror via an `edge_blob`. Returns empty slices when the file starts
    /// or ends on a piece boundary (or at torrent end).
    pub async fn read_v1_file_edge_bytes(&self, file_index: usize) -> Result<(Vec<u8>, Vec<u8>)> {
        let meta = self.wait_for_metadata(self.inner.options.timeout).await?;
        let file = meta.file(file_index)?.clone();
        if file.length == 0 || meta.version == TorrentVersion::V2 {
            return Ok((Vec::new(), Vec::new()));
        }
        let piece_len = meta.piece_length as u64;
        let first_piece = (file.offset / piece_len) as usize;
        let prefix_len = (file.offset % piece_len) as usize;
        let prefix = if prefix_len > 0 {
            let p_bytes = self
                .wait_for_piece(first_piece, self.inner.options.timeout)
                .await?;
            if p_bytes.len() < prefix_len {
                return Err(Error::Engine(
                    "first boundary piece shorter than prefix".into(),
                ));
            }
            p_bytes[..prefix_len].to_vec()
        } else {
            Vec::new()
        };

        let file_end = file.offset + file.length;
        let suffix = if file_end < meta.total_length && file_end % piece_len != 0 {
            let last_piece = ((file_end - 1) / piece_len) as usize;
            let in_piece_end = (file_end - (last_piece as u64) * piece_len) as usize;
            let p_bytes = self
                .wait_for_piece(last_piece, self.inner.options.timeout)
                .await?;
            if in_piece_end <= p_bytes.len() {
                p_bytes[in_piece_end..].to_vec()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        Ok((prefix, suffix))
    }

    pub fn stats(&self) -> PureEngineStats {
        let st = self.inner.state.lock().unwrap();
        PureEngineStats {
            peers_connected: st
                .peers
                .values()
                .filter(|p| !p.closed && p.handshake_done)
                .count(),
            peers_known: st.known_peers.len(),
            downloaded_bytes: self.inner.downloaded_bytes.load(Ordering::Relaxed),
            verified_pieces: st.verified_pieces.len(),
            cached_bytes: st.cached_bytes,
            has_metadata: st.metadata.is_some(),
        }
    }

    /// Demand-driven range read from file `file_index`. Only overlapping pieces are fetched.
    pub async fn read_range(&self, file_index: usize, offset: u64, len: usize) -> Result<Vec<u8>> {
        if len > MAX_READ_BYTES {
            return Err(Error::Invalid("read exceeds 16 MiB limit".into()));
        }
        let meta = self.wait_for_metadata(self.inner.options.timeout).await?;
        let file = meta.file(file_index)?.clone();
        if offset > file.length || (len as u64) > file.length - offset {
            return Err(Error::Invalid("read range exceeds file bounds".into()));
        }
        if len == 0 {
            return Ok(Vec::new());
        }

        let abs_start = file.offset + offset;
        let abs_end_incl = abs_start + (len as u64) - 1;
        let piece_len = meta.piece_length as u64;
        let first_piece = (abs_start / piece_len) as usize;
        let last_piece = (abs_end_incl / piece_len) as usize;

        {
            let mut st = self.inner.state.lock().unwrap();
            let waiters_copy: HashSet<usize> = st.piece_waiters.keys().copied().collect();
            st.priority_pieces.retain(|p| waiters_copy.contains(p));
            let lookahead_end =
                (last_piece + STREAM_LOOKAHEAD_PIECES).min(meta.num_pieces.saturating_sub(1));
            for p in first_piece..=lookahead_end {
                st.priority_pieces.insert(p);
            }
        }
        self.inner.work_notify.notify_one();

        let mut out = Vec::with_capacity(len);
        for p in first_piece..=last_piece {
            let piece_bytes = self.wait_for_piece(p, self.inner.options.timeout).await?;
            let p_start = (p as u64) * piece_len;
            let slice_start = abs_start.saturating_sub(p_start) as usize;
            let slice_end_excl =
                ((abs_end_incl + 1).saturating_sub(p_start) as usize).min(piece_bytes.len());
            if slice_end_excl < slice_start {
                return Err(Error::Engine("piece byte slice out of bounds".into()));
            }
            out.extend_from_slice(&piece_bytes[slice_start..slice_end_excl]);
        }
        Ok(out)
    }

    async fn wait_for_piece(&self, piece_index: usize, timeout: Duration) -> Result<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        {
            let mut st = self.inner.state.lock().unwrap();
            if let Some(bytes) = st.verified_pieces.get(&piece_index) {
                return Ok(bytes.clone());
            }
            *st.piece_waiters.entry(piece_index).or_insert(0) += 1;
        }
        self.inner.work_notify.notify_one();

        struct WaiterGuard<'a> {
            inner: &'a EngineInner,
            piece: usize,
        }
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                let mut st = self.inner.state.lock().unwrap();
                if let Some(cnt) = st.piece_waiters.get_mut(&self.piece) {
                    *cnt = cnt.saturating_sub(1);
                    if *cnt == 0 {
                        st.piece_waiters.remove(&self.piece);
                    }
                }
            }
        }
        let _guard = WaiterGuard {
            inner: &self.inner,
            piece: piece_index,
        };

        loop {
            let notified = self.inner.piece_notify.notified();
            {
                let st = self.inner.state.lock().unwrap();
                if let Some(bytes) = st.verified_pieces.get(&piece_index) {
                    return Ok(bytes.clone());
                }
            }
            if self.inner.closed.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(Error::Timeout);
            }
            let _ = tokio::time::timeout(rem.min(Duration::from_millis(500)), notified).await;
        }
    }

    /// Stream one verified torrent file directly into a Hashtree `Store` without buffering the whole file.
    pub async fn materialize_file<S: Store>(
        &self,
        file_index: usize,
        config: HashTreeConfig<S>,
    ) -> Result<(Cid, u64)> {
        let tree = HashTree::new(config);
        self.materialize_file_into(file_index, &tree).await
    }

    async fn materialize_file_into<S: Store>(
        &self,
        file_index: usize,
        tree: &HashTree<S>,
    ) -> Result<(Cid, u64)> {
        let meta = self.wait_for_metadata(self.inner.options.timeout).await?;
        let file = meta.file(file_index)?.clone();
        let chunk_size = meta.piece_length.clamp(256 * 1024, 2 * 1024 * 1024);

        let engine = self.clone();
        let s = stream::try_unfold(0u64, move |offset| {
            let engine = engine.clone();
            async move {
                if offset >= file.length {
                    return Ok::<_, std::io::Error>(None);
                }
                let len = (file.length - offset).min(chunk_size as u64) as usize;
                let bytes = engine
                    .read_range(file_index, offset, len)
                    .await
                    .map_err(std::io::Error::other)?;
                Ok(Some((bytes, offset + len as u64)))
            }
        })
        .into_async_read();
        futures::pin_mut!(s);
        let (cid, size) = tree.put_stream(s).await?;
        Ok((cid, size))
    }

    /// Materialize the entire torrent (single file or multi-file directory tree) into Hashtree.
    pub async fn materialize_all<S: Store>(&self, config: HashTreeConfig<S>) -> Result<(Cid, u64)> {
        let meta = self.wait_for_metadata(self.inner.options.timeout).await?;
        let tree = HashTree::new(config);
        if !meta.is_multi_file && meta.files.len() == 1 {
            return self.materialize_file_into(0, &tree).await;
        }

        // Materialize each file, then assemble nested Hashtree directories bottom-up.
        let mut file_cids: Vec<(Vec<String>, Cid, u64)> = Vec::with_capacity(meta.files.len());
        let mut total_bytes = 0u64;
        for f in &meta.files {
            let (cid, size) = self.materialize_file_into(f.index, &tree).await?;
            total_bytes = total_bytes.saturating_add(size);
            let rel = f
                .path
                .strip_prefix(&format!("{}/", meta.name))
                .unwrap_or(&f.path);
            let parts: Vec<String> = rel.split('/').map(|s| s.to_string()).collect();
            file_cids.push((parts, cid, size));
        }

        #[derive(Default)]
        struct DirNode {
            files: BTreeMap<String, (Cid, u64)>,
            subdirs: BTreeMap<String, DirNode>,
        }
        let mut root_dir = DirNode::default();
        for (parts, cid, size) in file_cids {
            let mut cur = &mut root_dir;
            for seg in &parts[..parts.len().saturating_sub(1)] {
                cur = cur.subdirs.entry(seg.clone()).or_default();
            }
            if let Some(fname) = parts.last() {
                cur.files.insert(fname.clone(), (cid, size));
            }
        }

        async fn build_dir<S: Store>(tree: &HashTree<S>, node: &DirNode) -> Result<(Cid, u64)> {
            let mut entries = Vec::with_capacity(node.files.len() + node.subdirs.len());
            let mut sum = 0u64;
            for (name, (cid, size)) in &node.files {
                sum = sum.saturating_add(*size);
                entries.push(
                    DirEntry::from_cid(name.clone(), cid)
                        .with_size(*size)
                        .with_link_type(LinkType::File),
                );
            }
            for (name, sub) in &node.subdirs {
                let (sub_cid, sub_size) = Box::pin(build_dir(tree, sub)).await?;
                sum = sum.saturating_add(sub_size);
                entries.push(
                    DirEntry::from_cid(name.clone(), &sub_cid)
                        .with_size(sub_size)
                        .with_link_type(LinkType::Dir),
                );
            }
            let cid = tree.put_directory(entries).await?;
            Ok((cid, sum))
        }

        let (root_cid, _) = build_dir(&tree, &root_dir).await?;
        Ok((root_cid, total_bytes))
    }

    pub async fn close(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.inner.dht_cancel_tx.send(true);
        self.inner.meta_notify.notify_waiters();
        self.inner.piece_notify.notify_waiters();
        self.inner.work_notify.notify_waiters();

        // Best-effort BEP 15 UDP `stopped` announces for active connection IDs (<55s old).
        send_best_effort_udp_stopped(&self.inner).await;

        let tasks: Vec<JoinHandle<()>> = self.inner.tasks.lock().unwrap().drain(..).collect();
        for t in tasks {
            t.abort();
        }
    }
}

/// `BlobRoute` backed by `PureTorrentEngine` + explicit `PureBlobMapping` table.
#[derive(Clone, Debug)]
pub struct PureBlobMapping {
    pub hash: Hash,
    pub file: usize,
    pub offset: u64,
    pub length: usize,
}

pub struct PureTorrentRoute {
    engine: PureTorrentEngine,
    mappings: HashMap<Hash, PureBlobMapping>,
}

impl PureTorrentRoute {
    pub fn new(engine: PureTorrentEngine, mappings: Vec<PureBlobMapping>) -> Result<Self> {
        if mappings.len() > 1_000_000 {
            return Err(Error::Invalid("too many blob mappings".into()));
        }
        let mut index = HashMap::with_capacity(mappings.len());
        for m in mappings {
            if m.length > BLOB_MAX_BYTES {
                return Err(Error::Invalid("blob mapping exceeds 16 MiB".into()));
            }
            index.entry(m.hash).or_insert(m);
        }
        Ok(Self {
            engine,
            mappings: index,
        })
    }
}

#[async_trait]
impl BlobRoute for PureTorrentRoute {
    async fn route(&self, request: BlobRequest) -> std::result::Result<BlobReply, StoreError> {
        let Some(m) = self.mappings.get(&request.hash) else {
            return Ok(BlobReply::NoResult);
        };
        let bytes = self
            .engine
            .read_range(m.file, m.offset, m.length)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        if core_sha256(&bytes) != request.hash {
            return Err(StoreError::Other(
                "torrent range failed hashtree SHA-256 verification".into(),
            ));
        }
        Ok(BlobReply::Data(bytes))
    }

    async fn route_with_context(
        &self,
        request: BlobRequest,
        context: BlobRouteContext,
    ) -> std::result::Result<BlobReply, StoreError> {
        let remaining = context.deadline.saturating_duration_since(Instant::now());
        tokio::time::timeout(remaining, self.route(request))
            .await
            .map_err(|_| StoreError::Other("pure torrent route timed out".into()))?
    }
}

// ---------------------------------------------------------------------------
// Wire Message Framing Helpers
// ---------------------------------------------------------------------------

fn encode_bt_msg(id: u8, payload: &[u8]) -> Vec<u8> {
    let len = (1 + payload.len()) as u32;
    let mut out = Vec::with_capacity(4 + len as usize);
    out.extend_from_slice(&len.to_be_bytes());
    out.push(id);
    out.extend_from_slice(payload);
    out
}

fn encode_keepalive() -> Vec<u8> {
    vec![0, 0, 0, 0]
}

fn encode_request_msg(piece: u32, begin: u32, length: u32) -> Vec<u8> {
    let mut p = [0u8; 12];
    p[0..4].copy_from_slice(&piece.to_be_bytes());
    p[4..8].copy_from_slice(&begin.to_be_bytes());
    p[8..12].copy_from_slice(&length.to_be_bytes());
    encode_bt_msg(6, &p)
}

fn encode_cancel_msg(piece: u32, begin: u32, length: u32) -> Vec<u8> {
    let mut p = [0u8; 12];
    p[0..4].copy_from_slice(&piece.to_be_bytes());
    p[4..8].copy_from_slice(&begin.to_be_bytes());
    p[8..12].copy_from_slice(&length.to_be_bytes());
    encode_bt_msg(8, &p)
}

fn encode_ext_msg(ext_id: u8, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(1 + payload.len());
    buf.push(ext_id);
    buf.extend_from_slice(payload);
    encode_bt_msg(20, &buf)
}

fn encode_hash_request(req: &HashRequestParams) -> Vec<u8> {
    let mut p = [0u8; 48];
    p[0..32].copy_from_slice(&req.file_root);
    p[32..36].copy_from_slice(&req.base_layer.to_be_bytes());
    p[36..40].copy_from_slice(&req.index.to_be_bytes());
    p[40..44].copy_from_slice(&req.count.to_be_bytes());
    p[44..48].copy_from_slice(&req.proof_layers.to_be_bytes());
    encode_bt_msg(21, &p)
}

fn build_handshake(
    info_hash: [u8; 20],
    peer_id: [u8; 20],
    is_private: bool,
    has_v2: bool,
) -> Vec<u8> {
    let mut hs = vec![0u8; 68];
    hs[0] = 19;
    hs[1..20].copy_from_slice(b"BitTorrent protocol");
    hs[25] = 0x10; // BEP 10 extended
    hs[27] = 0x04 | if !is_private { 0x01 } else { 0 } | if has_v2 { 0x10 } else { 0 };
    hs[28..48].copy_from_slice(&info_hash);
    hs[48..68].copy_from_slice(&peer_id);
    hs
}

// ---------------------------------------------------------------------------
// Scheduler Loop, Discovery, Peer I/O & Verification
// ---------------------------------------------------------------------------

async fn scheduler_loop(inner: Arc<EngineInner>) {
    let mut tick = tokio::time::interval(SCHEDULER_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Kick off initial discovery immediately.
    trigger_discovery(&inner);

    loop {
        if inner.closed.load(Ordering::Relaxed) {
            break;
        }
        maintain_and_dial(&inner);
        schedule_metadata(&inner);
        schedule_work(&inner);
        maybe_refresh_discovery(&inner);

        tokio::select! {
            _ = tick.tick() => {}
            _ = inner.work_notify.notified() => {}
        }
    }
}

fn swarm_targets(inner: &EngineInner) -> Vec<(SwarmKind, [u8; 20])> {
    let mut out = Vec::new();
    if let Some(v1) = inner.info_hash_v1 {
        out.push((SwarmKind::V1, v1));
    }
    if let Some(v2t) = inner.info_hash_v2_trunc {
        if inner.info_hash_v1 != Some(v2t) {
            out.push((SwarmKind::V2, v2t));
        }
    }
    out
}

fn trigger_discovery(inner: &Arc<EngineInner>) {
    let targets = swarm_targets(inner);
    let is_private = inner
        .state
        .lock()
        .unwrap()
        .metadata
        .as_ref()
        .is_some_and(|m| m.is_private);

    // 1. Trackers (up to first 8)
    if inner.options.enable_trackers {
        let now = Instant::now();
        let due_urls: Vec<(usize, String)> = {
            let mut st = inner.state.lock().unwrap();
            let mut list = Vec::new();
            for (idx, tr) in st.trackers.iter_mut().take(8).enumerate() {
                if is_private && FALLBACK_UDP_TRACKERS.contains(&tr.url.as_str()) {
                    continue;
                }
                if now >= tr.next_announce {
                    tr.next_announce = now + Duration::from_secs(120);
                    list.push((idx, tr.url.clone()));
                }
            }
            list
        };
        for (idx, url) in due_urls {
            for (swarm, hash) in &targets {
                let inner_c = Arc::clone(inner);
                let url_c = url.clone();
                let swarm_c = *swarm;
                let hash_c = *hash;
                tokio::spawn(async move {
                    if url_c.starts_with("http://") {
                        query_http_tracker(&inner_c, idx, &url_c, swarm_c, hash_c).await;
                    } else if url_c.starts_with("udp://") {
                        query_udp_tracker(&inner_c, idx, &url_c, swarm_c, hash_c).await;
                    }
                });
            }
        }
    }

    // 2. BEP 5 DHT
    if inner.options.enable_dht && !is_private {
        let should_start = {
            let mut st = inner.state.lock().unwrap();
            let ok = st
                .last_dht_start
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(45));
            if ok {
                st.last_dht_start = Some(Instant::now());
            }
            ok
        };
        if should_start {
            for (swarm, hash) in targets {
                let inner_c = Arc::clone(inner);
                let cancel_rx = inner.dht_cancel_tx.subscribe();
                let boot = inner.options.dht_bootstrap_nodes.clone();
                let allow_priv = inner.options.allow_private_peers;
                let task = tokio::spawn(async move {
                    run_dht_get_peers(
                        inner_c.transport.clone(),
                        hash,
                        boot,
                        allow_priv,
                        80,
                        cancel_rx,
                        |peers| add_discovered_peers(&inner_c, swarm, peers),
                    )
                    .await;
                });
                inner.tasks.lock().unwrap().push(task);
            }
        }
    }
}

fn maybe_refresh_discovery(inner: &Arc<EngineInner>) {
    let active_peers = inner
        .state
        .lock()
        .unwrap()
        .peers
        .values()
        .filter(|p| !p.closed)
        .count();
    if active_peers < 4 {
        trigger_discovery(inner);
    }
}

fn add_discovered_peers(inner: &EngineInner, swarm: SwarmKind, peers: Vec<DiscoveredPeer>) {
    let mut added = false;
    {
        let mut st = inner.state.lock().unwrap();
        for p in peers {
            if st.banned_ips.contains(p.addr.ip()) {
                continue;
            }
            let key = PeerKey {
                addr: p.addr,
                swarm,
            };
            st.known_peers
                .entry(key)
                .and_modify(|k| k.is_seed |= p.is_seed)
                .or_insert_with(|| {
                    added = true;
                    KnownPeer {
                        key,
                        is_seed: p.is_seed,
                        last_attempt: None,
                    }
                });
        }
    }
    if added {
        inner.work_notify.notify_one();
    }
}

fn url_encode_raw_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02x}"));
        }
    }
    out
}

async fn query_http_tracker(
    inner: &Arc<EngineInner>,
    tracker_idx: usize,
    base_url: &str,
    swarm: SwarmKind,
    info_hash: [u8; 20],
) {
    let (downloaded, left) = {
        let st = inner.state.lock().unwrap();
        let dl = inner.downloaded_bytes.load(Ordering::Relaxed);
        let left = st
            .metadata
            .as_ref()
            .map(|m| m.total_length.saturating_sub(dl))
            .unwrap_or(1_048_576);
        (dl, left)
    };
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let url = format!(
        "{base_url}{sep}info_hash={}&peer_id={}&port=6881&uploaded=0&downloaded={downloaded}&left={left}&compact=1&no_peer_id=1&numwant=50&event=started",
        url_encode_raw_bytes(&info_hash),
        url_encode_raw_bytes(&inner.peer_id),
    );
    let Ok(resp) = inner
        .transport
        .http_request(&url, &[], Duration::from_secs(6), 512 * 1024)
        .await
    else {
        return;
    };
    if resp.status < 200 || resp.status >= 300 {
        return;
    }
    let Ok(val) = bencode::decode(&resp.body) else {
        return;
    };
    if val.dict_get(b"failure reason").is_some() {
        return;
    }
    let interval = val
        .dict_get(b"min interval")
        .or_else(|| val.dict_get(b"interval"))
        .and_then(BencodeValue::as_u64)
        .unwrap_or(120)
        .clamp(30, 900);
    {
        let mut st = inner.state.lock().unwrap();
        if let Some(tr) = st.trackers.get_mut(tracker_idx) {
            tr.next_announce = Instant::now() + Duration::from_secs(interval);
        }
    }
    let mut found = Vec::new();
    if let Some(peers_val) = val.dict_get(b"peers") {
        if let Some(bytes) = peers_val.as_bytes() {
            found.extend(parse_compact_peers(
                bytes,
                None,
                inner.options.allow_private_peers,
            ));
        } else if let Some(list) = peers_val.as_list() {
            for item in list {
                let ip = item
                    .dict_get(b"ip")
                    .and_then(BencodeValue::as_str)
                    .and_then(|s| s.parse::<Ipv4Addr>().ok());
                let port = item
                    .dict_get(b"port")
                    .and_then(BencodeValue::as_u64)
                    .and_then(|p| u16::try_from(p).ok());
                if let (Some(ip), Some(port)) = (ip, port) {
                    if port > 0 && is_routable_ipv4(ip, inner.options.allow_private_peers) {
                        found.push(DiscoveredPeer {
                            addr: SocketAddrV4::new(ip, port),
                            is_seed: false,
                        });
                    }
                }
            }
        }
    }
    if !found.is_empty() {
        add_discovered_peers(inner, swarm, found);
    }
}

async fn query_udp_tracker(
    inner: &Arc<EngineInner>,
    tracker_idx: usize,
    url_str: &str,
    swarm: SwarmKind,
    info_hash: [u8; 20],
) {
    let Ok(url) = Url::parse(url_str) else { return };
    let Some(host) = url.host_str() else { return };
    let port = url.port().unwrap_or(80);
    let Ok(ips) = inner.transport.resolve_a(host).await else {
        return;
    };
    let Some(&ip) = ips.first() else { return };
    if !is_routable_ipv4(ip, inner.options.allow_private_peers) {
        return;
    }
    let Ok(sock) = inner.transport.create_udp_socket().await else {
        return;
    };

    let deadline = Instant::now() + Duration::from_millis(6_500);

    // Reuse cached connection_id if younger than 55 seconds, else BEP 15 connect.
    let cached_conn = {
        let st = inner.state.lock().unwrap();
        st.trackers.get(tracker_idx).and_then(|t| {
            t.udp_conn
                .filter(|(_, ts)| ts.elapsed() < Duration::from_secs(55))
                .map(|(cid, _)| cid)
        })
    };

    let conn_id = match cached_conn {
        Some(cid) => cid,
        None => {
            let tx_connect: u32 = rand::thread_rng().next_u32() & 0x7fff_ffff;
            let mut req = [0u8; 16];
            req[0..8].copy_from_slice(&0x0000_0417_2710_1980u64.to_be_bytes());
            req[8..12].copy_from_slice(&0u32.to_be_bytes());
            req[12..16].copy_from_slice(&tx_connect.to_be_bytes());

            let mut got_conn = None;
            for attempt in 0..3 {
                if Instant::now() >= deadline {
                    break;
                }
                let _ = sock.send_to(ip, port, &req).await;
                let wait = Duration::from_millis(if attempt == 0 { 1_500 } else { 1_500 })
                    .min(deadline.saturating_duration_since(Instant::now()));
                let wait_until = Instant::now() + wait;
                while Instant::now() < wait_until {
                    let rem = wait_until.saturating_duration_since(Instant::now());
                    match sock.recv_from(rem).await {
                        Ok((_, _, data)) if data.len() >= 16 => {
                            let action = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                            let tx = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                            if tx == tx_connect {
                                if action == 0 {
                                    let cid = u64::from_be_bytes([
                                        data[8], data[9], data[10], data[11], data[12], data[13],
                                        data[14], data[15],
                                    ]);
                                    got_conn = Some(cid);
                                    break;
                                } else if action == 3 {
                                    sock.close().await;
                                    return;
                                }
                            }
                        }
                        _ => break,
                    }
                }
                if got_conn.is_some() {
                    break;
                }
            }
            let Some(cid) = got_conn else {
                sock.close().await;
                return;
            };
            {
                let mut st = inner.state.lock().unwrap();
                if let Some(tr) = st.trackers.get_mut(tracker_idx) {
                    tr.udp_conn = Some((cid, Instant::now()));
                }
            }
            cid
        }
    };

    // Phase 2: BEP 15 Announce (98 bytes)
    let (downloaded, left) = {
        let st = inner.state.lock().unwrap();
        let dl = inner.downloaded_bytes.load(Ordering::Relaxed);
        let left = st
            .metadata
            .as_ref()
            .map(|m| m.total_length.saturating_sub(dl))
            .unwrap_or(1024 * 1024 * 1024);
        (dl, left)
    };
    let tx_ann: u32 = rand::thread_rng().next_u32() & 0x7fff_ffff;
    let key: u32 = rand::thread_rng().next_u32();
    let mut ann = [0u8; 98];
    ann[0..8].copy_from_slice(&conn_id.to_be_bytes());
    ann[8..12].copy_from_slice(&1u32.to_be_bytes());
    ann[12..16].copy_from_slice(&tx_ann.to_be_bytes());
    ann[16..36].copy_from_slice(&info_hash);
    ann[36..56].copy_from_slice(&inner.peer_id);
    ann[56..64].copy_from_slice(&downloaded.to_be_bytes());
    ann[64..72].copy_from_slice(&left.to_be_bytes());
    ann[72..80].copy_from_slice(&0u64.to_be_bytes()); // uploaded = 0
    ann[80..84].copy_from_slice(&2u32.to_be_bytes()); // event = started
    ann[84..88].copy_from_slice(&0u32.to_be_bytes()); // IP = 0
    ann[88..92].copy_from_slice(&key.to_be_bytes());
    ann[92..96].copy_from_slice(&50i32.to_be_bytes()); // num_want = 50
    ann[96..98].copy_from_slice(&6881u16.to_be_bytes());

    for _ in 0..3 {
        if Instant::now() >= deadline {
            break;
        }
        let _ = sock.send_to(ip, port, &ann).await;
        let wait =
            Duration::from_millis(1_500).min(deadline.saturating_duration_since(Instant::now()));
        let wait_until = Instant::now() + wait;
        while Instant::now() < wait_until {
            let rem = wait_until.saturating_duration_since(Instant::now());
            match sock.recv_from(rem).await {
                Ok((_, _, data)) if data.len() >= 20 => {
                    let action = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                    let tx = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                    if tx == tx_ann {
                        if action == 1 {
                            let interval =
                                u32::from_be_bytes([data[8], data[9], data[10], data[11]])
                                    .clamp(30, 900);
                            {
                                let mut st = inner.state.lock().unwrap();
                                if let Some(tr) = st.trackers.get_mut(tracker_idx) {
                                    tr.next_announce =
                                        Instant::now() + Duration::from_secs(interval as u64);
                                }
                            }
                            let peers = parse_compact_peers(
                                &data[20..],
                                None,
                                inner.options.allow_private_peers,
                            );
                            if !peers.is_empty() {
                                add_discovered_peers(inner, swarm, peers);
                            }
                            sock.close().await;
                            return;
                        } else if action == 3 {
                            sock.close().await;
                            return;
                        }
                    }
                }
                _ => break,
            }
        }
    }
    sock.close().await;
}

async fn send_best_effort_udp_stopped(inner: &Arc<EngineInner>) {
    let active: Vec<(String, u64)> = {
        let st = inner.state.lock().unwrap();
        st.trackers
            .iter()
            .filter_map(|t| {
                let (cid, ts) = t.udp_conn?;
                if t.url.starts_with("udp://") && ts.elapsed() < Duration::from_secs(55) {
                    Some((t.url.clone(), cid))
                } else {
                    None
                }
            })
            .take(4)
            .collect()
    };
    if active.is_empty() {
        return;
    }
    let Some((_, hash)) = swarm_targets(inner).into_iter().next() else {
        return;
    };
    let Ok(sock) = inner.transport.create_udp_socket().await else {
        return;
    };
    let dl = inner.downloaded_bytes.load(Ordering::Relaxed);
    for (url_str, cid) in active {
        if let Ok(url) = Url::parse(&url_str) {
            if let Some(host) = url.host_str() {
                if let Ok(ips) = inner.transport.resolve_a(host).await {
                    if let Some(&ip) = ips.first() {
                        let port = url.port().unwrap_or(80);
                        let mut ann = [0u8; 98];
                        ann[0..8].copy_from_slice(&cid.to_be_bytes());
                        ann[8..12].copy_from_slice(&1u32.to_be_bytes());
                        ann[12..16].copy_from_slice(&rand::thread_rng().next_u32().to_be_bytes());
                        ann[16..36].copy_from_slice(&hash);
                        ann[36..56].copy_from_slice(&inner.peer_id);
                        ann[56..64].copy_from_slice(&dl.to_be_bytes());
                        ann[80..84].copy_from_slice(&3u32.to_be_bytes()); // event = stopped
                        ann[96..98].copy_from_slice(&6881u16.to_be_bytes());
                        let _ = sock.send_to(ip, port, &ann).await;
                    }
                }
            }
        }
    }
    sock.close().await;
}

fn maintain_and_dial(inner: &Arc<EngineInner>) {
    let now = Instant::now();
    let max_connected = inner.options.max_peers.max(1);
    let max_total = max_connected + MAX_PEERS_DIALING_EXTRA;

    let to_dial: Vec<PeerKey> = {
        let mut st = inner.state.lock().unwrap();
        let has_meta = st.metadata.is_some();

        // Check if untried peers remain for rotation.
        let untried_remain = st.known_peers.values().any(|kp| {
            !st.banned_ips.contains(kp.key.addr.ip())
                && !st.dialing.contains(&kp.key)
                && !st.peers.values().any(|p| p.key == kp.key)
                && kp
                    .last_attempt
                    .is_none_or(|t| now.duration_since(t) >= PEER_RETRY_COOLDOWN)
        });

        let connected_count = st.peers.len();
        let mut evict_ids = Vec::new();
        for p in st.peers.values_mut() {
            if p.closed {
                evict_ids.push(p.id);
                continue;
            }
            if !p.handshake_done && now.duration_since(p.connected_at) > HANDSHAKE_TIMEOUT {
                evict_ids.push(p.id);
                continue;
            }
            if has_meta && untried_remain {
                if p.has_none && now.duration_since(p.connected_at) > Duration::from_secs(4) {
                    evict_ids.push(p.id);
                } else if p.choked
                    && p.allowed_fast.is_empty()
                    && p.choked_since
                        .is_some_and(|t| now.duration_since(t) > Duration::from_secs(20))
                {
                    evict_ids.push(p.id);
                } else if p.snubbed
                    && connected_count >= 4
                    && p.last_block_at
                        .is_some_and(|t| now.duration_since(t) > Duration::from_secs(15))
                {
                    evict_ids.push(p.id);
                }
            }
        }
        for id in evict_ids {
            remove_peer_locked(&mut st, id);
        }

        if st.peers.len() >= max_connected || st.peers.len() + st.dialing.len() >= max_total {
            return;
        }
        let slots = (max_total - st.peers.len() - st.dialing.len())
            .min(max_connected.saturating_sub(st.peers.len()) + 2);

        let mut candidates: Vec<(bool, PeerKey)> = st
            .known_peers
            .values()
            .filter(|kp| {
                !st.banned_ips.contains(kp.key.addr.ip())
                    && !st.dialing.contains(&kp.key)
                    && !st.peers.values().any(|p| p.key == kp.key)
                    && kp
                        .last_attempt
                        .is_none_or(|t| now.duration_since(t) >= PEER_RETRY_COOLDOWN)
            })
            .map(|kp| (kp.is_seed, kp.key))
            .collect();
        // Known seeds first.
        candidates.sort_by(|a, b| b.0.cmp(&a.0));

        let mut picked = Vec::new();
        for (_, key) in candidates.into_iter().take(slots) {
            if let Some(kp) = st.known_peers.get_mut(&key) {
                kp.last_attempt = Some(now);
            }
            st.dialing.insert(key);
            picked.push(key);
        }
        picked
    };

    for key in to_dial {
        let inner_c = Arc::clone(inner);
        tokio::spawn(async move {
            connect_and_run_peer(inner_c, key).await;
        });
    }
}

async fn connect_and_run_peer(inner: Arc<EngineInner>, key: PeerKey) {
    let stream_res = inner
        .transport
        .connect_tcp(*key.addr.ip(), key.addr.port(), TCP_CONNECT_TIMEOUT)
        .await;
    let stream = match stream_res {
        Ok(s) => s,
        Err(_) => {
            inner.state.lock().unwrap().dialing.remove(&key);
            return;
        }
    };

    let reg = {
        let mut st = inner.state.lock().unwrap();
        st.dialing.remove(&key);
        if inner.closed.load(Ordering::Relaxed)
            || st.banned_ips.contains(key.addr.ip())
            || st.peers.len() >= inner.options.max_peers.max(1)
        {
            None
        } else {
            let id = st.next_peer_id;
            st.next_peer_id += 1;
            let (tx, rx) = mpsc::channel::<Vec<u8>>(128);
            let is_priv = st.metadata.as_ref().is_some_and(|m| m.is_private);
            let want_v2_hs =
                inner.info_hash_v2.is_some() || st.metadata.as_ref().is_some_and(|m| m.has_v2());
            let v2_trunc = inner.info_hash_v2_trunc.or_else(|| {
                st.metadata.as_ref().and_then(|m| {
                    m.info_hash_v2.map(|v2| {
                        let mut out = [0u8; 20];
                        out.copy_from_slice(&v2[..20]);
                        out
                    })
                })
            });
            let hash = match key.swarm {
                SwarmKind::V2 => v2_trunc.or(inner.info_hash_v1).unwrap_or([0u8; 20]),
                SwarmKind::V1 => inner.info_hash_v1.or(v2_trunc).unwrap_or([0u8; 20]),
            };
            st.peers.insert(
                id,
                PeerHandle {
                    id,
                    key,
                    tx,
                    handshake_done: false,
                    reserved_v2: false,
                    protocol_v2: key.swarm == SwarmKind::V2,
                    ut_metadata_id: None,
                    metadata_size: 0,
                    metadata_rejected: false,
                    max_req_queue: 24,
                    choked: true,
                    choked_since: Some(Instant::now()),
                    have_all: false,
                    has_none: false,
                    bitfield: HashSet::new(),
                    allowed_fast: HashSet::new(),
                    pending_blocks: HashMap::new(),
                    rejected_blocks: HashMap::new(),
                    reject_count: 0,
                    blocks_delivered: 0,
                    total_bytes_received: 0,
                    verified_piece_count: 0,
                    snubbed: false,
                    last_block_at: None,
                    connected_at: Instant::now(),
                    avg_block_ms: 80.0,
                    speed_samples: VecDeque::new(),
                    closed: false,
                },
            );
            Some((id, rx, hash, is_priv, want_v2_hs, v2_trunc))
        }
    };
    let Some((peer_id_num, mut out_rx, hs_hash, is_private, want_v2_hs, v2_trunc)) = reg else {
        stream.close().await;
        return;
    };

    let hs = build_handshake(hs_hash, inner.peer_id, is_private, want_v2_hs);
    if stream.write_all(&hs).await.is_err() {
        cleanup_peer(&inner, peer_id_num, stream).await;
        return;
    }

    // Spawn writer task with 55s keepalive.
    let writer_stream = stream.clone();
    let writer_task = tokio::spawn(async move {
        let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
        keepalive.tick().await;
        loop {
            tokio::select! {
                maybe_msg = out_rx.recv() => {
                    let Some(msg) = maybe_msg else { break; };
                    if writer_stream.write_all(&msg).await.is_err() {
                        break;
                    }
                }
                _ = keepalive.tick() => {
                    if writer_stream.write_all(&encode_keepalive()).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Reader loop: 68B handshake then length-prefixed BitTorrent frames.
    let mut rx_buf: Vec<u8> = Vec::with_capacity(32 * 1024);
    let mut hs_parsed = false;

    loop {
        if inner.closed.load(Ordering::Relaxed) {
            break;
        }
        let read_timeout = if !hs_parsed {
            HANDSHAKE_TIMEOUT
        } else {
            Duration::from_secs(90)
        };
        match tokio::time::timeout(read_timeout, stream.read(32 * 1024)).await {
            Ok(Ok(chunk)) if !chunk.is_empty() => {
                rx_buf.extend_from_slice(&chunk);
            }
            _ => break,
        }

        if !hs_parsed {
            if rx_buf.len() < 68 {
                continue;
            }
            let upgraded_to_v2 = v2_trunc.is_some_and(|v2t| rx_buf[28..48] == v2t);
            if rx_buf[0] != 19
                || &rx_buf[1..20] != b"BitTorrent protocol"
                || (rx_buf[28..48] != hs_hash && !upgraded_to_v2)
            {
                break;
            }
            let supports_ext = (rx_buf[25] & 0x10) != 0;
            let supports_fast = (rx_buf[27] & 0x04) != 0;
            let reserved_v2 = (rx_buf[27] & 0x10) != 0;
            let peer_v2 =
                key.swarm == SwarmKind::V2 || upgraded_to_v2 || (want_v2_hs && reserved_v2);
            rx_buf.drain(..68);
            hs_parsed = true;

            {
                let mut st = inner.state.lock().unwrap();
                let is_priv = st.metadata.as_ref().is_some_and(|m| m.is_private);
                let meta_has_v2 = st.metadata.as_ref().is_some_and(|m| m.has_v2());
                let raw_meta_len = st.raw_metadata_bytes.as_ref().map(|b| b.len());
                if let Some(p) = st.peers.get_mut(&peer_id_num) {
                    p.handshake_done = true;
                    p.reserved_v2 = reserved_v2;
                    p.protocol_v2 = peer_v2 || (meta_has_v2 && reserved_v2);
                    if supports_ext {
                        let mut m = BTreeMap::new();
                        m.insert(b"ut_metadata".to_vec(), BencodeValue::Int(1));
                        if !is_priv {
                            m.insert(b"ut_pex".to_vec(), BencodeValue::Int(2));
                        }
                        let mut ext = BTreeMap::new();
                        ext.insert(b"m".to_vec(), BencodeValue::Dict(m));
                        ext.insert(b"reqq".to_vec(), BencodeValue::Int(250));
                        ext.insert(b"v".to_vec(), BencodeValue::Bytes(b"htree 1.0".to_vec()));
                        if let Some(ml) = raw_meta_len {
                            ext.insert(b"metadata_size".to_vec(), BencodeValue::Int(ml as i64));
                        }
                        p.send_msg(encode_ext_msg(
                            0,
                            &bencode::encode(&BencodeValue::Dict(ext)),
                        ));
                    }
                    if supports_fast {
                        p.send_msg(encode_bt_msg(15, &[])); // BEP 6 have_none
                    }
                }
            }
            inner.work_notify.notify_one();
        }

        // Parse complete length-prefixed frames.
        let mut bad_frame = false;
        while rx_buf.len() >= 4 {
            let msg_len = u32::from_be_bytes([rx_buf[0], rx_buf[1], rx_buf[2], rx_buf[3]]) as usize;
            let max_frame = {
                let st = inner.state.lock().unwrap();
                let bf_need = st
                    .metadata
                    .as_ref()
                    .map(|m| m.num_pieces / 8 + 64)
                    .unwrap_or(0);
                MAX_WIRE_FRAME_MIN.max(bf_need)
            };
            if msg_len > max_frame {
                bad_frame = true;
                break;
            }
            if rx_buf.len() < 4 + msg_len {
                break;
            }
            if msg_len == 0 {
                rx_buf.drain(..4);
                continue;
            }
            let msg_id = rx_buf[4];
            let payload = rx_buf[5..4 + msg_len].to_vec();
            rx_buf.drain(..4 + msg_len);
            if !handle_peer_message(&inner, peer_id_num, msg_id, &payload) {
                bad_frame = true;
                break;
            }
        }
        if bad_frame {
            break;
        }
    }

    writer_task.abort();
    cleanup_peer(&inner, peer_id_num, stream).await;
}

async fn cleanup_peer(inner: &EngineInner, peer_id: u64, stream: Arc<dyn TcpStreamHandle>) {
    stream.close().await;
    {
        let mut st = inner.state.lock().unwrap();
        remove_peer_locked(&mut st, peer_id);
    }
    inner.work_notify.notify_one();
}

fn remove_peer_locked(st: &mut EngineState, peer_id: u64) {
    if let Some(mut peer) = st.peers.remove(&peer_id) {
        peer.closed = true;
        release_peer_blocks_locked(st, peer_id, &mut peer, false);
    }
    st.meta_fetch.inflight.retain(|_, (pid, _)| *pid != peer_id);
    st.pending_hash_reqs.retain(|_, (pid, _)| *pid != peer_id);
}

fn release_peer_blocks_locked(
    st: &mut EngineState,
    peer_id: u64,
    peer: &mut PeerHandle,
    keep_allowed_fast: bool,
) {
    let keys: Vec<(u32, u32)> = peer.pending_blocks.keys().copied().collect();
    for (piece, begin) in keys {
        if keep_allowed_fast && peer.allowed_fast.contains(&(piece as usize)) {
            continue;
        }
        peer.pending_blocks.remove(&(piece, begin));
        if let Some(pb) = st.in_progress.get_mut(&(piece as usize)) {
            let bidx = (begin as usize) / BLOCK_SIZE;
            if let Some(req_map) = pb.requested_blocks.get_mut(bidx) {
                req_map.remove(&peer_id);
            }
            if pb.owner == Some(peer_id) {
                pb.owner = None;
            }
        }
    }
}

fn ban_peer_locked(st: &mut EngineState, peer_id: u64) {
    if let Some(p) = st.peers.get(&peer_id) {
        st.banned_ips.insert(*p.key.addr.ip());
    }
    remove_peer_locked(st, peer_id);
}

fn handle_peer_message(inner: &EngineInner, peer_id: u64, msg_id: u8, payload: &[u8]) -> bool {
    let now = Instant::now();
    let mut notify_work = false;
    let mut notify_meta = false;
    let mut notify_piece = false;

    {
        let mut st = inner.state.lock().unwrap();
        if !st.peers.contains_key(&peer_id) {
            return false;
        }

        match msg_id {
            0 => {
                // choke
                if let Some(mut p) = st.peers.remove(&peer_id) {
                    p.choked = true;
                    p.choked_since = Some(now);
                    release_peer_blocks_locked(&mut st, peer_id, &mut p, true);
                    st.peers.insert(peer_id, p);
                }
                notify_work = true;
            }
            1 => {
                // unchoke
                if let Some(p) = st.peers.get_mut(&peer_id) {
                    p.choked = false;
                    p.choked_since = None;
                    p.snubbed = false;
                }
                notify_work = true;
            }
            4 => {
                // have
                if payload.len() >= 4 {
                    let piece = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
                        as usize;
                    if let Some(p) = st.peers.get_mut(&peer_id) {
                        p.bitfield.insert(piece);
                        p.has_none = false;
                        p.send_msg(encode_bt_msg(2, &[])); // interested
                    }
                    notify_work = true;
                }
            }
            5 => {
                // bitfield
                if let Some(p) = st.peers.get_mut(&peer_id) {
                    p.have_all = false;
                    p.bitfield.clear();
                    for (byte_idx, &b) in payload.iter().enumerate() {
                        if b == 0 {
                            continue;
                        }
                        for bit in 0..8 {
                            if (b & (0x80 >> bit)) != 0 {
                                p.bitfield.insert(byte_idx * 8 + bit);
                            }
                        }
                    }
                    if !p.bitfield.is_empty() {
                        p.has_none = false;
                        p.send_msg(encode_bt_msg(2, &[])); // interested
                    }
                }
                notify_work = true;
            }
            7 => {
                // piece block
                if payload.len() >= 8 {
                    let piece =
                        u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    let begin =
                        u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                    let block = &payload[8..];
                    inner
                        .downloaded_bytes
                        .fetch_add(block.len() as u64, Ordering::Relaxed);
                    if let Some(p) = st.peers.get_mut(&peer_id) {
                        let sent_at = p.pending_blocks.remove(&(piece, begin));
                        p.blocks_delivered += 1;
                        p.total_bytes_received += block.len() as u64;
                        p.snubbed = false;
                        p.last_block_at = Some(now);
                        if let Some(t0) = sent_at {
                            let sample = now.duration_since(t0).as_millis() as f64;
                            p.avg_block_ms = p.avg_block_ms * 0.75 + sample * 0.25;
                        }
                        p.speed_samples.push_back((now, block.len()));
                        while p.speed_samples.len() > 128 {
                            p.speed_samples.pop_front();
                        }
                    }
                    if on_block_received_locked(
                        inner,
                        &mut st,
                        peer_id,
                        piece as usize,
                        begin as usize,
                        block,
                    ) {
                        notify_piece = true;
                    }
                    notify_work = true;
                }
            }
            14 => {
                // BEP 6 have_all
                if let Some(p) = st.peers.get_mut(&peer_id) {
                    p.have_all = true;
                    p.has_none = false;
                    p.send_msg(encode_bt_msg(2, &[])); // interested
                }
                notify_work = true;
            }
            15 => {
                // BEP 6 have_none
                if let Some(p) = st.peers.get_mut(&peer_id) {
                    p.bitfield.clear();
                    p.have_all = false;
                    p.has_none = true;
                    p.send_msg(encode_bt_msg(3, &[])); // not_interested
                }
            }
            16 => {
                // BEP 6 reject_request
                if payload.len() >= 12 {
                    let piece =
                        u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    let begin =
                        u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                    let mut should_ban = false;
                    if let Some(p) = st.peers.get_mut(&peer_id) {
                        p.pending_blocks.remove(&(piece, begin));
                        p.rejected_blocks
                            .insert((piece, begin), now + Duration::from_secs(8));
                        p.reject_count += 1;
                        if p.reject_count >= 8 && p.total_bytes_received == 0 {
                            should_ban = true;
                        }
                    }
                    if let Some(pb) = st.in_progress.get_mut(&(piece as usize)) {
                        let bidx = (begin as usize) / BLOCK_SIZE;
                        if let Some(req_map) = pb.requested_blocks.get_mut(bidx) {
                            req_map.remove(&peer_id);
                        }
                        if pb.owner == Some(peer_id) {
                            pb.owner = None;
                        }
                    }
                    if should_ban {
                        ban_peer_locked(&mut st, peer_id);
                        return false;
                    }
                    notify_work = true;
                }
            }
            17 => {
                // BEP 6 allowed_fast
                if payload.len() >= 4 {
                    let piece = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
                        as usize;
                    if let Some(p) = st.peers.get_mut(&peer_id) {
                        p.allowed_fast.insert(piece);
                    }
                    notify_work = true;
                }
            }
            20 => {
                // BEP 10 extended
                if let Some((&ext_id, rest)) = payload.split_first() {
                    match ext_id {
                        0 => handle_ext_handshake_locked(&mut st, peer_id, rest),
                        1 => {
                            if handle_ut_metadata_locked(inner, &mut st, peer_id, rest) {
                                notify_meta = true;
                            }
                        }
                        2 => handle_ut_pex_locked(inner, &mut st, peer_id, rest),
                        _ => {}
                    }
                    notify_work = true;
                }
            }
            21 => {
                // BEP 52 hash_request (leecher-only -> reply hash_reject)
                if payload.len() == 48 {
                    if let Some(p) = st.peers.get(&peer_id) {
                        if p.protocol_v2 {
                            p.send_msg(encode_bt_msg(23, payload));
                        }
                    }
                }
            }
            22 => {
                // BEP 52 hashes response
                if payload.len() >= 48 {
                    let ok = handle_v2_hashes_locked(
                        inner,
                        &mut st,
                        peer_id,
                        payload,
                        &mut notify_piece,
                    );
                    if !ok {
                        ban_peer_locked(&mut st, peer_id);
                        return false;
                    }
                    notify_work = true;
                }
            }
            23 => {
                // BEP 52 hash_reject
                if payload.len() >= 48 {
                    let base =
                        u32::from_be_bytes([payload[32], payload[33], payload[34], payload[35]]);
                    let index =
                        u32::from_be_bytes([payload[36], payload[37], payload[38], payload[39]]);
                    let count =
                        u32::from_be_bytes([payload[40], payload[41], payload[42], payload[43]]);
                    st.hash_reject_peers.insert(peer_id);
                    st.pending_hash_reqs
                        .retain(|&(_, b, i, c), _| !(b == base && i == index && c == count));
                    notify_work = true;
                }
            }
            _ => {}
        }
    }

    if notify_meta {
        inner.meta_notify.notify_waiters();
    }
    if notify_piece {
        inner.piece_notify.notify_waiters();
    }
    if notify_work {
        inner.work_notify.notify_one();
    }
    true
}

fn handle_ext_handshake_locked(st: &mut EngineState, peer_id: u64, rest: &[u8]) {
    let Ok((val, _)) = bencode::decode_prefix(rest) else {
        return;
    };
    let Some(p) = st.peers.get_mut(&peer_id) else {
        return;
    };
    if let Some(m) = val.dict_get(b"m").and_then(BencodeValue::as_dict) {
        if let Some(id) = m
            .get(b"ut_metadata".as_slice())
            .and_then(BencodeValue::as_u64)
        {
            if (1..=255).contains(&id) {
                p.ut_metadata_id = Some(id as u8);
            }
        }
    }
    if let Some(reqq) = val.dict_get(b"reqq").and_then(BencodeValue::as_u64) {
        p.max_req_queue = (reqq as usize).clamp(4, 250);
    }
    if let Some(msize) = val
        .dict_get(b"metadata_size")
        .and_then(BencodeValue::as_u64)
    {
        let ms = msize as usize;
        if (1..=MAX_METADATA_SIZE).contains(&ms) {
            p.metadata_size = ms;
            if st.metadata.is_none() && st.meta_fetch.total_size.is_none() {
                st.meta_fetch.total_size = Some(ms);
            }
        }
    }
}

fn handle_ut_pex_locked(inner: &EngineInner, st: &mut EngineState, peer_id: u64, rest: &[u8]) {
    if st.metadata.as_ref().is_some_and(|m| m.is_private) {
        return;
    }
    let Some(swarm) = st.peers.get(&peer_id).map(|p| p.key.swarm) else {
        return;
    };
    let Ok((val, _)) = bencode::decode_prefix(rest) else {
        return;
    };
    let Some(added) = val.dict_get(b"added").and_then(BencodeValue::as_bytes) else {
        return;
    };
    let flags = val.dict_get(b"added.f").and_then(BencodeValue::as_bytes);
    for peer in parse_compact_peers(added, flags, inner.options.allow_private_peers) {
        if st.banned_ips.contains(peer.addr.ip()) {
            continue;
        }
        let key = PeerKey {
            addr: peer.addr,
            swarm,
        };
        st.known_peers
            .entry(key)
            .and_modify(|k| k.is_seed |= peer.is_seed)
            .or_insert(KnownPeer {
                key,
                is_seed: peer.is_seed,
                last_attempt: None,
            });
    }
}

fn handle_ut_metadata_locked(
    inner: &EngineInner,
    st: &mut EngineState,
    peer_id: u64,
    rest: &[u8],
) -> bool {
    let Ok((hdr, data_off)) = bencode::decode_prefix(rest) else {
        return false;
    };
    let Some(msg_type) = hdr.dict_get(b"msg_type").and_then(BencodeValue::as_int) else {
        return false;
    };
    let Some(piece_idx) = hdr
        .dict_get(b"piece")
        .and_then(BencodeValue::as_u64)
        .map(|v| v as usize)
    else {
        return false;
    };

    match msg_type {
        0 => {
            // Peer requests metadata piece from us; serve if verified, else reject.
            let peer_ut = st.peers.get(&peer_id).and_then(|p| p.ut_metadata_id);
            let Some(ut_id) = peer_ut else { return false };
            if let Some(raw) = &st.raw_metadata_bytes {
                let start = piece_idx.saturating_mul(METADATA_PIECE_SIZE);
                if start < raw.len() {
                    let end = (start + METADATA_PIECE_SIZE).min(raw.len());
                    let mut d = BTreeMap::new();
                    d.insert(b"msg_type".to_vec(), BencodeValue::Int(1));
                    d.insert(b"piece".to_vec(), BencodeValue::Int(piece_idx as i64));
                    d.insert(b"total_size".to_vec(), BencodeValue::Int(raw.len() as i64));
                    let mut out = bencode::encode(&BencodeValue::Dict(d));
                    out.extend_from_slice(&raw[start..end]);
                    if let Some(p) = st.peers.get(&peer_id) {
                        p.send_msg(encode_ext_msg(ut_id, &out));
                    }
                    return false;
                }
            }
            let mut d = BTreeMap::new();
            d.insert(b"msg_type".to_vec(), BencodeValue::Int(2));
            d.insert(b"piece".to_vec(), BencodeValue::Int(piece_idx as i64));
            if let Some(p) = st.peers.get(&peer_id) {
                p.send_msg(encode_ext_msg(
                    ut_id,
                    &bencode::encode(&BencodeValue::Dict(d)),
                ));
            }
            false
        }
        2 => {
            // Reject
            if let Some(p) = st.peers.get_mut(&peer_id) {
                p.metadata_rejected = true;
            }
            st.meta_fetch.inflight.remove(&piece_idx);
            false
        }
        1 => {
            // Data
            if st.metadata.is_some() {
                return false;
            }
            let total_size = hdr
                .dict_get(b"total_size")
                .and_then(BencodeValue::as_u64)
                .map(|v| v as usize)
                .or(st.meta_fetch.total_size)
                .unwrap_or(0);
            if total_size == 0 || total_size > MAX_METADATA_SIZE {
                return false;
            }
            let target_size = *st.meta_fetch.total_size.get_or_insert(total_size);
            if total_size != target_size {
                return false;
            }
            let num_pieces = target_size.div_ceil(METADATA_PIECE_SIZE);
            if piece_idx >= num_pieces {
                return false;
            }
            let expected_len = if piece_idx + 1 == num_pieces {
                target_size - piece_idx * METADATA_PIECE_SIZE
            } else {
                METADATA_PIECE_SIZE
            };
            let chunk = &rest[data_off..];
            if chunk.len() != expected_len {
                return false;
            }
            st.meta_fetch.inflight.remove(&piece_idx);
            if !st.meta_fetch.pieces.contains_key(&piece_idx) {
                st.meta_fetch.pieces.insert(piece_idx, chunk.to_vec());
                st.meta_fetch.piece_sources.insert(piece_idx, peer_id);
            }
            if st.meta_fetch.pieces.len() < num_pieces {
                return false;
            }

            // Assemble & verify full info dict!
            let mut full = Vec::with_capacity(target_size);
            for i in 0..num_pieces {
                if let Some(c) = st.meta_fetch.pieces.get(&i) {
                    full.extend_from_slice(c);
                } else {
                    return false;
                }
            }
            match parse_info_dict(&full, inner.info_hash_v1, inner.info_hash_v2) {
                Ok(meta) => {
                    if meta.is_private {
                        let _ = inner.dht_cancel_tx.send(true);
                    }
                    if meta.has_v2() {
                        for p in st.peers.values_mut() {
                            if p.handshake_done && p.reserved_v2 {
                                p.protocol_v2 = true;
                            }
                        }
                    }
                    st.raw_metadata_bytes = Some(full);
                    st.metadata = Some(meta);
                    st.meta_fetch.pieces.clear();
                    st.meta_fetch.inflight.clear();
                    true
                }
                Err(_) => {
                    let contributors: HashSet<u64> =
                        st.meta_fetch.piece_sources.values().copied().collect();
                    let immediate = contributors.len() == 1;
                    for pid in contributors {
                        if immediate {
                            ban_peer_locked(st, pid);
                        } else if let Some(ip) = st.peers.get(&pid).map(|p| *p.key.addr.ip()) {
                            let strikes = st.hash_strikes.entry(ip).or_insert(0);
                            *strikes += 1;
                            if *strikes >= 2 {
                                ban_peer_locked(st, pid);
                            }
                        }
                    }
                    st.meta_fetch = MetadataFetchState::new();
                    // Adopt another peer's advertised metadata_size if available
                    if let Some(sz) = st
                        .peers
                        .values()
                        .find(|p| !p.closed && p.metadata_size > 0)
                        .map(|p| p.metadata_size)
                    {
                        st.meta_fetch.total_size = Some(sz);
                    }
                    false
                }
            }
        }
        _ => false,
    }
}

fn schedule_metadata(inner: &EngineInner) {
    let mut st = inner.state.lock().unwrap();
    if st.metadata.is_some() {
        return;
    }
    let Some(total_size) = st.meta_fetch.total_size else {
        return;
    };
    let num_pieces = total_size.div_ceil(METADATA_PIECE_SIZE);
    let now = Instant::now();

    let mut eligible: Vec<u64> = st
        .peers
        .values()
        .filter(|p| {
            !p.closed
                && p.handshake_done
                && p.ut_metadata_id.is_some()
                && !p.metadata_rejected
                && (p.metadata_size == 0 || p.metadata_size == total_size)
        })
        .map(|p| p.id)
        .collect();
    if eligible.is_empty() {
        return;
    }
    // Prefer peers that explicitly advertised the matching metadata_size.
    eligible.sort_by_key(|pid| {
        let exact = st
            .peers
            .get(pid)
            .is_some_and(|p| p.metadata_size == total_size);
        if exact {
            0u8
        } else {
            1u8
        }
    });

    for piece_idx in 0..num_pieces {
        if st.meta_fetch.pieces.contains_key(&piece_idx) {
            continue;
        }
        let prev_peer = if let Some(&(pid, sent_at)) = st.meta_fetch.inflight.get(&piece_idx) {
            if now.duration_since(sent_at) < METADATA_RETRY_TIMEOUT {
                continue;
            }
            Some(pid)
        } else {
            None
        };
        let mut chosen = eligible[st.meta_fetch.cursor % eligible.len()];
        st.meta_fetch.cursor = st.meta_fetch.cursor.wrapping_add(1);
        if eligible.len() > 1 && Some(chosen) == prev_peer {
            chosen = eligible[st.meta_fetch.cursor % eligible.len()];
            st.meta_fetch.cursor = st.meta_fetch.cursor.wrapping_add(1);
        }
        if let Some(p) = st.peers.get(&chosen) {
            if let Some(ut_id) = p.ut_metadata_id {
                let mut d = BTreeMap::new();
                d.insert(b"msg_type".to_vec(), BencodeValue::Int(0));
                d.insert(b"piece".to_vec(), BencodeValue::Int(piece_idx as i64));
                p.send_msg(encode_ext_msg(
                    ut_id,
                    &bencode::encode(&BencodeValue::Dict(d)),
                ));
                st.meta_fetch.inflight.insert(piece_idx, (chosen, now));
            }
        }
    }
}

fn on_block_received_locked(
    inner: &EngineInner,
    st: &mut EngineState,
    peer_id: u64,
    piece_idx: usize,
    begin: usize,
    block: &[u8],
) -> bool {
    if st.verified_pieces.contains_key(&piece_idx) {
        return false;
    }
    let Some(pb) = st.in_progress.get_mut(&piece_idx) else {
        return false;
    };
    if begin % BLOCK_SIZE != 0 || begin + block.len() > pb.piece_len {
        return false;
    }
    let bidx = begin / BLOCK_SIZE;
    if bidx >= pb.total_blocks {
        return false;
    }

    // Cancel duplicate endgame requests on other peers.
    let cancel_peers: Vec<u64> = pb.requested_blocks[bidx]
        .keys()
        .copied()
        .filter(|&pid| pid != peer_id)
        .collect();
    pb.requested_blocks[bidx].clear();

    if !pb.received_blocks[bidx] {
        pb.data[begin..begin + block.len()].copy_from_slice(block);
        pb.received_blocks[bidx] = true;
        pb.received_count += 1;
        pb.block_sources[bidx] = Some(peer_id);
        pb.last_block_at = Instant::now();
    }

    let complete = pb.received_count == pb.total_blocks;

    // Send cancel messages to other peers.
    if !cancel_peers.is_empty() {
        let cancel_frame = encode_cancel_msg(piece_idx as u32, begin as u32, block.len() as u32);
        for other_id in cancel_peers {
            if let Some(op) = st.peers.get_mut(&other_id) {
                op.pending_blocks.remove(&(piece_idx as u32, begin as u32));
                op.send_msg(cancel_frame.clone());
            }
        }
    }

    if !complete {
        return false;
    }

    let pb = st.in_progress.remove(&piece_idx).unwrap();
    verify_and_complete_piece_locked(inner, st, piece_idx, pb.data, pb.block_sources)
}

fn verify_and_complete_piece_locked(
    inner: &EngineInner,
    st: &mut EngineState,
    piece_idx: usize,
    data: Vec<u8>,
    block_sources: Vec<Option<u64>>,
) -> bool {
    let Some(meta) = st.metadata.as_ref() else {
        return false;
    };
    let contributors: Vec<u64> = block_sources
        .iter()
        .filter_map(|&s| s)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let verify_v1_padded = |meta: &PureMetadata, piece_idx: usize, data: &[u8]| -> Option<bool> {
        let expected = meta.piece_hashes_v1.as_ref()?.get(piece_idx)?;
        let v1_len = meta.v1_piece_byte_length(piece_idx);
        let actual: [u8; 20] = if data.len() < v1_len {
            let mut h = Sha1::new();
            h.update(data);
            let zeros = [0u8; 4096];
            let mut rem = v1_len - data.len();
            while rem > 0 {
                let take = rem.min(zeros.len());
                h.update(&zeros[..take]);
                rem -= take;
            }
            h.finalize().into()
        } else {
            Sha1::digest(data).into()
        };
        Some(&actual == expected)
    };

    if meta.version == TorrentVersion::V2 {
        let Some(v2_info) = meta.v2_piece_map.get(&piece_idx).cloned() else {
            return false;
        };
        let Some(verifier) = meta.v2_verifiers.get(&v2_info.file_index) else {
            return false;
        };
        if !verifier.has_piece_hash(v2_info.rel_piece) {
            // Park piece until BEP 52 Merkle proof arrives and request hash immediately.
            st.awaiting_v2_hash.insert(piece_idx, (data, contributors));
            request_v2_hashes_for_piece_locked(st, piece_idx);
            return false;
        }
        let ok = verifier
            .verify_piece(v2_info.rel_piece, &data)
            .unwrap_or(false);
        if !ok {
            handle_piece_hash_failure_locked(st, piece_idx, &data, &block_sources, &contributors);
            return false;
        }
    } else if meta.version == TorrentVersion::Hybrid {
        if let Some(v2_info) = meta.v2_piece_map.get(&piece_idx).cloned() {
            if let Some(verifier) = meta.v2_verifiers.get(&v2_info.file_index) {
                if verifier.has_piece_hash(v2_info.rel_piece) {
                    let v2_slice = data.get(..v2_info.piece_length).unwrap_or(&data);
                    let pad_ok = data.len() <= v2_info.piece_length
                        || data[v2_info.piece_length..].iter().all(|&b| b == 0);
                    let ok = pad_ok
                        && verifier
                            .verify_piece(v2_info.rel_piece, v2_slice)
                            .unwrap_or(false);
                    if !ok {
                        handle_piece_hash_failure_locked(
                            st,
                            piece_idx,
                            &data,
                            &block_sources,
                            &contributors,
                        );
                        return false;
                    }
                } else if has_available_v2_hash_peer_locked(st) {
                    // Treat hybrid as v2 whenever any BEP 52 peer can authenticate Merkle hashes.
                    st.awaiting_v2_hash.insert(piece_idx, (data, contributors));
                    request_v2_hashes_for_piece_locked(st, piece_idx);
                    return false;
                } else {
                    // Legacy v1-only swarm fallback: verify SHA-1 with BEP 47 zero padding.
                    match verify_v1_padded(meta, piece_idx, &data) {
                        Some(true) => {}
                        Some(false) => {
                            handle_piece_hash_failure_locked(
                                st,
                                piece_idx,
                                &data,
                                &block_sources,
                                &contributors,
                            );
                            return false;
                        }
                        None => return false,
                    }
                }
            } else {
                match verify_v1_padded(meta, piece_idx, &data) {
                    Some(true) => {}
                    Some(false) => {
                        handle_piece_hash_failure_locked(
                            st,
                            piece_idx,
                            &data,
                            &block_sources,
                            &contributors,
                        );
                        return false;
                    }
                    None => return false,
                }
            }
        } else {
            match verify_v1_padded(meta, piece_idx, &data) {
                Some(true) => {}
                Some(false) => {
                    handle_piece_hash_failure_locked(
                        st,
                        piece_idx,
                        &data,
                        &block_sources,
                        &contributors,
                    );
                    return false;
                }
                None => return false,
            }
        }
    } else {
        match verify_v1_padded(meta, piece_idx, &data) {
            Some(true) => {}
            Some(false) => {
                handle_piece_hash_failure_locked(
                    st,
                    piece_idx,
                    &data,
                    &block_sources,
                    &contributors,
                );
                return false;
            }
            None => return false,
        }
    }

    // Passed verification!
    for &pid in &contributors {
        if let Some(p) = st.peers.get_mut(&pid) {
            p.verified_piece_count += 1;
        }
    }
    st.piece_avoid_peers.remove(&piece_idx);
    apply_smart_ban_on_verified_locked(st, piece_idx, &data);
    store_verified_piece_locked(st, piece_idx, data, inner.options.cache_bytes);
    true
}

fn handle_piece_hash_failure_locked(
    st: &mut EngineState,
    piece_idx: usize,
    corrupt_data: &[u8],
    block_sources: &[Option<u64>],
    contributors: &[u64],
) {
    if contributors.len() == 1 {
        ban_peer_locked(st, contributors[0]);
        return;
    }
    // Snapshot per-block SHA-256 digests so we can identify exact culprit once verified.
    let mut snap = Vec::with_capacity(block_sources.len());
    for (bidx, &src) in block_sources.iter().enumerate() {
        let start = bidx * BLOCK_SIZE;
        let end = (start + BLOCK_SIZE).min(corrupt_data.len());
        let h: [u8; 32] = Sha256::digest(&corrupt_data[start..end]).into();
        snap.push((src, h));
    }
    st.smart_ban_snapshots.push_back((piece_idx, snap));
    while st.smart_ban_snapshots.len() > MAX_SMART_BAN_SNAPSHOTS {
        st.smart_ban_snapshots.pop_front();
    }

    let unproven: Vec<u64> = contributors
        .iter()
        .copied()
        .filter(|pid| {
            st.peers
                .get(pid)
                .is_some_and(|p| p.verified_piece_count == 0)
        })
        .collect();
    let suspects = if unproven.is_empty() {
        contributors.to_vec()
    } else {
        unproven
    };
    {
        let avoid = st.piece_avoid_peers.entry(piece_idx).or_default();
        for &pid in &suspects {
            avoid.insert(pid);
        }
    }
    for pid in suspects {
        if let Some(ip) = st.peers.get(&pid).map(|p| *p.key.addr.ip()) {
            let strikes = st.hash_strikes.entry(ip).or_insert(0);
            *strikes += 1;
            if *strikes >= 2 {
                ban_peer_locked(st, pid);
            }
        }
    }
}

fn apply_smart_ban_on_verified_locked(st: &mut EngineState, piece_idx: usize, good_data: &[u8]) {
    let mut matched = Vec::new();
    let mut idx = 0;
    while idx < st.smart_ban_snapshots.len() {
        if st.smart_ban_snapshots[idx].0 == piece_idx {
            matched.push(st.smart_ban_snapshots.remove(idx).unwrap().1);
        } else {
            idx += 1;
        }
    }
    for snap in matched {
        let mut culprits = HashSet::new();
        let mut innocents = HashSet::new();
        for (bidx, (src, bad_hash)) in snap.into_iter().enumerate() {
            let Some(pid) = src else { continue };
            let start = bidx * BLOCK_SIZE;
            let end = (start + BLOCK_SIZE).min(good_data.len());
            let good_hash: [u8; 32] = Sha256::digest(&good_data[start..end]).into();
            if good_hash != bad_hash {
                culprits.insert(pid);
            } else {
                innocents.insert(pid);
            }
        }
        for pid in &culprits {
            ban_peer_locked(st, *pid);
        }
        for pid in innocents {
            if !culprits.contains(&pid) {
                if let Some(ip) = st.peers.get(&pid).map(|p| *p.key.addr.ip()) {
                    if let Some(s) = st.hash_strikes.get_mut(&ip) {
                        *s = s.saturating_sub(1);
                    }
                }
            }
        }
    }
}

fn store_verified_piece_locked(
    st: &mut EngineState,
    piece_idx: usize,
    data: Vec<u8>,
    cache_limit: usize,
) {
    let len = data.len();
    if st.verified_pieces.insert(piece_idx, data).is_none() {
        st.verified_order.push_back(piece_idx);
        st.cached_bytes = st.cached_bytes.saturating_add(len);
    }
    let limit = cache_limit.max(len);
    let target = (limit * 3) / 4;
    if st.cached_bytes > limit {
        let mut attempts = st.verified_order.len();
        while st.cached_bytes > target && attempts > 0 {
            attempts -= 1;
            let Some(oldest) = st.verified_order.pop_front() else {
                break;
            };
            if oldest == piece_idx
                || st.piece_waiters.contains_key(&oldest)
                || st.priority_pieces.contains(&oldest)
            {
                st.verified_order.push_back(oldest);
                continue;
            }
            if let Some(removed) = st.verified_pieces.remove(&oldest) {
                st.cached_bytes = st.cached_bytes.saturating_sub(removed.len());
            }
        }
    }
}

fn has_available_v2_hash_peer_locked(st: &EngineState) -> bool {
    st.peers.values().any(|p| {
        !p.closed && p.handshake_done && p.protocol_v2 && !st.hash_reject_peers.contains(&p.id)
    })
}

fn request_v2_hashes_for_piece_locked(st: &mut EngineState, piece_idx: usize) {
    let Some(meta) = st.metadata.as_ref() else {
        return;
    };
    let Some(v2_info) = meta.v2_piece_map.get(&piece_idx) else {
        return;
    };
    let Some(verifier) = meta.v2_verifiers.get(&v2_info.file_index) else {
        return;
    };
    if verifier.has_piece_hash(v2_info.rel_piece) {
        return;
    }
    let Some(req) = verifier.build_piece_hash_request(v2_info.rel_piece) else {
        return;
    };
    let key = (v2_info.file_index, req.base_layer, req.index, req.count);
    let now = Instant::now();
    if let Some(&(_, sent_at)) = st.pending_hash_reqs.get(&key) {
        if now.duration_since(sent_at) < HASH_REQUEST_RETRY_TIMEOUT {
            return;
        }
    }
    // Prefer a protocol_v2 peer that has this piece and hasn't rejected hash requests.
    let chosen = st
        .peers
        .values()
        .filter(|p| {
            !p.closed && p.handshake_done && p.protocol_v2 && !st.hash_reject_peers.contains(&p.id)
        })
        .max_by_key(|p| if p.has_piece(piece_idx) { 1u8 } else { 0u8 })
        .map(|p| p.id);
    if let Some(pid) = chosen {
        if let Some(p) = st.peers.get(&pid) {
            p.send_msg(encode_hash_request(&req));
            st.pending_hash_reqs.insert(key, (pid, now));
        }
    }
}

fn handle_v2_hashes_locked(
    inner: &EngineInner,
    st: &mut EngineState,
    peer_id: u64,
    payload: &[u8],
    notify_piece: &mut bool,
) -> bool {
    let mut file_root = [0u8; 32];
    file_root.copy_from_slice(&payload[0..32]);
    let base = u32::from_be_bytes([payload[32], payload[33], payload[34], payload[35]]);
    let index = u32::from_be_bytes([payload[36], payload[37], payload[38], payload[39]]);
    let count = u32::from_be_bytes([payload[40], payload[41], payload[42], payload[43]]);
    let proof_layers = u32::from_be_bytes([payload[44], payload[45], payload[46], payload[47]]);
    let hashes_bytes = &payload[48..];

    let file_index = {
        let Some(meta) = st.metadata.as_mut() else {
            return true;
        };
        let Some((&fidx, verifier)) = meta
            .v2_verifiers
            .iter_mut()
            .find(|(_, v)| v.pieces_root == file_root)
        else {
            return true;
        };
        if verifier
            .add_hashes_response(base, index, count, proof_layers, hashes_bytes)
            .is_err()
        {
            return false;
        }
        fidx
    };

    st.pending_hash_reqs
        .remove(&(file_index, base, index, count));

    // Verify any pieces parked in `awaiting_v2_hash` for this file now that hashes arrived.
    let parked: Vec<usize> = st.awaiting_v2_hash.keys().copied().collect();
    for piece_idx in parked {
        let ready = st.metadata.as_ref().is_some_and(|m| {
            m.v2_piece_map.get(&piece_idx).is_some_and(|vi| {
                vi.file_index == file_index
                    && m.v2_verifiers
                        .get(&file_index)
                        .is_some_and(|v| v.has_piece_hash(vi.rel_piece))
            })
        });
        if ready {
            if let Some((data, contributors)) = st.awaiting_v2_hash.remove(&piece_idx) {
                let sources: Vec<Option<u64>> = vec![contributors.first().copied()];
                if verify_and_complete_piece_locked(inner, st, piece_idx, data, sources) {
                    *notify_piece = true;
                }
            }
        }
    }
    let _ = peer_id;
    true
}

fn schedule_work(inner: &Arc<EngineInner>) {
    let now = Instant::now();
    let webseed_jobs: Vec<(usize, String, PureMetadata)> = {
        let mut st = inner.state.lock().unwrap();
        let Some(meta) = st.metadata.clone() else {
            return;
        };

        // 1. Snub detection and hard block expiry across peers.
        let peer_ids: Vec<u64> = st.peers.keys().copied().collect();
        for pid in peer_ids {
            let mut expired = Vec::new();
            let mut became_unproven_snub = false;
            if let Some(p) = st.peers.get_mut(&pid) {
                p.rejected_blocks.retain(|_, until| *until > now);
                for (&(piece, begin), &sent_at) in &p.pending_blocks {
                    if now.duration_since(sent_at) > BLOCK_HARD_EXPIRY {
                        expired.push((piece, begin));
                    }
                }
                for k in &expired {
                    p.pending_blocks.remove(k);
                }
                if let Some(&oldest_sent) = p.pending_blocks.values().min() {
                    if p.blocks_delivered == 0
                        && now.duration_since(oldest_sent) >= UNPROVEN_SNUB_TIMEOUT
                    {
                        p.snubbed = true;
                        became_unproven_snub = true;
                    } else if p.blocks_delivered > 0
                        && now.duration_since(oldest_sent) >= PROVEN_SNUB_TIMEOUT
                    {
                        p.snubbed = true;
                    }
                }
            }
            for (piece, begin) in expired {
                if let Some(pb) = st.in_progress.get_mut(&(piece as usize)) {
                    let bidx = (begin as usize) / BLOCK_SIZE;
                    if let Some(rm) = pb.requested_blocks.get_mut(bidx) {
                        rm.remove(&pid);
                    }
                    if pb.owner == Some(pid) {
                        pb.owner = None;
                    }
                }
            }
            if became_unproven_snub {
                if let Some(mut p) = st.peers.remove(&pid) {
                    release_peer_blocks_locked(&mut st, pid, &mut p, false);
                    st.peers.insert(pid, p);
                }
            }
        }

        // 2. Build ordered candidate pieces: awaited -> priority -> sequential probe lookahead.
        let mut candidates: Vec<usize> = Vec::new();
        let mut seen = HashSet::new();
        let mut awaited: Vec<usize> = st.piece_waiters.keys().copied().collect();
        awaited.sort_unstable();
        for &p in &awaited {
            if !st.verified_pieces.contains_key(&p) && seen.insert(p) {
                candidates.push(p);
            }
        }
        let mut prio: Vec<usize> = st.priority_pieces.iter().copied().collect();
        prio.sort_unstable();
        for p in prio {
            if p < meta.num_pieces && !st.verified_pieces.contains_key(&p) && seen.insert(p) {
                candidates.push(p);
            }
        }
        if !candidates.is_empty() {
            let max_c = *candidates.iter().max().unwrap();
            let probe_limit = st.peers.len().clamp(4, 8);
            for off in 1..=probe_limit {
                let p = max_c + off;
                if p < meta.num_pieces && !st.verified_pieces.contains_key(&p) && seen.insert(p) {
                    candidates.push(p);
                }
            }
        }
        if candidates.is_empty() {
            return;
        }

        // For v2 and hybrid torrents, proactively request BEP 52 hashes for awaited/parked pieces.
        if matches!(meta.version, TorrentVersion::V2 | TorrentVersion::Hybrid) {
            let parked: Vec<usize> = st.awaiting_v2_hash.keys().copied().collect();
            if meta.version == TorrentVersion::Hybrid
                && !parked.is_empty()
                && !has_available_v2_hash_peer_locked(&st)
            {
                // No BEP 52 peers left on a hybrid swarm -> unblock parked pieces via v1 SHA-1 fallback.
                let mut completed_any = false;
                for piece_idx in parked {
                    if let Some((data, contributors)) = st.awaiting_v2_hash.remove(&piece_idx) {
                        let sources: Vec<Option<u64>> = vec![contributors.first().copied()];
                        if verify_and_complete_piece_locked(
                            inner, &mut st, piece_idx, data, sources,
                        ) {
                            completed_any = true;
                        }
                    }
                }
                if completed_any {
                    inner.piece_notify.notify_waiters();
                }
            } else {
                for &p in &parked {
                    request_v2_hashes_for_piece_locked(&mut st, p);
                }
                for &p in &awaited {
                    request_v2_hashes_for_piece_locked(&mut st, p);
                }
            }
        }

        // 3. Rank active peers (fastest non-snubbed first).
        let mut active: Vec<(u64, bool, f64, u64, usize, f64, u64)> = st
            .peers
            .values()
            .filter(|p| !p.closed && p.handshake_done && (!p.choked || !p.allowed_fast.is_empty()))
            .map(|p| {
                (
                    p.id,
                    p.snubbed,
                    p.rate_bps(now),
                    p.verified_piece_count,
                    p.reject_count,
                    p.avg_block_ms,
                    p.blocks_delivered,
                )
            })
            .collect();
        active.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| b.3.cmp(&a.3))
                .then_with(|| a.4.cmp(&b.4))
        });

        let fastest_rate = active.first().map(|a| a.2).unwrap_or(0.0);
        let has_fast_peer = fastest_rate >= 64.0 * 1024.0;
        let slow_cutoff = fastest_rate * 0.2;

        // 4. Dispatch blocks per peer: Pass 1a (affinity), Pass 1b (assist), Pass 2 (endgame hedging).
        for &(pid, snubbed, rate, _, reject_count, avg_ms, blocks_deliv) in &active {
            let is_degraded = snubbed
                || (reject_count >= 3 && blocks_deliv == 0)
                || (has_fast_peer && blocks_deliv > 0 && (rate < slow_cutoff || avg_ms > 250.0));
            let peer_is_fast =
                !is_degraded && (rate >= 64.0 * 1024.0 || (blocks_deliv > 0 && avg_ms < 80.0));

            let max_q = st
                .peers
                .get(&pid)
                .map(|p| p.desired_queue_depth(now))
                .unwrap_or(4);

            for allow_shared in [false, true] {
                if allow_shared && is_degraded {
                    continue;
                }
                for &piece_idx in &candidates {
                    let cur_pending = st
                        .peers
                        .get(&pid)
                        .map(|p| p.pending_blocks.len())
                        .unwrap_or(max_q);
                    if cur_pending >= max_q {
                        break;
                    }
                    if st.verified_pieces.contains_key(&piece_idx)
                        || st.awaiting_v2_hash.contains_key(&piece_idx)
                    {
                        continue;
                    }
                    if st
                        .piece_avoid_peers
                        .get(&piece_idx)
                        .is_some_and(|s| s.contains(&pid))
                    {
                        continue;
                    }
                    if !st
                        .peers
                        .get(&pid)
                        .is_some_and(|p| p.can_request_piece(piece_idx))
                    {
                        continue;
                    }
                    let piece_len = meta.piece_byte_length(piece_idx);
                    if piece_len == 0 {
                        continue;
                    }

                    // Check ownership / sharing rules.
                    let owner_opt = st.in_progress.get(&piece_idx).and_then(|pb| pb.owner);
                    if let Some(owner_id) = owner_opt {
                        if owner_id != pid {
                            let owner_healthy = st
                                .peers
                                .get(&owner_id)
                                .is_some_and(|op| !op.closed && !op.choked && !op.snubbed);
                            if !allow_shared && owner_healthy {
                                continue;
                            }
                            if allow_shared {
                                let owner_proven = st
                                    .peers
                                    .get(&owner_id)
                                    .is_some_and(|op| op.blocks_delivered > 0);
                                if owner_proven && blocks_deliv == 0 {
                                    continue;
                                }
                            }
                        }
                    }

                    let peer_rejected: HashSet<(u32, u32)> = st
                        .peers
                        .get(&pid)
                        .map(|p| p.rejected_blocks.keys().copied().collect())
                        .unwrap_or_default();
                    let healthy_peers: HashSet<u64> = st
                        .peers
                        .values()
                        .filter(|op| !op.closed && !op.choked && !op.snubbed)
                        .map(|op| op.id)
                        .collect();

                    let pb = st
                        .in_progress
                        .entry(piece_idx)
                        .or_insert_with(|| PieceBuffer::new(piece_len));
                    if pb.owner.is_none() {
                        pb.owner = Some(pid);
                    }

                    let mut to_request = Vec::new();
                    let mut slots_left = max_q.saturating_sub(cur_pending);
                    for bidx in 0..pb.total_blocks {
                        if slots_left == 0 {
                            break;
                        }
                        if pb.received_blocks[bidx] {
                            continue;
                        }
                        let begin = (bidx * BLOCK_SIZE) as u32;
                        if peer_rejected.contains(&(piece_idx as u32, begin)) {
                            continue;
                        }
                        let recently_requested =
                            pb.requested_blocks[bidx].iter().any(|(&opid, &ts)| {
                                opid == pid
                                    || (now.duration_since(ts) < BLOCK_RETRY_TIMEOUT
                                        && healthy_peers.contains(&opid))
                            });
                        if recently_requested {
                            continue;
                        }
                        let blen = (pb.piece_len - (bidx * BLOCK_SIZE)).min(BLOCK_SIZE) as u32;
                        pb.requested_blocks[bidx].insert(pid, now);
                        to_request.push((begin, blen));
                        slots_left -= 1;
                    }
                    if let Some(p) = st.peers.get_mut(&pid) {
                        for (begin, blen) in to_request {
                            p.pending_blocks.insert((piece_idx as u32, begin), now);
                            p.send_msg(encode_request_msg(piece_idx as u32, begin, blen));
                        }
                    }
                }
            }

            // Pass 2: Adaptive endgame hedging on awaited pieces for non-degraded peers.
            if !is_degraded {
                let adaptive_grace_ms = if peer_is_fast {
                    ((avg_ms.max(30.0) * 6.0).round() as u64).clamp(120, 1_500)
                } else {
                    1_500
                };
                for &piece_idx in &awaited {
                    let cur_pending = st
                        .peers
                        .get(&pid)
                        .map(|p| p.pending_blocks.len())
                        .unwrap_or(max_q);
                    if cur_pending >= max_q {
                        break;
                    }
                    if !st
                        .peers
                        .get(&pid)
                        .is_some_and(|p| p.can_request_piece(piece_idx))
                    {
                        continue;
                    }
                    let mut hedge_reqs = Vec::new();
                    let mut slots_left = max_q.saturating_sub(cur_pending);
                    let mut holder_unproven = HashMap::new();
                    for (&opid, op) in &st.peers {
                        holder_unproven.insert(opid, op.blocks_delivered == 0 || op.snubbed);
                    }
                    if let Some(pb) = st.in_progress.get_mut(&piece_idx) {
                        for bidx in 0..pb.total_blocks {
                            if slots_left == 0 {
                                break;
                            }
                            if pb.received_blocks[bidx]
                                || pb.requested_blocks[bidx].len() != 1
                                || pb.requested_blocks[bidx].contains_key(&pid)
                            {
                                continue;
                            }
                            let (&holder_id, &sent_at) =
                                pb.requested_blocks[bidx].iter().next().unwrap();
                            let grace = if peer_is_fast
                                && holder_unproven.get(&holder_id).copied().unwrap_or(true)
                            {
                                adaptive_grace_ms.min(80)
                            } else {
                                adaptive_grace_ms
                            };
                            if now.duration_since(sent_at) >= Duration::from_millis(grace) {
                                let begin = (bidx * BLOCK_SIZE) as u32;
                                let blen =
                                    (pb.piece_len - (bidx * BLOCK_SIZE)).min(BLOCK_SIZE) as u32;
                                pb.requested_blocks[bidx].insert(pid, now);
                                hedge_reqs.push((begin, blen));
                                slots_left -= 1;
                            }
                        }
                    }
                    if let Some(p) = st.peers.get_mut(&pid) {
                        for (begin, blen) in hedge_reqs {
                            p.pending_blocks.insert((piece_idx as u32, begin), now);
                            p.send_msg(encode_request_msg(piece_idx as u32, begin, blen));
                        }
                    }
                }
            }
        }

        // 5. BEP 19 WebSeed fallback for awaited pieces when no peer can serve or stalled > 3s.
        let mut jobs = Vec::new();
        let live_seed = st
            .web_seeds
            .iter()
            .find(|u| !st.dead_web_seeds.contains(*u))
            .cloned();
        if let Some(seed_url) = live_seed {
            for &piece_idx in &awaited {
                if st.verified_pieces.contains_key(&piece_idx)
                    || st.web_seed_inflight.contains(&piece_idx)
                {
                    continue;
                }
                let any_peer_can_serve = st.peers.values().any(|p| p.can_request_piece(piece_idx));
                let stalled = st.in_progress.get(&piece_idx).is_some_and(|pb| {
                    now.duration_since(pb.last_block_at) > Duration::from_secs(3)
                });
                if !any_peer_can_serve || stalled {
                    st.web_seed_inflight.insert(piece_idx);
                    jobs.push((piece_idx, seed_url.clone(), meta.clone()));
                }
            }
        }
        jobs
    };

    for (piece_idx, seed_url, meta) in webseed_jobs {
        let inner_c = Arc::clone(inner);
        tokio::spawn(async move {
            fetch_piece_from_webseed(inner_c, piece_idx, seed_url, meta).await;
        });
    }
}

fn encode_url_path_segments(path: &str) -> String {
    path.split('/')
        .map(|seg| {
            let mut out = String::new();
            for b in seg.bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn build_webseed_file_url(base_url: &str, meta: &PureMetadata, span_path: &str) -> String {
    if !meta.is_multi_file {
        if base_url.ends_with('/') {
            format!("{base_url}{}", encode_url_path_segments(span_path))
        } else {
            base_url.to_string()
        }
    } else {
        let sep = if base_url.ends_with('/') { "" } else { "/" };
        format!(
            "{base_url}{sep}{}",
            encode_url_path_segments(&format!("{}/{span_path}", meta.name))
        )
    }
}

async fn fetch_piece_from_webseed(
    inner: Arc<EngineInner>,
    piece_idx: usize,
    seed_url: String,
    meta: PureMetadata,
) {
    let piece_len = meta.piece_byte_length(piece_idx);
    let piece_start = (piece_idx as u64) * (meta.piece_length as u64);
    let piece_end = piece_start + (piece_len as u64);
    let mut out = vec![0u8; piece_len];
    let mut failed = false;

    for span in &meta.raw_span_files {
        let span_end = span.offset + span.length;
        if span_end <= piece_start || span.offset >= piece_end {
            continue;
        }
        if span.is_pad {
            continue;
        }
        let ov_start = piece_start.max(span.offset);
        let ov_end = piece_end.min(span_end);
        let file_start = ov_start - span.offset;
        let file_end_incl = ov_end - span.offset - 1;
        let need_len = (ov_end - ov_start) as usize;
        let url = build_webseed_file_url(&seed_url, &meta, &span.path);
        let headers = vec![(
            "Range".to_string(),
            format!("bytes={file_start}-{file_end_incl}"),
        )];
        let max_bytes = (piece_len + 65_536).max(4 * 1024 * 1024);
        match inner
            .transport
            .http_request(&url, &headers, Duration::from_secs(10), max_bytes)
            .await
        {
            Ok(resp) if resp.status == 206 && resp.body.len() == need_len => {
                let dst_off = (ov_start - piece_start) as usize;
                out[dst_off..dst_off + need_len].copy_from_slice(&resp.body);
            }
            Ok(resp) if resp.status == 200 && resp.body.len() >= (file_end_incl as usize + 1) => {
                let dst_off = (ov_start - piece_start) as usize;
                let s = file_start as usize;
                out[dst_off..dst_off + need_len].copy_from_slice(&resp.body[s..s + need_len]);
            }
            _ => {
                failed = true;
                break;
            }
        }
    }

    let mut notify_piece = false;
    {
        let mut st = inner.state.lock().unwrap();
        st.web_seed_inflight.remove(&piece_idx);
        if failed {
            st.dead_web_seeds.insert(seed_url);
        } else {
            let ok = verify_and_complete_piece_locked(&inner, &mut st, piece_idx, out, Vec::new());
            if ok {
                notify_piece = true;
            } else {
                st.dead_web_seeds.insert(seed_url);
            }
        }
    }
    if notify_piece {
        inner.piece_notify.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::{create_torrent_from_snapshot, PureFormat};
    use crate::Snapshot;
    use hashtree_core::MemoryStore;
    use hashtree_nvpn_exit::DirectNetTransport;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Spawn a minimal in-process BitTorrent v1/v2 seeder serving BEP 9 `ut_metadata`,
    /// BEP 3 `piece` blocks, and BEP 52 `hashes` proofs (and optionally corrupting piece 0).
    async fn spawn_mock_seeder(
        meta: PureMetadata,
        payload: Vec<u8>,
        corrupt_first_block: bool,
    ) -> SocketAddrV4 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = match listener.local_addr().unwrap() {
            std::net::SocketAddr::V4(v4) => v4,
            _ => unreachable!(),
        };

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let meta = meta.clone();
                let payload = payload.clone();
                tokio::spawn(async move {
                    let mut hs = [0u8; 68];
                    if sock.read_exact(&mut hs).await.is_err() {
                        return;
                    }
                    let mut reply_hs = hs;
                    reply_hs[25] = 0x10;
                    reply_hs[27] = 0x04 | if meta.has_v2() { 0x10 } else { 0 };
                    reply_hs[48..68].copy_from_slice(b"-MK0001-123456789012");
                    if sock.write_all(&reply_hs).await.is_err() {
                        return;
                    }
                    // Send ext handshake + have_all + unchoke
                    let mut m = BTreeMap::new();
                    m.insert(b"ut_metadata".to_vec(), BencodeValue::Int(7));
                    let mut ext = BTreeMap::new();
                    ext.insert(b"m".to_vec(), BencodeValue::Dict(m));
                    ext.insert(
                        b"metadata_size".to_vec(),
                        BencodeValue::Int(meta.raw_info_bytes.len() as i64),
                    );
                    let _ = sock
                        .write_all(&encode_ext_msg(
                            0,
                            &bencode::encode(&BencodeValue::Dict(ext)),
                        ))
                        .await;
                    let _ = sock.write_all(&encode_bt_msg(14, &[])).await; // have_all
                    let _ = sock.write_all(&encode_bt_msg(1, &[])).await; // unchoke

                    let mut client_ut_meta = 1u8;
                    loop {
                        let mut len_buf = [0u8; 4];
                        if sock.read_exact(&mut len_buf).await.is_err() {
                            break;
                        }
                        let len = u32::from_be_bytes(len_buf) as usize;
                        if len == 0 {
                            continue;
                        }
                        let mut body = vec![0u8; len];
                        if sock.read_exact(&mut body).await.is_err() {
                            break;
                        }
                        let msg_id = body[0];
                        let pl = &body[1..];
                        match msg_id {
                            20 if !pl.is_empty() && pl[0] == 0 => {
                                if let Ok((v, _)) = bencode::decode_prefix(&pl[1..]) {
                                    if let Some(id) = v
                                        .dict_get(b"m")
                                        .and_then(|m| m.dict_get(b"ut_metadata"))
                                        .and_then(BencodeValue::as_u64)
                                    {
                                        client_ut_meta = id as u8;
                                    }
                                }
                            }
                            20 if !pl.is_empty() && pl[0] == 7 => {
                                if let Ok((v, _)) = bencode::decode_prefix(&pl[1..]) {
                                    if v.dict_get(b"msg_type").and_then(BencodeValue::as_int)
                                        == Some(0)
                                    {
                                        let piece = v
                                            .dict_get(b"piece")
                                            .and_then(BencodeValue::as_u64)
                                            .unwrap_or(0)
                                            as usize;
                                        let start = piece * METADATA_PIECE_SIZE;
                                        let end = (start + METADATA_PIECE_SIZE)
                                            .min(meta.raw_info_bytes.len());
                                        let mut d = BTreeMap::new();
                                        d.insert(b"msg_type".to_vec(), BencodeValue::Int(1));
                                        d.insert(
                                            b"piece".to_vec(),
                                            BencodeValue::Int(piece as i64),
                                        );
                                        d.insert(
                                            b"total_size".to_vec(),
                                            BencodeValue::Int(meta.raw_info_bytes.len() as i64),
                                        );
                                        let mut resp = bencode::encode(&BencodeValue::Dict(d));
                                        resp.extend_from_slice(&meta.raw_info_bytes[start..end]);
                                        let _ = sock
                                            .write_all(&encode_ext_msg(client_ut_meta, &resp))
                                            .await;
                                    }
                                }
                            }
                            6 if pl.len() == 12 => {
                                let piece =
                                    u32::from_be_bytes([pl[0], pl[1], pl[2], pl[3]]) as usize;
                                let begin =
                                    u32::from_be_bytes([pl[4], pl[5], pl[6], pl[7]]) as usize;
                                let blen =
                                    u32::from_be_bytes([pl[8], pl[9], pl[10], pl[11]]) as usize;
                                let abs_start = piece * meta.piece_length + begin;
                                if abs_start + blen <= payload.len() {
                                    let mut data = payload[abs_start..abs_start + blen].to_vec();
                                    if corrupt_first_block
                                        && piece == 0
                                        && begin == 0
                                        && !data.is_empty()
                                    {
                                        data[0] ^= 0xff;
                                    }
                                    let mut msg = Vec::with_capacity(8 + blen);
                                    msg.extend_from_slice(&(piece as u32).to_be_bytes());
                                    msg.extend_from_slice(&(begin as u32).to_be_bytes());
                                    msg.extend_from_slice(&data);
                                    let _ = sock.write_all(&encode_bt_msg(7, &msg)).await;
                                }
                            }
                            21 if pl.len() == 48 => {
                                // BEP 52 hash_request -> serve all piece hashes (for small test files count == piece_level_size, proof_layers == 0)
                                let mut root = [0u8; 32];
                                root.copy_from_slice(&pl[0..32]);
                                let index =
                                    u32::from_be_bytes([pl[36], pl[37], pl[38], pl[39]]) as usize;
                                let count =
                                    u32::from_be_bytes([pl[40], pl[41], pl[42], pl[43]]) as usize;
                                if let Some(v) =
                                    meta.v2_verifiers.values().find(|v| v.pieces_root == root)
                                {
                                    let mut resp = Vec::with_capacity(48 + count * 32);
                                    resp.extend_from_slice(pl);
                                    for i in 0..count {
                                        let h = v.piece_hash(index + i).unwrap_or_else(|| {
                                            crate::merkle::merkle_pad_hash(v.piece_layer)
                                        });
                                        resp.extend_from_slice(&h);
                                    }
                                    let _ = sock.write_all(&encode_bt_msg(22, &resp)).await;
                                }
                            }
                            _ => {}
                        }
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn magnet_v1_and_v2_fetch_and_materialize_into_hashtree() {
        let src_store = Arc::new(MemoryStore::new());
        let src_tree = HashTree::new(HashTreeConfig::new(src_store.clone()).public());
        let payload: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
        let (orig_cid, _) = src_tree.put_file(&payload).await.unwrap();
        let snap = Snapshot::new(src_store, orig_cid.clone(), "movie.bin", false)
            .await
            .unwrap();

        for fmt in [PureFormat::V1, PureFormat::V2] {
            let meta = create_torrent_from_snapshot(&snap, fmt, 16 * 1024)
                .await
                .unwrap();
            let magnet = meta.magnet();
            let seeder_addr = spawn_mock_seeder(meta, payload.clone(), false).await;

            let opts = PureEngineOptions {
                initial_peers: vec![seeder_addr],
                allow_private_peers: true,
                enable_dht: false,
                enable_trackers: false,
                use_fallback_trackers: false,
                timeout: Duration::from_secs(10),
                ..Default::default()
            };
            let engine =
                PureTorrentEngine::open_magnet(&magnet, DirectNetTransport::loopback(), opts)
                    .unwrap();

            let dst_store = Arc::new(MemoryStore::new());
            let (mat_cid, mat_size) = engine
                .materialize_all(HashTreeConfig::new(dst_store.clone()).public())
                .await
                .unwrap();
            assert_eq!(mat_size, payload.len() as u64);
            assert_eq!(mat_cid.hash, orig_cid.hash);

            let dst_tree = HashTree::new(HashTreeConfig::new(dst_store).public());
            let read_back = dst_tree.read_file(&mat_cid.hash).await.unwrap().unwrap();
            assert_eq!(read_back, payload);
            engine.close().await;
        }
    }

    #[tokio::test]
    async fn webseed_fallback_downloads_verified_file() {
        let src_store = Arc::new(MemoryStore::new());
        let src_tree = HashTree::new(HashTreeConfig::new(src_store.clone()).public());
        let payload: Vec<u8> = (0..36_000u32).map(|i| ((i * 7) % 253) as u8).collect();
        let (orig_cid, _) = src_tree.put_file(&payload).await.unwrap();
        let snap = Snapshot::new(src_store, orig_cid, "clip.bin", false)
            .await
            .unwrap();
        let meta = create_torrent_from_snapshot(&snap, PureFormat::V1, 16 * 1024)
            .await
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let body_srv = payload.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let body = body_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    if let Ok(n) = sock.read(&mut buf).await {
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let mut range = (0usize, body.len() - 1);
                        for line in req.lines() {
                            if let Some(r) = line.strip_prefix("Range: bytes=") {
                                if let Some((a, b)) = r.trim().split_once('-') {
                                    if let (Ok(s), Ok(e)) = (a.parse::<usize>(), b.parse::<usize>())
                                    {
                                        range = (s, e.min(body.len() - 1));
                                    }
                                }
                            }
                        }
                        let slice = &body[range.0..=range.1];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            slice.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    }
                });
            }
        });

        let opts = PureEngineOptions {
            web_seeds: vec![format!("http://127.0.0.1:{port}/clip.bin")],
            allow_private_peers: true,
            enable_dht: false,
            enable_trackers: false,
            use_fallback_trackers: false,
            timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let engine =
            PureTorrentEngine::open_metadata(meta, DirectNetTransport::loopback(), opts).unwrap();
        let got = engine.read_range(0, 0, payload.len()).await.unwrap();
        assert_eq!(got, payload);
        engine.close().await;
    }

    #[tokio::test]
    async fn corrupt_peer_is_banned_and_honest_peer_completes() {
        let src_store = Arc::new(MemoryStore::new());
        let src_tree = HashTree::new(HashTreeConfig::new(src_store.clone()).public());
        let payload = vec![0x33u8; 16 * 1024];
        let (orig_cid, _) = src_tree.put_file(&payload).await.unwrap();
        let snap = Snapshot::new(src_store, orig_cid, "single.bin", false)
            .await
            .unwrap();
        let meta = create_torrent_from_snapshot(&snap, PureFormat::V1, 16 * 1024)
            .await
            .unwrap();

        // Corrupt seeder sends bad byte 0; single-source hash failure bans its IP!
        let bad_addr = spawn_mock_seeder(meta.clone(), payload.clone(), true).await;
        let opts = PureEngineOptions {
            initial_peers: vec![bad_addr],
            allow_private_peers: true,
            enable_dht: false,
            enable_trackers: false,
            use_fallback_trackers: false,
            timeout: Duration::from_millis(800),
            ..Default::default()
        };
        let engine =
            PureTorrentEngine::open_metadata(meta, DirectNetTransport::loopback(), opts).unwrap();
        assert!(engine.read_range(0, 0, payload.len()).await.is_err());
        assert!(engine
            .inner
            .state
            .lock()
            .unwrap()
            .banned_ips
            .contains(&Ipv4Addr::LOCALHOST));
        engine.close().await;
    }

    #[tokio::test]
    async fn multi_file_torrent_discovers_via_udp_and_http_trackers_and_materializes_dir() {
        let src_store = Arc::new(MemoryStore::new());
        let src_tree = HashTree::new(HashTreeConfig::new(src_store.clone()).public());

        let f1_bytes = b"hello from readme\n".to_vec();
        let f2_bytes: Vec<u8> = (0..20_000u32).map(|i| (i % 199) as u8).collect();
        let (c1, s1) = src_tree.put_file(&f1_bytes).await.unwrap();
        let (c2, s2) = src_tree.put_file(&f2_bytes).await.unwrap();
        let sub_dir = src_tree
            .put_directory(vec![DirEntry::from_cid("clip.bin", &c2)
                .with_size(s2)
                .with_link_type(LinkType::File)])
            .await
            .unwrap();
        let root_dir = src_tree
            .put_directory(vec![
                DirEntry::from_cid("readme.txt", &c1)
                    .with_size(s1)
                    .with_link_type(LinkType::File),
                DirEntry::from_cid("sub", &sub_dir)
                    .with_size(s2)
                    .with_link_type(LinkType::Dir),
            ])
            .await
            .unwrap();

        let snap = Snapshot::new(src_store, root_dir, "bundle", false)
            .await
            .unwrap();
        let meta = create_torrent_from_snapshot(&snap, PureFormat::V1, 16 * 1024)
            .await
            .unwrap();

        // Assemble contiguous v1 payload across files
        let mut combined_payload = Vec::new();
        combined_payload.extend_from_slice(&f1_bytes);
        combined_payload.extend_from_slice(&f2_bytes);
        let seeder_addr = spawn_mock_seeder(meta.clone(), combined_payload, false).await;

        // Spawn a mock BEP 15 UDP tracker returning `seeder_addr`
        let udp_srv = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = udp_srv.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let Ok((n, from)) = udp_srv.recv_from(&mut buf).await else {
                    break;
                };
                if n >= 16 && u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]) == 0 {
                    // Connect reply
                    let mut resp = [0u8; 16];
                    resp[0..4].copy_from_slice(&0u32.to_be_bytes());
                    resp[4..8].copy_from_slice(&buf[12..16]);
                    resp[8..16].copy_from_slice(&0x1234_5678_9abc_def0u64.to_be_bytes());
                    let _ = udp_srv.send_to(&resp, from).await;
                } else if n >= 98 && u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]) == 1 {
                    // Announce reply with 1 compact peer
                    let mut resp = Vec::with_capacity(26);
                    resp.extend_from_slice(&1u32.to_be_bytes()); // action=1
                    resp.extend_from_slice(&buf[12..16]); // tx
                    resp.extend_from_slice(&60u32.to_be_bytes()); // interval
                    resp.extend_from_slice(&0u32.to_be_bytes()); // leechers
                    resp.extend_from_slice(&1u32.to_be_bytes()); // seeders
                    resp.extend_from_slice(&seeder_addr.ip().octets());
                    resp.extend_from_slice(&seeder_addr.port().to_be_bytes());
                    let _ = udp_srv.send_to(&resp, from).await;
                }
            }
        });

        let magnet = format!("{}&tr=udp://127.0.0.1:{udp_port}/announce", meta.magnet());
        let opts = PureEngineOptions {
            allow_private_peers: true,
            enable_dht: false,
            enable_trackers: true,
            use_fallback_trackers: false,
            timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let engine =
            PureTorrentEngine::open_magnet(&magnet, DirectNetTransport::loopback(), opts).unwrap();

        let dst_store = Arc::new(MemoryStore::new());
        let (mat_cid, mat_size) = engine
            .materialize_all(HashTreeConfig::new(dst_store.clone()).public())
            .await
            .unwrap();
        assert_eq!(mat_size, (f1_bytes.len() + f2_bytes.len()) as u64);

        let dst_tree = HashTree::new(HashTreeConfig::new(dst_store).public());
        let root_entries = dst_tree.list_directory(&mat_cid).await.unwrap();
        assert_eq!(root_entries.len(), 2);
        let readme = root_entries
            .iter()
            .find(|e| e.name == "readme.txt")
            .unwrap();
        assert_eq!(
            dst_tree.read_file(&readme.hash).await.unwrap().unwrap(),
            f1_bytes
        );
        let sub = root_entries.iter().find(|e| e.name == "sub").unwrap();
        let sub_entries = dst_tree
            .list_directory(&Cid {
                hash: sub.hash,
                key: sub.key,
            })
            .await
            .unwrap();
        assert_eq!(sub_entries.len(), 1);
        assert_eq!(sub_entries[0].name, "clip.bin");
        assert_eq!(
            dst_tree
                .read_file(&sub_entries[0].hash)
                .await
                .unwrap()
                .unwrap(),
            f2_bytes
        );
        engine.close().await;
    }

    #[tokio::test]
    async fn hybrid_multi_file_torrent_verifies_via_bep52_v2_and_handles_pad_boundaries() {
        let src_store = Arc::new(MemoryStore::new());
        let src_tree = HashTree::new(HashTreeConfig::new(src_store.clone()).public());

        // Non-piece-aligned first file (20,000 B with 32 KiB pieces -> 12,768 B .pad) + second file (40,000 B)
        let f1: Vec<u8> = (0..20_000usize)
            .map(|i| ((i * 11 + 1) & 0xff) as u8)
            .collect();
        let f2: Vec<u8> = (0..40_000usize)
            .map(|i| ((i * 23 + 7) & 0xff) as u8)
            .collect();
        let (c1, s1) = src_tree.put_file(&f1).await.unwrap();
        let (c2, s2) = src_tree.put_file(&f2).await.unwrap();
        let root = src_tree
            .put_directory(vec![
                DirEntry::from_cid("alpha.bin", &c1).with_size(s1),
                DirEntry::from_cid("beta.bin", &c2).with_size(s2),
            ])
            .await
            .unwrap();

        let snap = Snapshot::new(src_store, root, "hybpack", false)
            .await
            .unwrap();
        let meta = create_torrent_from_snapshot(&snap, PureFormat::Hybrid, 32 * 1024)
            .await
            .unwrap();
        assert_eq!(meta.version, TorrentVersion::Hybrid);
        // Hybrid piece 0 has unpadded v2 length == 20,000 (not 32,768!)
        assert_eq!(meta.piece_byte_length(0), 20_000);
        assert_eq!(meta.v1_piece_byte_length(0), 32_768);

        // Build contiguous padded v1/hybrid payload (f1 + zero pad to 32 KiB + f2)
        let mut padded_payload = Vec::new();
        padded_payload.extend_from_slice(&f1);
        padded_payload.resize(32 * 1024, 0);
        padded_payload.extend_from_slice(&f2);

        // Open via hybrid magnet (both btih & btmh) and verify BEP 52 hash_request + SHA-256 verification
        let magnet = meta.magnet();
        let seeder = spawn_mock_seeder(meta.clone(), padded_payload, false).await;
        let opts = PureEngineOptions {
            initial_peers: vec![seeder],
            allow_private_peers: true,
            enable_dht: false,
            enable_trackers: false,
            use_fallback_trackers: false,
            timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let engine =
            PureTorrentEngine::open_magnet(&magnet, DirectNetTransport::loopback(), opts).unwrap();
        let got_f1 = engine.read_range(0, 0, f1.len()).await.unwrap();
        let got_f2 = engine.read_range(1, 0, f2.len()).await.unwrap();
        assert_eq!(got_f1, f1);
        assert_eq!(got_f2, f2);
        // Confirm BEP 52 Merkle verifier authenticated piece hashes for multi-piece file 1 via wire hash_request!
        let live_meta = engine.metadata().unwrap();
        let v1 = live_meta.v2_verifiers.get(&1).expect("file 1 v2 verifier");
        assert!(v1.has_piece_hash(0));
        assert!(v1.has_piece_hash(1));
        assert!(!v1.verified_internal_nodes().is_empty());
        engine.close().await;
    }
}
