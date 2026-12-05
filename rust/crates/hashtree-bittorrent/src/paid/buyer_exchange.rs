//! Buyer-side `ht_pay` event handling, payment exchange, native block fetching,
//! and BEP 52 v2 Merkle proof verification.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hashtree_core::StoreError;
use hashtree_paid_retrieval::{
    AccountState, ContentHash, FileAccountStore, PaidBlobTransport, PaidBuyer, Reply, Request,
};
use sha1::{Digest as Sha1Digest, Sha1};
use tokio::sync::{oneshot, Notify};

use crate::{
    ffi::{PaidBridge, PaidEvent},
    paid::{
        buyer_state::{
            ActiveChannel, BuyerPeer, PaidClientConfig, PeerChoice, SellerEntry, V2BlockCache,
        },
        channel::{ClientHandshake, SellerPublicKey, TorrentBinding},
        merkle::{sha256_bytes, verify_v2_piece_layer, verify_v2_proof, V2_BLOCK_BYTES},
        protocol::{InnerReply, InnerRequest},
    },
    Error, Metadata, Result,
};

const MAX_PURCHASE_ATTEMPTS: usize = 6;

pub(super) struct BuyerShared {
    pub(super) config: PaidClientConfig,
    pub(super) discovery_enabled: bool,
    pub(super) binding: RwLock<Option<TorrentBinding>>,
    pub(super) bridge: Arc<PaidBridge>,
    pub(super) peers: Mutex<HashMap<u64, BuyerPeer>>,
    pub(super) sellers: Mutex<HashMap<SellerPublicKey, SellerEntry>>,
    pub(super) block_waiters: Mutex<HashMap<(u64, i32, i32), oneshot::Sender<Result<Vec<u8>>>>>,
    pub(super) v2_leaf_cache: Mutex<HashMap<(usize, u64), [u8; 32]>>,
    pub(super) v2_block_cache: Mutex<V2BlockCache>,
    pub(super) notify: Notify,
}

impl BuyerShared {
    pub(super) fn active_channel_for(
        &self,
        seller_pk: SellerPublicKey,
    ) -> Option<Arc<ActiveChannel>> {
        let sellers = self.sellers.lock().unwrap();
        let entry = sellers.get(&seller_pk)?;
        entry
            .channels
            .iter()
            .rev()
            .find(|ch| !ch.is_closed())
            .cloned()
    }

    pub(super) fn get_or_create_buyer(
        self: &Arc<Self>,
        seller_pk: SellerPublicKey,
    ) -> Result<PaidBuyer> {
        let mut sellers = self.sellers.lock().unwrap();
        if let Some(entry) = sellers.get(&seller_pk) {
            return Ok(entry.buyer.clone());
        }
        let transport: Arc<dyn PaidBlobTransport> = Arc::new(SellerTransport {
            shared: self.clone(),
            seller_pk,
            timeout: self.config.policy.request_timeout,
        });
        let provider_label = format!("bt:{}", seller_pk.to_hex());
        let buyer = if let Some(dir) = &self.config.account_dir {
            std::fs::create_dir_all(dir)
                .map_err(|e| Error::Engine(format!("cannot create paid account dir: {e}")))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
            let path = dir.join(format!(
                "bt-{}.account",
                hex::encode(&seller_pk.as_bytes()[..16])
            ));
            let store = FileAccountStore::new(path);
            let account = store
                .load()
                .map_err(|e| Error::Engine(format!("cannot load paid torrent account: {e}")))?
                .unwrap_or_else(AccountState::new);
            PaidBuyer::with_store(
                provider_label,
                transport,
                self.config.wallet.clone(),
                self.config.policy.clone(),
                account,
                Arc::new(store),
            )
        } else {
            PaidBuyer::new(
                provider_label,
                transport,
                self.config.wallet.clone(),
                self.config.policy.clone(),
                AccountState::new(),
            )
        };
        sellers.insert(
            seller_pk,
            SellerEntry {
                buyer: buyer.clone(),
                channels: Vec::new(),
            },
        );
        Ok(buyer)
    }

    fn register_channel(self: &Arc<Self>, channel: Arc<ActiveChannel>) -> Result<()> {
        let _ = self.get_or_create_buyer(channel.seller_pk)?;
        let mut sellers = self.sellers.lock().unwrap();
        if let Some(entry) = sellers.get_mut(&channel.seller_pk) {
            entry.channels.retain(|c| !c.is_closed());
            entry.channels.push(channel);
        }
        Ok(())
    }

