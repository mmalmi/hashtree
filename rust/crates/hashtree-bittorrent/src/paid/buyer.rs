//! Paid BitTorrent buyer runtime (`ht_pay` gate mode over libtorrent).
//!
//! Coordinates free-first piece downloads alongside opt-in paid purchases
//! using `PaidBuyer`, `RetrievalWallet`, protected `ht_pay` channels keyed by
//! authenticated `SellerPublicKey`, single-seller v1 whole-piece attribution,
//! and BEP 52 v2 verified-leaf 16 KiB block purchases.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use hashtree_paid_retrieval::ContentHash;
use tokio::sync::{mpsc, Notify};

use crate::{
    ffi::{self, Native, PaidBridge, PaidEvent},
    paid::{buyer_exchange::BuyerShared, buyer_state::V2BlockCache, merkle::V2_BLOCK_BYTES},
    Error, Metadata, Result,
};

pub use super::buyer_state::{PaidClientConfig, PaidPeerStats};

const FREE_PEER_GRACE: Duration = Duration::from_millis(120);
const FREE_FETCH_WITH_PAID_FALLBACK: Duration = Duration::from_secs(3);

pub(crate) struct PaidBuyerRuntime {
    shared: Arc<BuyerShared>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl PaidBuyerRuntime {
    pub fn start(
        metadata: Option<&Metadata>,
        config: PaidClientConfig,
        cache_bytes: usize,
        discovery_enabled: bool,
        bridge: Arc<PaidBridge>,
        mut events: mpsc::UnboundedReceiver<PaidEvent>,
    ) -> Result<Self> {
        let binding = match metadata {
            Some(meta) => Some(meta.raw.torrent_binding()?),
            None => None,
        };
        let shared = Arc::new(BuyerShared {
            config,
            discovery_enabled,
            binding: RwLock::new(binding),
            bridge,
            peers: Mutex::new(HashMap::new()),
            sellers: Mutex::new(HashMap::new()),
            block_waiters: Mutex::new(HashMap::new()),
            v2_leaf_cache: Mutex::new(HashMap::new()),
            v2_block_cache: Mutex::new(V2BlockCache::new(cache_bytes)),
            notify: Notify::new(),
        });
        let runner = shared.clone();
        let handle = tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                runner.handle_event(ev);
            }
        });
        Ok(Self {
            shared,
            task: Mutex::new(Some(handle)),
        })
    }

    pub fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        let binding = metadata.raw.torrent_binding()?;
        *self.shared.binding.write().unwrap() = Some(binding);
        let conn_ids: Vec<u64> = self.shared.peers.lock().unwrap().keys().copied().collect();
        for conn_id in conn_ids {
            self.shared.maybe_start_handshake(conn_id);
        }
        self.shared.notify.notify_waiters();
        Ok(())
    }

    pub fn stats(&self) -> Vec<PaidPeerStats> {
        let sellers = self.shared.sellers.lock().unwrap();
        let mut out: Vec<_> = sellers
            .iter()
            .map(|(&seller_key, entry)| {
                let account = entry.buyer.account_state();
                let loss_msat = account.loss_msat();
                PaidPeerStats {
                    seller_key,
                    stats: entry.buyer.stats(),
                    balance_msat: account.balance_msat,
                    credited_msat: account.credited_msat,
                    charged_msat: account.charged_msat,
                    loss_msat,
                    blocked: account.blocked,
                    unresolved_count: account.unresolved.len(),
                }
            })
            .collect();
        out.sort_by_key(|item| item.seller_key);
        out
    }

    pub fn cache_bytes(&self) -> u64 {
        self.shared.v2_block_cache.lock().unwrap().total_bytes as u64
    }

    pub async fn read_range(
        &self,
        engine: &Arc<tokio::sync::Mutex<Native>>,
        metadata: &Metadata,
        file: usize,
        offset: u64,
        len: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        let use_v2_blocks = !metadata.raw.has_v1()
            || (metadata.raw.has_v2() && self.shared.config.prefer_v2_blocks);
        if use_v2_blocks {
            self.read_range_v2(engine, metadata, file, offset, len, deadline)
                .await
        } else {
            self.read_range_v1(engine, metadata, file, offset, len, deadline)
                .await
        }
    }

    async fn read_range_v1(
        &self,
        engine: &Arc<tokio::sync::Mutex<Native>>,
        metadata: &Metadata,
        file: usize,
        offset: u64,
        len: usize,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        let piece_length = metadata.piece_length() as u64;
        let mut position = metadata.raw.file_offset(file) + offset;
        let mut out = vec![0u8; len];
        let mut copied = 0usize;

        while copied < len {
            let piece = (position / piece_length) as usize;
            let begin = (position % piece_length) as usize;
            let piece_size = metadata
                .raw
                .piece_size(piece)
                .ok_or_else(|| Error::Invalid("invalid torrent piece".into()))?;
            let chunk = (len - copied).min(piece_size - begin);
            let piece_bytes = self
                .fetch_v1_piece(engine, metadata, piece, piece_size, deadline)
                .await?;
            out[copied..copied + chunk].copy_from_slice(&piece_bytes[begin..begin + chunk]);
            position += chunk as u64;
            copied += chunk;
        }
        Ok(out)
    }

    async fn fetch_v1_piece(
        &self,
        engine: &Arc<tokio::sync::Mutex<Native>>,
        metadata: &Metadata,
        piece: usize,
        piece_size: usize,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        let piece_i32 = piece as i32;
        if let Some(cached) = ffi::invoke(engine.clone(), move |e, _| {
            Ok(e.has_verified_piece(piece_i32, piece_size))
        })
        .await?
        {
            return Ok(cached);
        }

        let sha1 = metadata
            .raw
            .piece_hash_v1(piece)
            .ok_or_else(|| Error::Invalid("torrent has no v1 piece hash".into()))?;
        let mut tried_free = false;
        let mut skip_sellers = HashSet::new();
        let mut last_error: Option<Error> = None;
        let mut grace_deadline: Option<Instant> = None;

        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(last_error.unwrap_or(Error::Timeout));
            }
            let notified = self.shared.notify.notified();
            let choice = self.shared.peer_snapshot(piece, &skip_sellers);

            if choice.free_with_piece && !tried_free {
                tried_free = true;
                let free_budget = if !choice.paid_channels.is_empty() {
                    deadline
                        .saturating_duration_since(now)
                        .min(FREE_FETCH_WITH_PAID_FALLBACK)
                } else {
                    deadline.saturating_duration_since(now)
                };
                let timeout_ms = free_budget.as_millis().max(1) as u64;
                match ffi::invoke(engine.clone(), move |e, c| {
                    e.fetch_piece(piece_i32, piece_size, timeout_ms, c)
                })
                .await
                {
                    Ok(bytes) => return Ok(bytes),
                    Err(err) => {
                        last_error = Some(err);
                        continue;
                    }
                }
            }

            if !choice.paid_channels.is_empty() {
                if choice.handshaking && !tried_free {
                    let gd = *grace_deadline.get_or_insert(now + FREE_PEER_GRACE);
                    if now < gd {
                        let wait_until = gd.min(deadline);
                        let _ = tokio::time::timeout_at(
                            tokio::time::Instant::from_std(wait_until),
                            notified,
                        )
                        .await;
                        continue;
                    }
                }
                for channel in choice.paid_channels {
                    match self
                        .shared
                        .buy_unit(
                            &channel,
                            piece as u32,
                            0,
                            piece_size as u32,
                            ContentHash::Sha1(sha1),
                            deadline,
                        )
                        .await
                    {
                        Ok(bytes) => {
                            let store_bytes = bytes.clone();
                            ffi::invoke(engine.clone(), move |e, _| {
                                e.put_verified_piece(piece_i32, &store_bytes)
                            })
                            .await?;
                            return Ok(bytes);
                        }
                        Err(err) => {
                            skip_sellers.insert(channel.seller_pk);
                            last_error = Some(err);
                        }
                    }
                }
                if !self.shared.discovery_enabled {
                    let post = self.shared.peer_snapshot(piece, &skip_sellers);
                    if !post.free_with_piece && !post.handshaking && post.paid_channels.is_empty() {
                        return Err(last_error.unwrap_or(Error::Timeout));
                    }
                }
                continue;
            }

            if !self.shared.discovery_enabled && !choice.any_live_peer {
                if let Some(err) = last_error {
                    return Err(err);
                }
                if let Some(err) = choice.last_handshake_error {
                    return Err(Error::Engine(err));
                }
            }

            let _ =
                tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), notified).await;
        }
    }

    async fn read_range_v2(
        &self,
        engine: &Arc<tokio::sync::Mutex<Native>>,
        metadata: &Metadata,
        file: usize,
        offset: u64,
        len: usize,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        let piece_length = metadata.piece_length() as u64;
        let file_offset = metadata.raw.file_offset(file);
        let mut file_pos = offset;
        let mut out = vec![0u8; len];
        let mut copied = 0usize;

        while copied < len {
            let abs_pos = file_offset + file_pos;
            let piece = (abs_pos / piece_length) as usize;
            let piece_off = (abs_pos % piece_length) as usize;
            let block_off = (piece_off / V2_BLOCK_BYTES) * V2_BLOCK_BYTES;
            let in_block = piece_off - block_off;
            let (mapped_file, block_index, block_len) = metadata
                .raw
                .v2_block_info(piece, block_off)
                .ok_or_else(|| Error::Invalid("invalid v2 block mapping".into()))?;
            if mapped_file != file {
                return Err(Error::Invalid("v2 block mapped to unexpected file".into()));
            }
            let block_bytes = self
                .fetch_v2_block(
                    engine,
                    metadata,
                    piece,
                    block_off,
                    block_len,
                    file,
                    block_index,
                    deadline,
                )
                .await?;
            let take = (len - copied).min(block_len - in_block);
            out[copied..copied + take].copy_from_slice(&block_bytes[in_block..in_block + take]);
            file_pos += take as u64;
            copied += take;
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_v2_block(
        &self,
        engine: &Arc<tokio::sync::Mutex<Native>>,
        metadata: &Metadata,
        piece: usize,
        block_off: usize,
        block_len: usize,
        file_index: usize,
        block_index: u64,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        if let Some(cached) = self
            .shared
            .v2_block_cache
            .lock()
            .unwrap()
            .get(piece, block_off)
        {
            return Ok(cached);
        }
        let piece_i32 = piece as i32;
        let piece_size = metadata
            .raw
            .piece_size(piece)
            .ok_or_else(|| Error::Invalid("invalid v2 piece".into()))?;
        if let Some(full_piece) = ffi::invoke(engine.clone(), move |e, _| {
            Ok(e.has_verified_piece(piece_i32, piece_size))
        })
        .await?
        {
            if block_off + block_len <= full_piece.len() {
                let slice = full_piece[block_off..block_off + block_len].to_vec();
                self.shared
                    .v2_block_cache
                    .lock()
                    .unwrap()
                    .insert(piece, block_off, slice.clone());
                return Ok(slice);
            }
        }

        let mut tried_free = false;
        let mut skip_sellers = HashSet::new();
        let mut last_error: Option<Error> = None;
        let mut grace_deadline: Option<Instant> = None;

        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(last_error.unwrap_or(Error::Timeout));
            }
            let notified = self.shared.notify.notified();
            let choice = self.shared.peer_snapshot(piece, &skip_sellers);

            if choice.free_with_piece && !tried_free {
                tried_free = true;
                let free_budget = if !choice.paid_channels.is_empty() {
                    deadline
                        .saturating_duration_since(now)
                        .min(FREE_FETCH_WITH_PAID_FALLBACK)
                } else {
                    deadline.saturating_duration_since(now)
                };
                let timeout_ms = free_budget.as_millis().max(1) as u64;
                match ffi::invoke(engine.clone(), move |e, c| {
                    e.fetch_piece(piece_i32, piece_size, timeout_ms, c)
                })
                .await
                {
                    Ok(full_piece) => {
                        let slice = full_piece[block_off..block_off + block_len].to_vec();
                        self.shared.v2_block_cache.lock().unwrap().insert(
                            piece,
                            block_off,
                            slice.clone(),
                        );
                        return Ok(slice);
                    }
                    Err(err) => {
                        last_error = Some(err);
                        continue;
                    }
                }
            }

            if !choice.paid_channels.is_empty() {
                if choice.handshaking && !tried_free {
                    let gd = *grace_deadline.get_or_insert(now + FREE_PEER_GRACE);
                    if now < gd {
                        let wait_until = gd.min(deadline);
                        let _ = tokio::time::timeout_at(
                            tokio::time::Instant::from_std(wait_until),
                            notified,
                        )
                        .await;
                        continue;
                    }
                }
                for channel in choice.paid_channels {
                    let leaf_hash = match self
                        .shared
                        .resolve_v2_leaf_hash(
                            metadata,
                            &channel,
                            piece as u32,
                            block_off as u32,
                            block_len as u32,
                            file_index,
                            block_index,
                            deadline,
                        )
                        .await
                    {
                        Ok(h) => h,
                        Err(err) => {
                            skip_sellers.insert(channel.seller_pk);
                            last_error = Some(err);
                            continue;
                        }
                    };
                    match self
                        .shared
                        .buy_unit(
                            &channel,
                            piece as u32,
                            block_off as u32,
                            block_len as u32,
                            ContentHash::Sha256(leaf_hash),
                            deadline,
                        )
                        .await
                    {
                        Ok(bytes) => {
                            self.shared.v2_block_cache.lock().unwrap().insert(
                                piece,
                                block_off,
                                bytes.clone(),
                            );
                            return Ok(bytes);
                        }
                        Err(err) => {
                            skip_sellers.insert(channel.seller_pk);
                            last_error = Some(err);
                        }
                    }
                }
                if !self.shared.discovery_enabled {
                    let post = self.shared.peer_snapshot(piece, &skip_sellers);
                    if !post.free_with_piece && !post.handshaking && post.paid_channels.is_empty() {
                        return Err(last_error.unwrap_or(Error::Timeout));
                    }
                }
                continue;
            }

            if !self.shared.discovery_enabled && !choice.any_live_peer {
                if let Some(err) = last_error {
                    return Err(err);
                }
                if let Some(err) = choice.last_handshake_error {
                    return Err(Error::Engine(err));
                }
            }

            let _ =
                tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), notified).await;
        }
    }
}

impl Drop for PaidBuyerRuntime {
    fn drop(&mut self) {
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
    }
}
