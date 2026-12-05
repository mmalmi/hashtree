//! Configuration, channel state, and bounded v2 block cache for paid BitTorrent downloads.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::Instant;

use hashtree_paid_retrieval::{ClientPolicy, PaidBuyer, PaidRouteStats, RetrievalWallet};
use tokio::sync::oneshot;

use crate::{
    ffi::PaidBridge,
    paid::{
        channel::{ClientHandshake, ProtectedChannel, SellerPublicKey},
        protocol::{InnerReply, InnerRequest},
    },
    Error, Result,
};

/// Configuration for opt-in paid BitTorrent downloads.
#[derive(Clone)]
pub struct PaidClientConfig {
    pub wallet: Arc<dyn RetrievalWallet>,
    pub policy: ClientPolicy,
    /// Optional pinned seller X25519 public key. When set, the client refuses
    /// to complete `ht_pay` handshakes or send bearer credentials to any other seller.
    pub expected_seller: Option<SellerPublicKey>,
    /// Optional private directory storing per-seller `FileAccountStore` files.
    pub account_dir: Option<PathBuf>,
    /// On hybrid torrents, purchase verified 16 KiB v2 leaves instead of whole v1 pieces.
    /// Pure v2 torrents always use verified leaves; pure v1 torrents always use whole pieces.
    pub prefer_v2_blocks: bool,
}

impl PaidClientConfig {
    pub fn new(wallet: Arc<dyn RetrievalWallet>, policy: ClientPolicy) -> Self {
        Self {
            wallet,
            policy,
            expected_seller: None,
            account_dir: None,
            prefer_v2_blocks: false,
        }
    }

    pub fn with_expected_seller(mut self, seller: SellerPublicKey) -> Self {
        self.expected_seller = Some(seller);
        self
    }

    pub fn with_account_dir(mut self, dir: PathBuf) -> Self {
        self.account_dir = Some(dir);
        self
    }

    pub fn with_prefer_v2_blocks(mut self, prefer: bool) -> Self {
        self.prefer_v2_blocks = prefer;
        self
    }
}

/// Public accounting summary for one paid BitTorrent seller.
/// Never exposes bearer account ids or Cashu tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaidPeerStats {
    pub seller_key: SellerPublicKey,
    pub stats: PaidRouteStats,
    pub balance_msat: i64,
    pub credited_msat: u64,
    pub charged_msat: u64,
    pub loss_msat: u64,
    pub blocked: Option<String>,
    pub unresolved_count: usize,
}

pub(super) struct ActiveChannel {
    pub(super) conn_id: u64,
    pub(super) seller_pk: SellerPublicKey,
    cipher: Mutex<ProtectedChannel>,
    next_req_id: AtomicU64,
    pending_reqs: Mutex<HashMap<u64, oneshot::Sender<Result<InnerReply>>>>,
    closed: AtomicBool,
    bridge: Arc<PaidBridge>,
}

impl ActiveChannel {
    pub(super) fn new(
        conn_id: u64,
        seller_pk: SellerPublicKey,
        channel: ProtectedChannel,
        bridge: Arc<PaidBridge>,
    ) -> Arc<Self> {
        Arc::new(Self {
            conn_id,
            seller_pk,
            cipher: Mutex::new(channel),
            next_req_id: AtomicU64::new(1),
            pending_reqs: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            bridge,
        })
    }

    pub(super) fn next_id(&self) -> u64 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(super) fn close_with_error(&self, reason: &str) {
        self.closed.store(true, Ordering::Release);
        let pending: Vec<_> = self.pending_reqs.lock().unwrap().drain().collect();
        for (_, tx) in pending {
            let _ = tx.send(Err(Error::Engine(reason.into())));
        }
    }

    pub(super) fn deliver_frame(&self, frame: &[u8]) -> Result<()> {
        let plaintext = self.cipher.lock().unwrap().open(frame)?;
        let reply = InnerReply::decode(&plaintext)?;
        if let Some(tx) = self.pending_reqs.lock().unwrap().remove(&reply.id()) {
            let _ = tx.send(Ok(reply));
        }
        Ok(())
    }

    pub(super) async fn call(&self, req: InnerRequest, deadline: Instant) -> Result<InnerReply> {
        if self.is_closed() {
            return Err(Error::Engine("paid peer channel closed".into()));
        }
        let id = req.id();
        let (tx, rx) = oneshot::channel();
        self.pending_reqs.lock().unwrap().insert(id, tx);

        struct Cleanup<'a> {
            channel: &'a ActiveChannel,
            id: u64,
        }
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                self.channel.pending_reqs.lock().unwrap().remove(&self.id);
            }
        }
        let _cleanup = Cleanup { channel: self, id };

        let encoded = req.encode();
        {
            // Keep sealing and posting to the single-threaded io_context atomic
            // so frames always arrive in strictly increasing sequence order.
            let mut cipher = self.cipher.lock().unwrap();
            let sealed = cipher.seal(&encoded)?;
            self.bridge.send_ext(self.conn_id, &sealed)?;
        }

        match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(Error::Engine("paid peer channel closed".into())),
            Err(_) => Err(Error::Timeout),
        }
    }
}

pub(super) struct BuyerPeer {
    pub(super) remote_ext_id: Option<i32>,
    pub(super) handshake: Option<ClientHandshake>,
    pub(super) channel: Option<Arc<ActiveChannel>>,
    pub(super) handshake_error: Option<String>,
    pub(super) disconnected: bool,
}

impl BuyerPeer {
    pub(super) fn new() -> Self {
        Self {
            remote_ext_id: None,
            handshake: None,
            channel: None,
            handshake_error: None,
            disconnected: false,
        }
    }
}

pub(super) struct SellerEntry {
    pub(super) buyer: PaidBuyer,
    pub(super) channels: Vec<Arc<ActiveChannel>>,
}

pub(super) struct PeerChoice {
    pub(super) free_with_piece: bool,
    pub(super) handshaking: bool,
    pub(super) paid_channels: Vec<Arc<ActiveChannel>>,
    pub(super) last_handshake_error: Option<String>,
    pub(super) any_live_peer: bool,
}

pub(super) struct V2BlockCache {
    blocks: BTreeMap<(usize, usize), (u64, Vec<u8>)>,
    pub(super) total_bytes: usize,
    limit_bytes: usize,
    clock: u64,
}

impl V2BlockCache {
    pub(super) fn new(limit_bytes: usize) -> Self {
        Self {
            blocks: BTreeMap::new(),
            total_bytes: 0,
            limit_bytes,
            clock: 0,
        }
    }

    pub(super) fn get(&mut self, piece: usize, offset: usize) -> Option<Vec<u8>> {
        let entry = self.blocks.get_mut(&(piece, offset))?;
        self.clock += 1;
        entry.0 = self.clock;
        Some(entry.1.clone())
    }

    pub(super) fn insert(&mut self, piece: usize, offset: usize, data: Vec<u8>) {
        let size = data.len();
        if size > self.limit_bytes {
            return;
        }
        if let Some((_, old)) = self.blocks.remove(&(piece, offset)) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
        while self.total_bytes + size > self.limit_bytes {
            let Some((&oldest_key, _)) = self.blocks.iter().min_by_key(|(_, (age, _))| *age) else {
                break;
            };
            if let Some((_, removed)) = self.blocks.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
            }
        }
        self.clock += 1;
        self.total_bytes += size;
        self.blocks.insert((piece, offset), (self.clock, data));
    }
}