    pub(super) fn maybe_start_handshake(&self, conn_id: u64) {
        let Some(binding) = *self.binding.read().unwrap() else {
            return;
        };
        let hello = {
            let mut peers = self.peers.lock().unwrap();
            let Some(peer) = peers.get_mut(&conn_id) else {
                return;
            };
            if peer.disconnected
                || peer.handshake.is_some()
                || peer.channel.is_some()
                || peer.handshake_error.is_some()
                || !peer.remote_ext_id.is_some_and(|id| id > 0)
            {
                return;
            }
            let (hs, client_hello) = ClientHandshake::start(binding, self.config.expected_seller);
            peer.handshake = Some(hs);
            client_hello
        };
        let _ = self.bridge.send_ext(conn_id, &hello);
    }

    pub(super) fn handle_event(self: &Arc<Self>, ev: PaidEvent) {
        match ev {
            PaidEvent::Connected { conn_id } => {
                self.peers
                    .lock()
                    .unwrap()
                    .entry(conn_id)
                    .or_insert_with(BuyerPeer::new);
                self.notify.notify_waiters();
            }
            PaidEvent::HtPay {
                conn_id,
                remote_ext_id,
            } => {
                {
                    let mut peers = self.peers.lock().unwrap();
                    let peer = peers.entry(conn_id).or_insert_with(BuyerPeer::new);
                    peer.remote_ext_id = Some(remote_ext_id);
                }
                if remote_ext_id > 0 {
                    self.maybe_start_handshake(conn_id);
                }
                self.notify.notify_waiters();
            }
            PaidEvent::Availability | PaidEvent::Unchoke => {
                self.notify.notify_waiters();
            }
            PaidEvent::Message { conn_id, payload } => {
                self.handle_message(conn_id, &payload);
                self.notify.notify_waiters();
            }
            PaidEvent::Block {
                conn_id,
                piece,
                begin,
                data,
            } => {
                if let Some(tx) = self
                    .block_waiters
                    .lock()
                    .unwrap()
                    .remove(&(conn_id, piece, begin))
                {
                    let _ = tx.send(Ok(data));
                }
            }
            PaidEvent::Reject {
                conn_id,
                piece,
                begin,
            } => {
                if let Some(tx) = self
                    .block_waiters
                    .lock()
                    .unwrap()
                    .remove(&(conn_id, piece, begin))
                {
                    let _ = tx.send(Err(Error::Engine("seller rejected block request".into())));
                }
            }
            PaidEvent::Disconnected { conn_id } => {
                self.handle_disconnect(conn_id);
                self.notify.notify_waiters();
            }
        }
    }

    fn handle_message(self: &Arc<Self>, conn_id: u64, payload: &[u8]) {
        enum Action {
            FinishHandshake(ClientHandshake),
            Deliver(Arc<ActiveChannel>),
            Disconnect,
        }
        let action = {
            let mut peers = self.peers.lock().unwrap();
            let Some(peer) = peers.get_mut(&conn_id) else {
                return;
            };
            if let Some(ch) = peer.channel.clone() {
                Action::Deliver(ch)
            } else if let Some(hs) = peer.handshake.take() {
                Action::FinishHandshake(hs)
            } else {
                Action::Disconnect
            }
        };
        match action {
            Action::FinishHandshake(hs) => match hs.finish(payload) {
                Ok((seller_pk, ch)) => {
                    let active = ActiveChannel::new(conn_id, seller_pk, ch, self.bridge.clone());
                    if let Err(err) = self.register_channel(active.clone()) {
                        let mut peers = self.peers.lock().unwrap();
                        if let Some(peer) = peers.get_mut(&conn_id) {
                            peer.handshake_error = Some(err.to_string());
                        }
                        let _ = self.bridge.disconnect_peer(conn_id);
                    } else {
                        let mut peers = self.peers.lock().unwrap();
                        if let Some(peer) = peers.get_mut(&conn_id) {
                            peer.channel = Some(active);
                        }
                    }
                }
                Err(err) => {
                    let mut peers = self.peers.lock().unwrap();
                    if let Some(peer) = peers.get_mut(&conn_id) {
                        peer.handshake_error = Some(err.to_string());
                    }
                    let _ = self.bridge.disconnect_peer(conn_id);
                }
            },
            Action::Deliver(ch) => {
                if ch.deliver_frame(payload).is_err() {
                    ch.close_with_error("ht_pay frame verification failed");
                    let _ = self.bridge.disconnect_peer(conn_id);
                }
            }
            Action::Disconnect => {
                let _ = self.bridge.disconnect_peer(conn_id);
            }
        }
    }

