//! Paid BitTorrent seeder runtime (`ht_pay` gate mode over libtorrent).
//!
//! Runs asynchronously on Tokio, handling per-peer protected channels,
//! `PaidSeller` pricing/redemption with zero grace for strangers, verified
//! v2 Merkle proof generation, and per-piece/per-block native request gating.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use hashtree_paid_retrieval::{ContentHash, ErrorCode, PaidSeller, Reply, Request, Sale};
use tokio::sync::mpsc;

use crate::{
    ffi::{PaidBridge, PaidEvent, RawMetadata},
    paid::{
        channel::{accept_client_hello, ProtectedChannel, SellerIdentity, TorrentBinding},
        merkle::{sha256_bytes, V2MerkleTree, V2_BLOCK_BYTES},
        protocol::{InnerReply, InnerRequest},
    },
    Error, Metadata, Result, Snapshot,
};

const MAX_PEER_QUEUE: usize = 64;
const MAX_V2_TREE_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// Configuration for opt-in paid BitTorrent seeding.
#[derive(Clone)]
pub struct PaidSeedConfig {
    pub seller: PaidSeller,
    /// Static X25519 identity authenticating this seller in the protected `ht_pay` channel.
    pub identity: SellerIdentity,
    /// When `true` (default), legacy peers without `ht_pay` stay choked and cannot
    /// fetch pieces. When `false`, legacy peers download freely without payment messages
    /// while `ht_pay` peers negotiate and pay per piece or block.
    pub paying_only: bool,
}

impl PaidSeedConfig {
    pub fn new(seller: PaidSeller, identity: SellerIdentity) -> Self {
        Self {
            seller,
            identity,
            paying_only: true,
        }
    }

    pub fn with_paying_only(mut self, paying_only: bool) -> Self {
        self.paying_only = paying_only;
        self
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.seller.config().grace_msat != 0 {
            return Err(Error::Invalid(
                "paid BitTorrent seeding requires zero grace for strangers".into(),
            ));
        }
        if self.seller.config().mints.is_empty() {
            return Err(Error::Invalid(
                "paid BitTorrent seeding requires at least one accepted mint".into(),
            ));
        }
        Ok(())
    }
}

struct V2TreeCache {
    trees: HashMap<usize, Arc<V2MerkleTree>>,
    order: VecDeque<usize>,
    total_bytes: usize,
}

impl V2TreeCache {
    fn new() -> Self {
        Self {
            trees: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn get(&self, file_index: usize) -> Option<Arc<V2MerkleTree>> {
        self.trees.get(&file_index).cloned()
    }

    fn insert(&mut self, file_index: usize, tree: Arc<V2MerkleTree>) {
        if self.trees.contains_key(&file_index) {
            return;
        }
        let size = tree.approx_bytes();
        while self.total_bytes + size > MAX_V2_TREE_CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.trees.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes());
            }
        }
        if size <= MAX_V2_TREE_CACHE_BYTES {
            self.total_bytes += size;
            self.trees.insert(file_index, tree);
            self.order.push_back(file_index);
        }
    }
}

struct SellerShared {
    seller: PaidSeller,
    identity: SellerIdentity,
    binding: TorrentBinding,
    raw: Arc<RawMetadata>,
    snapshot: Snapshot,
    /// Maps libtorrent file index (which may skip pad files) to `Snapshot` file index.
    torrent_to_snapshot_file: HashMap<usize, usize>,
    bridge: Arc<PaidBridge>,
    v2_trees: tokio::sync::Mutex<V2TreeCache>,
}