    fn handle_disconnect(&self, conn_id: u64) {
        let channel = {
            let mut peers = self.peers.lock().unwrap();
            if let Some(peer) = peers.get_mut(&conn_id) {
                peer.disconnected = true;
                peer.handshake = None;
                peer.channel.take()
            } else {
                None
            }
        };
        if let Some(ch) = channel {
            ch.close_with_error("paid peer disconnected");
        }
        let mut waiters = self.block_waiters.lock().unwrap();
        let matching: Vec<_> = waiters
            .keys()
            .copied()
            .filter(|(cid, _, _)| *cid == conn_id)
            .collect();
        for key in matching {
            if let Some(tx) = waiters.remove(&key) {
                let _ = tx.send(Err(Error::Engine("paid peer disconnected".into())));
            }
        }
    }

    pub(super) fn peer_snapshot(
        &self,
        piece: usize,
        skip_sellers: &HashSet<SellerPublicKey>,
    ) -> PeerChoice {
        let peers = self.peers.lock().unwrap();
        let mut free_with_piece = false;
        let mut handshaking = false;
        let mut paid_channels = Vec::new();
        let mut last_handshake_error = None;
        let mut any_live_peer = false;
        let piece_i32 = i32::try_from(piece).unwrap_or(-1);

        for (&conn_id, peer) in peers.iter() {
            if let Some(err) = &peer.handshake_error {
                last_handshake_error = Some(err.clone());
            }
            if peer.disconnected {
                continue;
            }
            any_live_peer = true;
            match peer.remote_ext_id {
                None => handshaking = true,
                Some(0) => {
                    if self.bridge.peer_has_piece(conn_id, piece_i32) {
                        free_with_piece = true;
                    }
                }
                Some(_) => {
                    if let Some(ch) = &peer.channel {
                        if !ch.is_closed()
                            && !skip_sellers.contains(&ch.seller_pk)
                            && self.bridge.peer_has_piece(conn_id, piece_i32)
                        {
                            paid_channels.push(ch.clone());
                        }
                    } else if peer.handshake_error.is_none() {
                        handshaking = true;
                    }
                }
            }
        }
        PeerChoice {
            free_with_piece,
            handshaking,
            paid_channels,
            last_handshake_error,
            any_live_peer,
        }
    }