impl SellerShared {
    async fn v2_tree(&self, torrent_file: usize) -> Result<Arc<V2MerkleTree>> {
        {
            let cache = self.v2_trees.lock().await;
            if let Some(tree) = cache.get(torrent_file) {
                return Ok(tree);
            }
        }
        let Some(&snapshot_idx) = self.torrent_to_snapshot_file.get(&torrent_file) else {
            return Err(Error::Invalid("unknown v2 torrent file".into()));
        };
        let expected_root = self
            .raw
            .file_root_v2(torrent_file)
            .ok_or_else(|| Error::Invalid("file has no v2 merkle root".into()))?;
        let file = self
            .snapshot
            .files()
            .get(snapshot_idx)
            .ok_or(Error::Content)?;
        if file.size == 0 {
            return Err(Error::Invalid("empty file has no v2 blocks".into()));
        }
        let num_blocks = file.size.div_ceil(V2_BLOCK_BYTES as u64) as usize;
        let mut leaves = Vec::with_capacity(num_blocks);
        let mut offset = 0u64;
        while offset < file.size {
            let chunk_len = ((file.size - offset).min(2 * 1024 * 1024)) as usize;
            let bytes = self.snapshot.read(snapshot_idx, offset, chunk_len).await?;
            for block in bytes.chunks(V2_BLOCK_BYTES) {
                leaves.push(sha256_bytes(block));
            }
            offset += bytes.len() as u64;
        }
        let tree = V2MerkleTree::from_leaves(leaves)
            .ok_or_else(|| Error::Invalid("empty v2 merkle tree".into()))?;
        if tree.root() != expected_root {
            return Err(Error::Content);
        }
        let tree = Arc::new(tree);
        let mut cache = self.v2_trees.lock().await;
        cache.insert(torrent_file, tree.clone());
        Ok(tree)
    }

    async fn handle_request(&self, conn_id: u64, req: InnerRequest) -> Option<InnerReply> {
        match req {
            InnerRequest::Pay { id, payload } => {
                let reply = match Request::decode(&payload) {
                    Ok(Request::Pay {
                        account: Some(account),
                        payment,
                    }) => self.seller.pay(account, payment).await,
                    _ => Reply::error(ErrorCode::Bad, "expected pay request with account id"),
                };
                Some(InnerReply::Payment {
                    id,
                    payload: reply.encode(),
                })
            }
            InnerRequest::Auth {
                id,
                piece,
                offset,
                len,
                payload,
            } => {
                let (account, hash, max_msat) = match Request::decode(&payload) {
                    Ok(Request::Get {
                        hash,
                        account: Some(account),
                        max_msat,
                        htl: 0,
                        payment: None,
                    }) => (account, hash, max_msat),
                    _ => {
                        return Some(InnerReply::Payment {
                            id,
                            payload: Reply::error(
                                ErrorCode::Bad,
                                "expected gate get request with account id",
                            )
                            .encode(),
                        });
                    }
                };
                let whole_piece = match self.verify_unit(piece, offset, len, hash).await {
                    Ok(whole) => whole,
                    Err(detail) => {
                        return Some(InnerReply::Payment {
                            id,
                            payload: Reply::error(ErrorCode::Bad, detail).encode(),
                        });
                    }
                };
                // Zero grace for strangers: `peer` is unconditionally `None`.
                match self
                    .seller
                    .charge(&account, None, hash, u64::from(len), max_msat)
                {
                    Sale::Charged {
                        charged_msat,
                        balance_msat,
                        duplicate,
                    } => {
                        let Ok(piece_i32) = i32::try_from(piece) else {
                            return Some(InnerReply::Payment {
                                id,
                                payload: Reply::error(ErrorCode::Bad, "invalid piece index")
                                    .encode(),
                            });
                        };
                        let Ok(offset_i32) = i32::try_from(offset) else {
                            return Some(InnerReply::Payment {
                                id,
                                payload: Reply::error(ErrorCode::Bad, "invalid offset").encode(),
                            });
                        };
                        let Ok(len_i32) = i32::try_from(len) else {
                            return Some(InnerReply::Payment {
                                id,
                                payload: Reply::error(ErrorCode::Bad, "invalid length").encode(),
                            });
                        };
                        if self
                            .bridge
                            .authorize(conn_id, piece_i32, offset_i32, len_i32, whole_piece)
                            .is_err()
                        {
                            return None;
                        }
                        Some(InnerReply::Allow {
                            id,
                            piece,
                            offset,
                            len,
                            hash,
                            charged_msat,
                            balance_msat,
                            duplicate,
                        })
                    }
                    Sale::Quote(quote) => Some(InnerReply::Payment {
                        id,
                        payload: Reply::Quote(quote).encode(),
                    }),
                    Sale::Full => Some(InnerReply::Payment {
                        id,
                        payload: Reply::error(ErrorCode::Full, "no room for another account")
                            .encode(),
                    }),
                }
            }
            InnerRequest::V2Proof {
                id,
                piece,
                offset,
                len,
            } => {
                if !self.raw.has_v2() {
                    return Some(InnerReply::Payment {
                        id,
                        payload: Reply::error(ErrorCode::Bad, "torrent has no v2 metadata")
                            .encode(),
                    });
                }
                let Some((file_idx, block_idx, block_len)) =
                    self.raw.v2_block_info(piece as usize, offset as usize)
                else {
                    return Some(InnerReply::Payment {
                        id,
                        payload: Reply::error(ErrorCode::Bad, "invalid v2 block coordinate")
                            .encode(),
                    });
                };
                if block_len != len as usize {
                    return Some(InnerReply::Payment {
                        id,
                        payload: Reply::error(ErrorCode::Bad, "v2 block length mismatch").encode(),
                    });
                }
                match self.v2_tree(file_idx).await {
                    Ok(tree) => match tree.proof(block_idx as usize) {
                        Some((leaf_hash, siblings)) => Some(InnerReply::Proof {
                            id,
                            file_index: file_idx as u32,
                            block_index: block_idx,
                            leaf_hash,
                            siblings,
                        }),
                        None => Some(InnerReply::Payment {
                            id,
                            payload: Reply::error(ErrorCode::Bad, "v2 block index out of range")
                                .encode(),
                        }),
                    },
                    Err(_) => Some(InnerReply::Payment {
                        id,
                        payload: Reply::error(ErrorCode::Retry, "cannot compute v2 proof now")
                            .encode(),
                    }),
                }
            }
        }
    }

    async fn verify_unit(
        &self,
        piece: u32,
        offset: u32,
        len: u32,
        hash: ContentHash,
    ) -> std::result::Result<bool, &'static str> {
        match hash {
            ContentHash::Sha1(expected) => {
                if !self.raw.has_v1() {
                    return Err("torrent has no v1 piece hashes");
                }
                if offset != 0 {
                    return Err("v1 purchases must cover one complete piece");
                }
                let Some(piece_size) = self.raw.piece_size(piece as usize) else {
                    return Err("invalid v1 piece index");
                };
                if len as usize != piece_size {
                    return Err("v1 piece length mismatch");
                }
                let Some(actual) = self.raw.piece_hash_v1(piece as usize) else {
                    return Err("missing v1 piece hash");
                };
                if actual != expected {
                    return Err("v1 piece hash mismatch");
                }
                Ok(true)
            }
            ContentHash::Sha256(expected) => {
                if !self.raw.has_v2() {
                    return Err("torrent has no v2 metadata");
                }
                let Some((file_idx, block_idx, block_len)) =
                    self.raw.v2_block_info(piece as usize, offset as usize)
                else {
                    return Err("invalid v2 block coordinate");
                };
                if len as usize != block_len {
                    return Err("v2 block length mismatch");
                }
                let tree = self
                    .v2_tree(file_idx)
                    .await
                    .map_err(|_| "v2 merkle tree unavailable")?;
                let Some(actual) = tree.leaf(block_idx as usize) else {
                    return Err("v2 block index out of range");
                };
                if actual != expected {
                    return Err("v2 leaf hash mismatch");
                }
                Ok(false)
            }
        }
    }
}