    async fn fetch_native_blocks(
        &self,
        conn_id: u64,
        piece: u32,
        start_offset: u32,
        total_len: u32,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        let piece_i32 =
            i32::try_from(piece).map_err(|_| Error::Invalid("piece index overflow".into()))?;
        let mut offsets = Vec::new();
        let mut lengths = Vec::new();
        let mut receivers = Vec::new();
        let mut cursor = 0u32;
        while cursor < total_len {
            let block_len = (total_len - cursor).min(V2_BLOCK_BYTES as u32);
            let off = start_offset + cursor;
            let off_i32 =
                i32::try_from(off).map_err(|_| Error::Invalid("offset overflow".into()))?;
            let len_i32 =
                i32::try_from(block_len).map_err(|_| Error::Invalid("length overflow".into()))?;
            offsets.push(off_i32);
            lengths.push(len_i32);
            let (tx, rx) = oneshot::channel();
            self.block_waiters
                .lock()
                .unwrap()
                .insert((conn_id, piece_i32, off_i32), tx);
            receivers.push((cursor as usize, block_len as usize, rx));
            cursor += block_len;
        }

        struct BlockCleanup<'a> {
            shared: &'a BuyerShared,
            conn_id: u64,
            piece: i32,
            offsets: Vec<i32>,
            completed: bool,
        }
        impl Drop for BlockCleanup<'_> {
            fn drop(&mut self) {
                if !self.completed {
                    let mut waiters = self.shared.block_waiters.lock().unwrap();
                    for &off in &self.offsets {
                        waiters.remove(&(self.conn_id, self.piece, off));
                    }
                    let _ = self.shared.bridge.cancel_blocks(self.conn_id, self.piece);
                }
            }
        }

        let mut cleanup = BlockCleanup {
            shared: self,
            conn_id,
            piece: piece_i32,
            offsets: offsets.clone(),
            completed: false,
        };
        self.bridge
            .request_blocks(conn_id, piece_i32, &offsets, &lengths)?;

        let mut assembled = vec![0u8; total_len as usize];
        for (rel_off, expected_len, rx) in receivers {
            let bytes =
                match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), rx).await {
                    Ok(Ok(Ok(data))) => data,
                    Ok(Ok(Err(err))) => return Err(err),
                    Ok(Err(_)) => return Err(Error::Engine("paid peer disconnected".into())),
                    Err(_) => return Err(Error::Timeout),
                };
            if bytes.len() != expected_len {
                return Err(Error::Engine("unexpected paid block length".into()));
            }
            assembled[rel_off..rel_off + expected_len].copy_from_slice(&bytes);
        }
        cleanup.completed = true;
        Ok(assembled)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn resolve_v2_leaf_hash(
        &self,
        metadata: &Metadata,
        channel: &ActiveChannel,
        piece: u32,
        offset: u32,
        len: u32,
        file_index: usize,
        block_index: u64,
        deadline: Instant,
    ) -> Result<[u8; 32]> {
        if let Some(&cached) = self
            .v2_leaf_cache
            .lock()
            .unwrap()
            .get(&(file_index, block_index))
        {
            return Ok(cached);
        }
        let file_size = metadata.file(file_index)?.size;
        let expected_root = metadata
            .raw
            .file_root_v2(file_index)
            .ok_or_else(|| Error::Invalid("file has no trusted v2 pieces root".into()))?;
        if file_size <= V2_BLOCK_BYTES as u64 && block_index == 0 {
            self.v2_leaf_cache
                .lock()
                .unwrap()
                .insert((file_index, 0), expected_root);
            return Ok(expected_root);
        }
        if metadata.piece_length() == V2_BLOCK_BYTES {
            if let Some(layer) = metadata.raw.file_piece_layer_v2(file_index) {
                if verify_v2_piece_layer(&layer, file_size, V2_BLOCK_BYTES, expected_root) {
                    let mut cache = self.v2_leaf_cache.lock().unwrap();
                    for (idx, &hash) in layer.iter().enumerate() {
                        cache.insert((file_index, idx as u64), hash);
                    }
                    if let Some(&hash) = layer.get(block_index as usize) {
                        return Ok(hash);
                    }
                }
            }
        }

        // Request and verify BEP 52 Merkle proof before paying anything.
        let req = InnerRequest::V2Proof {
            id: channel.next_id(),
            piece,
            offset,
            len,
        };
        let proof_deadline = deadline.min(Instant::now() + self.config.policy.request_timeout);
        let reply = channel.call(req, proof_deadline).await?;
        let InnerReply::Proof {
            file_index: resp_file,
            block_index: resp_block,
            leaf_hash,
            siblings,
            ..
        } = reply
        else {
            return Err(Error::Engine(
                "seller did not supply a verifiable v2 merkle proof".into(),
            ));
        };
        if resp_file as usize != file_index || resp_block != block_index {
            return Err(Error::Engine(
                "seller v2 proof coordinates did not match requested block".into(),
            ));
        }
        if !verify_v2_proof(leaf_hash, block_index, file_size, &siblings, expected_root) {
            return Err(Error::Engine(
                "seller v2 merkle proof failed root verification".into(),
            ));
        }
        self.v2_leaf_cache
            .lock()
            .unwrap()
            .insert((file_index, block_index), leaf_hash);
        Ok(leaf_hash)
    }

    pub(super) async fn buy_unit(
        self: &Arc<Self>,
        channel: &Arc<ActiveChannel>,
        piece: u32,
        offset: u32,
        len: u32,
        hash: ContentHash,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        let buyer = self.get_or_create_buyer(channel.seller_pk)?;
        let authorised_msat = buyer.policy().max_tariff.price_msat(u64::from(len));

        for attempt in 0..MAX_PURCHASE_ATTEMPTS {
            if Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            match buyer.prepare(deadline).await {
                Ok(true) => {}
                Ok(false) => {
                    return Err(Error::Engine(
                        "paid seller is blocked by buyer loss policy".into(),
                    ))
                }
                Err(err) => {
                    if attempt + 1 < MAX_PURCHASE_ATTEMPTS
                        && Instant::now() < deadline
                        && !channel.is_closed()
                    {
                        continue;
                    }
                    return Err(Error::Engine(err.to_string()));
                }
            }
            let in_flight = buyer.begin(authorised_msat);
            let get_req = Request::Get {
                hash,
                account: Some(buyer.account_id()),
                max_msat: authorised_msat,
                htl: 0,
                payment: None,
            };
            let auth_deadline = deadline.min(Instant::now() + buyer.policy().request_timeout);
            let reply = match channel
                .call(
                    InnerRequest::Auth {
                        id: channel.next_id(),
                        piece,
                        offset,
                        len,
                        payload: get_req.encode(),
                    },
                    auth_deadline,
                )
                .await
            {
                Ok(reply) => reply,
                Err(Error::Timeout)
                    if attempt + 1 < MAX_PURCHASE_ATTEMPTS
                        && Instant::now() < deadline
                        && !channel.is_closed() =>
                {
                    drop(in_flight);
                    continue;
                }
                Err(err) => return Err(err),
            };
            match reply {
                InnerReply::Payment { payload, .. } => {
                    let wire = Reply::decode(&payload)
                        .map_err(|e| Error::Engine(format!("invalid ht_pay reply: {e}")))?;
                    match wire {
                        Reply::Quote(quote) => {
                            if quote.hash != hash || quote.size != u64::from(len) {
                                return Err(Error::Engine(
                                    "seller quote did not match agreed content".into(),
                                ));
                            }
                            if !buyer.quoted(&in_flight, &quote) {
                                return Err(Error::Engine(
                                    "seller quote exceeded buyer max_tariff".into(),
                                ));
                            }
                            drop(in_flight);
                            match buyer.fund(Some(quote), deadline).await {
                                Ok(true) => continue,
                                Ok(false) => {
                                    return Err(Error::Engine(
                                        "buyer declined to fund seller quote (cap or mint)".into(),
                                    ))
                                }
                                Err(err) => {
                                    if attempt + 1 < MAX_PURCHASE_ATTEMPTS
                                        && Instant::now() < deadline
                                        && !channel.is_closed()
                                    {
                                        continue;
                                    }
                                    return Err(Error::Engine(err.to_string()));
                                }
                            }
                        }
                        Reply::Error { code, detail, .. } => {
                            return Err(Error::Engine(format!(
                                "seller refused authorization ({}): {detail}",
                                code.as_str()
                            )));
                        }
                        Reply::NoResult { .. } => {
                            return Err(Error::Engine(
                                "seller does not have requested content".into(),
                            ));
                        }
                        _ => {
                            return Err(Error::Engine("unexpected ht_pay payment reply".into()));
                        }
                    }
                }
                InnerReply::Allow {
                    piece: rp,
                    offset: ro,
                    len: rl,
                    hash: rh,
                    charged_msat,
                    balance_msat,
                    duplicate,
                    ..
                } => {
                    if rp != piece || ro != offset || rl != len || rh != hash {
                        return Err(Error::Engine(
                            "seller authorization did not match requested unit".into(),
                        ));
                    }
                    let bytes = match self
                        .fetch_native_blocks(channel.conn_id, piece, offset, len, deadline)
                        .await
                    {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            drop(in_flight);
                            if attempt + 1 < MAX_PURCHASE_ATTEMPTS
                                && Instant::now() < deadline
                                && !channel.is_closed()
                            {
                                continue;
                            }
                            return Err(err);
                        }
                    };
                    if !verify_content_hash(&bytes, hash) {
                        buyer.undelivered(&in_flight, balance_msat);
                        return Err(Error::Engine(
                            "paid bytes failed cryptographic hash verification".into(),
                        ));
                    }
                    buyer.delivered(
                        &in_flight,
                        hash,
                        u64::from(len),
                        charged_msat,
                        balance_msat,
                        duplicate,
                    );
                    return Ok(bytes);
                }
                _ => return Err(Error::Engine("unexpected reply to ht_pay auth".into())),
            }
        }
        Err(Error::Engine(
            "paid purchase did not converge within retry limit".into(),
        ))
    }
}

struct SellerTransport {
    shared: Arc<BuyerShared>,
    seller_pk: SellerPublicKey,
    timeout: Duration,
}

#[async_trait]
impl PaidBlobTransport for SellerTransport {
    async fn exchange(&self, request: Vec<u8>) -> std::result::Result<Vec<u8>, StoreError> {
        let channel = self
            .shared
            .active_channel_for(self.seller_pk)
            .ok_or_else(|| StoreError::Other("paid torrent seller disconnected".into()))?;
        let req = InnerRequest::Pay {
            id: channel.next_id(),
            payload: request,
        };
        let reply = channel
            .call(req, Instant::now() + self.timeout)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        match reply {
            InnerReply::Payment { payload, .. } => Ok(payload),
            _ => Err(StoreError::Other(
                "unexpected ht_pay reply to payment".into(),
            )),
        }
    }
}

fn verify_content_hash(bytes: &[u8], expected: ContentHash) -> bool {
    match expected {
        ContentHash::Sha256(want) => sha256_bytes(bytes) == want,
        ContentHash::Sha1(want) => {
            let digest = Sha1::digest(bytes);
            digest.as_slice() == want.as_slice()
        }
    }
}