pub(crate) struct PaidSeedRuntime {
    seller: PaidSeller,
    public_key: crate::paid::SellerPublicKey,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl PaidSeedRuntime {
    pub fn start(
        metadata: &Metadata,
        snapshot: Snapshot,
        config: PaidSeedConfig,
        bridge: Arc<PaidBridge>,
        mut events: mpsc::UnboundedReceiver<PaidEvent>,
    ) -> Result<Self> {
        config.validate()?;
        let binding = metadata.raw.torrent_binding()?;
        let public_key = config.identity.public_key();
        let mut snapshot_by_path = HashMap::new();
        for (idx, file) in snapshot.files().iter().enumerate() {
            snapshot_by_path.insert(file.path.clone(), idx);
        }
        let mut torrent_to_snapshot_file = HashMap::new();
        for file in metadata.files() {
            if let Some(&snap_idx) = snapshot_by_path.get(&file.path) {
                torrent_to_snapshot_file.insert(file.index, snap_idx);
            }
        }
        let shared = Arc::new(SellerShared {
            seller: config.seller.clone(),
            identity: config.identity,
            binding,
            raw: metadata.raw.clone(),
            snapshot,
            torrent_to_snapshot_file,
            bridge,
            v2_trees: tokio::sync::Mutex::new(V2TreeCache::new()),
        });
        let handle = tokio::spawn(async move {
            let mut peer_senders: HashMap<u64, mpsc::Sender<Vec<u8>>> = HashMap::new();
            while let Some(ev) = events.recv().await {
                match ev {
                    PaidEvent::HtPay {
                        conn_id,
                        remote_ext_id,
                    } if remote_ext_id > 0 => {
                        let (tx, rx) = mpsc::channel::<Vec<u8>>(MAX_PEER_QUEUE);
                        peer_senders.insert(conn_id, tx);
                        let shared = shared.clone();
                        tokio::spawn(async move {
                            run_seller_peer(shared, conn_id, rx).await;
                        });
                    }
                    PaidEvent::Message { conn_id, payload } => {
                        if let Some(tx) = peer_senders.get(&conn_id) {
                            if tx.try_send(payload).is_err() {
                                peer_senders.remove(&conn_id);
                                let _ = shared.bridge.disconnect_peer(conn_id);
                            }
                        } else {
                            let _ = shared.bridge.disconnect_peer(conn_id);
                        }
                    }
                    PaidEvent::Disconnected { conn_id } => {
                        peer_senders.remove(&conn_id);
                    }
                    _ => {}
                }
            }
        });
        Ok(Self {
            seller: config.seller,
            public_key,
            task: Mutex::new(Some(handle)),
        })
    }

    pub fn seller(&self) -> &PaidSeller {
        &self.seller
    }

    pub fn public_key(&self) -> crate::paid::SellerPublicKey {
        self.public_key
    }
}

impl Drop for PaidSeedRuntime {
    fn drop(&mut self) {
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
    }
}

async fn run_seller_peer(shared: Arc<SellerShared>, conn_id: u64, mut rx: mpsc::Receiver<Vec<u8>>) {
    let mut channel: Option<ProtectedChannel> = None;
    while let Some(frame) = rx.recv().await {
        if let Some(ch) = channel.as_mut() {
            let Ok(plaintext) = ch.open(&frame) else {
                let _ = shared.bridge.disconnect_peer(conn_id);
                return;
            };
            let Ok(req) = InnerRequest::decode(&plaintext) else {
                let _ = shared.bridge.disconnect_peer(conn_id);
                return;
            };
            if let Some(reply) = shared.handle_request(conn_id, req).await {
                let Ok(sealed) = ch.seal(&reply.encode()) else {
                    let _ = shared.bridge.disconnect_peer(conn_id);
                    return;
                };
                if shared.bridge.send_ext(conn_id, &sealed).is_err() {
                    return;
                }
            }
        } else {
            let Ok((server_hello, ch)) =
                accept_client_hello(&shared.identity, shared.binding, &frame)
            else {
                let _ = shared.bridge.disconnect_peer(conn_id);
                return;
            };
            if shared.bridge.send_ext(conn_id, &server_hello).is_err() {
                return;
            }
            channel = Some(ch);
        }
    }
}
