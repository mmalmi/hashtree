//! Nostr VPN paid exit tunnel over embedded `FipsEndpoint` + `FipsTcpEndpoint` (port 7370)
//! with `NVPN-FIPS-CTRL`, Spilman Cashu streaming payments, and raw IPv4 framing on
//! `FSP_MSG_ENDPOINT_DATA`.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use fips_core::config::{RoutingMode, TransportInstances, WebSocketConfig};
use fips_core::{FipsEndpoint, FipsEndpointMessage, PeerIdentity};
use fips_tcp::{Config as TcpConfig, ConnectionId, MarkerStatus, State};
use fips_tcp_endpoint::FipsTcpEndpoint;
use nostr::nips::nip19::ToBech32;
use nostr::Keys;
use rand::RngCore;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

use crate::control::{
    decode_control_frame, encode_control_frame, is_control_frame_bytes, payment_envelope_id,
    price_due_msat, ControlFrame, PaidRoutePaymentEnvelope, PaidRoutePaymentPayload,
    PaidRouteSessionOpen, SpilmanPaymentProof, FIPS_STATE_CONTROL_MAX_RECORD_BYTES,
    FIPS_STATE_CONTROL_PORT,
};
use crate::discovery::{PaidExitOffer, DEFAULT_FIPS_WS_SEEDS};
use crate::spilman::{
    channel_needs_renewal, channel_routing_expires_at_unix, open_spilman_channel,
    reclaim_spilman_sender_change, refund_expired_spilman_channel, FileReclaimStore,
    OpenedSpilmanChannel, ReclaimStatus,
};
use crate::{ExitError, Result};

/// Maximum IPv4 packet size safely carried inside FIPS underlay (`1280 - 106 - 24`).
pub const MESH_TUNNEL_MTU: u16 = 1_150;

const CONTROL_CONNECT_TIMEOUT: Duration = Duration::from_millis(6_500);
const CONTROL_SEND_TIMEOUT: Duration = Duration::from_secs(20);
const CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(8);
const PAYMENT_UPDATE_TIMEOUT: Duration = Duration::from_secs(8);
const COOPERATIVE_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const SEED_WAIT_TIMEOUT: Duration = Duration::from_secs(8);
const SEED_EXTRA_WAIT: Duration = Duration::from_millis(2_500);
const TREE_CONVERGE_DELAY: Duration = Duration::from_millis(1_500);
const CONTROL_IO_CHUNK: usize = 16 * 1024;
const CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Default)]
pub struct ExitTunnelStats {
    pub connected: bool,
    pub seller_pubkey: String,
    pub seller_npub: String,
    pub country: Option<String>,
    pub price_msat_per_gb: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub paid_sat: u64,
    pub capacity_sat: u64,
    pub exit_count: usize,
}

/// Abstract IPv4 packet tunnel carrying raw IPv4 datagrams to/from an exit.
#[async_trait]
pub trait IpPacketTunnel: Send + Sync {
    fn local_ip(&self) -> Ipv4Addr;
    fn mtu(&self) -> u16;
    fn stats(&self) -> ExitTunnelStats;
    async fn send_ipv4(&self, packet: Vec<u8>) -> Result<()>;
    /// Take the inbound IPv4 packet receiver (called once by `NetStack`).
    fn take_rx(&self) -> Option<mpsc::Receiver<Vec<u8>>>;
    async fn close(&self) -> Result<()>;
}

/// Pluggable Cashu token funder + deposit callback (backed by `htree-cashu` or an explicit token).
#[async_trait]
pub trait CashuFunder: Send + Sync {
    /// Request a Cashu token (`cashuA...` or `cashuB...`) on one of `offer.accepted_mints`
    /// covering at least `amount_sat` sats.
    async fn fund_exit_channel(&self, offer: &PaidExitOffer, amount_sat: u64) -> Result<String>;

    /// Optional hint of available balance in sats across mints accepted by `offer`,
    /// used to split small balances evenly across multi-exit legs.
    async fn available_balance_sat(&self, _offer: &PaidExitOffer) -> Option<u64> {
        None
    }

    /// Deposit leftover change or reclaimed Spilman tokens back into the user's wallet.
    async fn deposit_token(&self, _mint_url: &str, _token: &str, _amount_sat: u64) -> Result<()> {
        Ok(())
    }
}

/// Simple static single-token funder for `--cashu-token` CLI usage.
pub struct StaticTokenFunder {
    token: Mutex<Option<String>>,
    change_tokens: Mutex<Vec<String>>,
}

impl StaticTokenFunder {
    pub fn new(token: String) -> Self {
        Self {
            token: Mutex::new(Some(token)),
            change_tokens: Mutex::new(Vec::new()),
        }
    }

    pub fn take_change_tokens(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(tok) = self.token.lock().unwrap().take() {
            out.push(tok);
        }
        out.extend(std::mem::take(&mut *self.change_tokens.lock().unwrap()));
        out
    }
}

#[async_trait]
impl CashuFunder for StaticTokenFunder {
    async fn fund_exit_channel(&self, offer: &PaidExitOffer, _amount_sat: u64) -> Result<String> {
        let mut guard = self.token.lock().unwrap();
        let Some(tok) = guard.take() else {
            return Err(ExitError::Funding(
                "static Cashu token already spent on another exit leg".into(),
            ));
        };
        let decoded = crate::spilman::decode_cashu_token(&tok)?;
        if !offer.accepted_mints.contains(&decoded.mint_url) {
            *guard = Some(tok);
            return Err(ExitError::Funding(format!(
                "Cashu token mint {} is not accepted by exit {} ({:?})",
                decoded.mint_url, offer.seller_npub, offer.accepted_mints
            )));
        }
        Ok(tok)
    }

    async fn available_balance_sat(&self, offer: &PaidExitOffer) -> Option<u64> {
        let guard = self.token.lock().unwrap();
        let tok = guard.as_deref()?;
        let decoded = crate::spilman::decode_cashu_token(tok).ok()?;
        if !offer.accepted_mints.contains(&decoded.mint_url) {
            return None;
        }
        Some(decoded.proofs.iter().map(|p| p.amount).sum())
    }

    async fn deposit_token(&self, _mint_url: &str, token: &str, _amount_sat: u64) -> Result<()> {
        let mut guard = self.token.lock().unwrap();
        if guard.is_none() {
            *guard = Some(token.to_string());
        } else {
            self.change_tokens.lock().unwrap().push(token.to_string());
        }
        Ok(())
    }
}

pub type NearCapacityCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct OpenExitTunnelOptions {
    pub fips_ws_seeds: Vec<String>,
    pub max_capacity_sat: u64,
    pub reclaim_store: Option<FileReclaimStore>,
    pub on_near_capacity: Option<NearCapacityCallback>,
}

impl Default for OpenExitTunnelOptions {
    fn default() -> Self {
        Self {
            fips_ws_seeds: DEFAULT_FIPS_WS_SEEDS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            max_capacity_sat: 16,
            reclaim_store: None,
            on_near_capacity: None,
        }
    }
}

fn now_unix_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn derive_buyer_tunnel_ip(pubkey_bytes: &[u8; 32]) -> Ipv4Addr {
    // 10.44.(20 + pk[1] % 220).(2 + pk[2] % 250) — matches nvpn-exit.ts & avoids 10.44.0.0/24.
    let c = 20u8.wrapping_add(pubkey_bytes[1] % 220);
    let d = 2u8.wrapping_add(pubkey_bytes[2] % 250);
    Ipv4Addr::new(10, 44, c, d)
}

fn random_lease_id() -> String {
    let mut b = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut b);
    format!("bt-{}-{}", now_unix_sec(), hex::encode(b))
}

struct ControlCommand {
    bytes: Vec<u8>,
    reply: oneshot::Sender<Result<()>>,
}

struct ControlActorHandle {
    cmd_tx: mpsc::Sender<ControlCommand>,
    ack_rx: AsyncMutex<mpsc::Receiver<ControlFrame>>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ControlActorHandle {
    async fn send_frame(&self, frame: &ControlFrame, timeout: Duration) -> Result<()> {
        let bytes = encode_control_frame(frame)?;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ControlCommand { bytes, reply: tx })
            .await
            .map_err(|_| ExitError::Closed)?;
        tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| ExitError::Timeout("NVPN-FIPS-CTRL send timed out".into()))?
            .map_err(|_| ExitError::Closed)?
    }

    async fn wait_for_ack<F>(&self, timeout: Duration, mut pred: F) -> Result<ControlFrame>
    where
        F: FnMut(&ControlFrame) -> bool,
    {
        let mut rx = self.ack_rx.lock().await;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(ExitError::Timeout(
                    "timed out waiting for NVPN-FIPS-CTRL ack".into(),
                ));
            }
            match tokio::time::timeout(deadline - now, rx.recv()).await {
                Ok(Some(frame)) => {
                    if pred(&frame) {
                        return Ok(frame);
                    }
                }
                Ok(None) => return Err(ExitError::Closed),
                Err(_) => {
                    return Err(ExitError::Timeout(
                        "timed out waiting for NVPN-FIPS-CTRL ack".into(),
                    ))
                }
            }
        }
    }

    async fn shutdown(&self) {
        let tx = self.shutdown_tx.lock().unwrap().take();
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }
}

struct OutboundCtrl {
    bytes: Vec<u8>,
    offset: usize,
    marker: Option<fips_tcp::SendMarker>,
    started: Instant,
    reply: Option<oneshot::Sender<Result<()>>>,
}

struct InboundCtrl {
    bytes: Vec<u8>,
    started: Instant,
}

async fn spawn_control_actor(
    endpoint: Arc<FipsEndpoint>,
    seller: PeerIdentity,
) -> Result<ControlActorHandle> {
    let mut cfg = TcpConfig::default();
    cfg.receive_buffer = 65_535;
    cfg.send_buffer = 65_535;
    cfg.max_connections = 64;
    cfg.max_connections_per_peer = 8;
    cfg.fin_wait_2_ms = 250;
    cfg.time_wait_ms = 250;

    let isn_seed: u64 = rand::thread_rng().next_u64();
    let mut tcp = FipsTcpEndpoint::bind(endpoint, FIPS_STATE_CONTROL_PORT, cfg, isn_seed)
        .await
        .map_err(|e| ExitError::Fips(format!("failed to bind FIPS TCP port 7370: {e}")))?;

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<ControlCommand>(32);
    let (ack_tx, ack_rx) = mpsc::channel::<ControlFrame>(64);
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

    let task = tokio::spawn(async move {
        let start = Instant::now();
        let mut outbound: std::collections::HashMap<ConnectionId, OutboundCtrl> =
            std::collections::HashMap::new();
        let mut inbound: std::collections::HashMap<ConnectionId, InboundCtrl> =
            std::collections::HashMap::new();
        let mut tick = tokio::time::interval(CONTROL_POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            let now_ms = start.elapsed().as_millis() as u64;
            tokio::select! {
                _ = &mut shutdown_rx => {
                    for (_, mut o) in outbound.drain() {
                        if let Some(r) = o.reply.take() {
                            let _ = r.send(Err(ExitError::Closed));
                        }
                    }
                    break;
                }
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else { break; };
                    match tcp.connect(seller, now_ms).await {
                        Ok(id) => {
                            outbound.insert(id, OutboundCtrl {
                                bytes: cmd.bytes,
                                offset: 0,
                                marker: None,
                                started: Instant::now(),
                                reply: Some(cmd.reply),
                            });
                        }
                        Err(err) => {
                            let _ = cmd.reply.send(Err(ExitError::Control(format!("FIPS TCP connect failed: {err}"))));
                        }
                    }
                }
                res = tcp.wait_for_input() => {
                    if res.is_err() {
                        break;
                    }
                    let now_ms = start.elapsed().as_millis() as u64;
                    let _ = tcp.receive(now_ms).await;
                }
                _ = tick.tick() => {
                    let now_ms = start.elapsed().as_millis() as u64;
                    let _ = tcp.poll(now_ms).await;
                }
            }

            let now_ms = start.elapsed().as_millis() as u64;
            let _ = tcp.poll(now_ms).await;

            // Accept inbound control streams (e.g. paid_route_payment_ack / session_open_ack).
            while let Some(id) = tcp.accept() {
                inbound.insert(
                    id,
                    InboundCtrl {
                        bytes: Vec::new(),
                        started: Instant::now(),
                    },
                );
            }

            // Progress outbound control streams.
            let out_ids: Vec<ConnectionId> = outbound.keys().copied().collect();
            for id in out_ids {
                let mut remove = false;
                if let Some(entry) = outbound.get_mut(&id) {
                    let state = tcp.state(id);
                    if entry.started.elapsed() > Duration::from_secs(20) {
                        if let Some(r) = entry.reply.take() {
                            let _ = r.send(Err(ExitError::Timeout(
                                "FIPS-TCP control stream timed out".into(),
                            )));
                        }
                        let _ = tcp.abort(id).await;
                        remove = true;
                    } else if entry.bytes.is_empty() {
                        // Reachability probe: succeeds as soon as Established or CloseWait.
                        if matches!(state, Some(State::Established | State::CloseWait)) {
                            if let Some(r) = entry.reply.take() {
                                let _ = r.send(Ok(()));
                            }
                            let _ = tcp.close(id, now_ms).await;
                            remove = true;
                        } else if state.is_none() {
                            if let Some(r) = entry.reply.take() {
                                let _ = r.send(Err(ExitError::Control(
                                    "FIPS-TCP probe connection closed".into(),
                                )));
                            }
                            remove = true;
                        }
                    } else if matches!(state, Some(State::Established | State::CloseWait)) {
                        // Write remaining chunks.
                        while entry.offset < entry.bytes.len() {
                            let end = (entry.offset + CONTROL_IO_CHUNK).min(entry.bytes.len());
                            let is_last = end == entry.bytes.len();
                            if is_last {
                                match tcp
                                    .write_with_marker(id, &entry.bytes[entry.offset..end], now_ms)
                                    .await
                                {
                                    Ok((n, marker)) if n > 0 => {
                                        entry.offset += n;
                                        if entry.offset == entry.bytes.len() {
                                            entry.marker = Some(marker);
                                        }
                                    }
                                    Ok(_) => break,
                                    Err(err) => {
                                        if let Some(r) = entry.reply.take() {
                                            let _ = r.send(Err(ExitError::Control(format!(
                                                "control write failed: {err}"
                                            ))));
                                        }
                                        let _ = tcp.abort(id).await;
                                        remove = true;
                                        break;
                                    }
                                }
                            } else {
                                match tcp.write(id, &entry.bytes[entry.offset..end], now_ms).await {
                                    Ok(n) if n > 0 => entry.offset += n,
                                    Ok(_) => break,
                                    Err(err) => {
                                        if let Some(r) = entry.reply.take() {
                                            let _ = r.send(Err(ExitError::Control(format!(
                                                "control write failed: {err}"
                                            ))));
                                        }
                                        let _ = tcp.abort(id).await;
                                        remove = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if !remove && entry.offset == entry.bytes.len() {
                            match entry.marker.as_ref().map(|m| tcp.marker_status(m)) {
                                Some(MarkerStatus::Pending) => {}
                                Some(MarkerStatus::ConnectionGone) => {
                                    if let Some(r) = entry.reply.take() {
                                        let _ = r.send(Err(ExitError::Control(
                                            "FIPS-TCP control stream closed before ACK".into(),
                                        )));
                                    }
                                    remove = true;
                                }
                                Some(MarkerStatus::Acked) | None => {
                                    if let Some(r) = entry.reply.take() {
                                        let _ = r.send(Ok(()));
                                    }
                                    let _ = tcp.close(id, now_ms).await;
                                    remove = true;
                                }
                            }
                        }
                    } else if state.is_none() {
                        if let Some(r) = entry.reply.take() {
                            let _ = r.send(Err(ExitError::Control(
                                "FIPS-TCP control stream closed before ACK".into(),
                            )));
                        }
                        remove = true;
                    }
                }
                if remove {
                    outbound.remove(&id);
                }
            }

            // Progress inbound control streams.
            let in_ids: Vec<ConnectionId> = inbound.keys().copied().collect();
            for id in in_ids {
                let mut remove = false;
                if let Some(entry) = inbound.get_mut(&id) {
                    if entry.started.elapsed() > Duration::from_secs(15) {
                        let _ = tcp.abort(id).await;
                        remove = true;
                    } else {
                        loop {
                            match tcp.read(id, CONTROL_IO_CHUNK, now_ms).await {
                                Ok(chunk) if !chunk.is_empty() => {
                                    if entry.bytes.len() + chunk.len()
                                        > FIPS_STATE_CONTROL_MAX_RECORD_BYTES
                                    {
                                        let _ = tcp.abort(id).await;
                                        remove = true;
                                        break;
                                    }
                                    entry.bytes.extend_from_slice(&chunk);
                                    if let Ok(frame) = decode_control_frame(&entry.bytes) {
                                        let _ = ack_tx.try_send(frame);
                                        let _ = tcp.close(id, now_ms).await;
                                        remove = true;
                                        break;
                                    }
                                }
                                Ok(_) => break,
                                Err(_) => {
                                    remove = true;
                                    break;
                                }
                            }
                        }
                        if !remove && (tcp.is_read_closed(id) || tcp.state(id).is_none()) {
                            if let Ok(frame) = decode_control_frame(&entry.bytes) {
                                let _ = ack_tx.try_send(frame);
                            }
                            let _ = tcp.close(id, now_ms).await;
                            remove = true;
                        }
                    }
                }
                if remove {
                    inbound.remove(&id);
                }
            }
        }
    });

    Ok(ControlActorHandle {
        cmd_tx,
        ack_rx: AsyncMutex::new(ack_rx),
        shutdown_tx: Mutex::new(Some(shutdown_tx)),
        task: Mutex::new(Some(task)),
    })
}

async fn probe_seller_port_7370(ctrl: &ControlActorHandle) -> Result<()> {
    let mut last_err = None;
    for attempt in 0..2 {
        let (tx, rx) = oneshot::channel();
        ctrl.cmd_tx
            .send(ControlCommand {
                bytes: Vec::new(),
                reply: tx,
            })
            .await
            .map_err(|_| ExitError::Closed)?;
        match tokio::time::timeout(CONTROL_CONNECT_TIMEOUT, rx).await {
            Ok(Ok(Ok(()))) => return Ok(()),
            Ok(Ok(Err(e))) => last_err = Some(e),
            Ok(Err(_)) => last_err = Some(ExitError::Closed),
            Err(_) => {
                last_err = Some(ExitError::Timeout(
                    "FIPS exit reachability probe timed out".into(),
                ))
            }
        }
        if attempt == 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Err(last_err.unwrap_or_else(|| ExitError::Fips("exit reachability probe failed".into())))
}

/// Live Nostr VPN paid exit tunnel backed by an ephemeral embedded `FipsEndpoint`.
pub struct NostrVpnExitTunnel {
    offer: PaidExitOffer,
    seller_peer: PeerIdentity,
    buyer_npub: String,
    local_ip: Ipv4Addr,
    lease_id: String,
    endpoint: Arc<FipsEndpoint>,
    control: Arc<ControlActorHandle>,
    channel: Arc<OpenedSpilmanChannel>,
    reclaim_store: Option<FileReclaimStore>,
    on_near_capacity: Option<NearCapacityCallback>,
    connected: AtomicBool,
    near_capacity_fired: AtomicBool,
    payment_in_flight: AtomicBool,
    tx_bytes: AtomicU64,
    rx_bytes: AtomicU64,
    tx_packets: AtomicU64,
    rx_packets: AtomicU64,
    paid_sat: AtomicU64,
    rx_slot: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    rx_task: Mutex<Option<JoinHandle<()>>>,
}

impl NostrVpnExitTunnel {
    /// Open a paid Nostr VPN exit tunnel to `offer` with an ephemeral FIPS identity.
    pub async fn open(
        offer: PaidExitOffer,
        funder: &dyn CashuFunder,
        options: OpenExitTunnelOptions,
    ) -> Result<Arc<Self>> {
        let seller_peer = PeerIdentity::from_npub(&offer.seller_npub)
            .map_err(|e| ExitError::Invalid(format!("invalid seller npub: {e}")))?;

        // Ephemeral identity per tunnel leg (never exposes the user's Nostr identity).
        let keys = Keys::generate();
        let buyer_nsec = keys
            .secret_key()
            .to_bech32()
            .map_err(|e| ExitError::Fips(format!("failed encoding ephemeral nsec: {e}")))?;
        let buyer_pubkey_bytes: [u8; 32] = keys.public_key().to_bytes();
        let buyer_npub = keys
            .public_key()
            .to_bech32()
            .map_err(|e| ExitError::Fips(format!("failed encoding ephemeral npub: {e}")))?;
        let local_ip = derive_buyer_tunnel_ip(&buyer_pubkey_bytes);

        let seed_urls = if options.fips_ws_seeds.is_empty() {
            DEFAULT_FIPS_WS_SEEDS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            options.fips_ws_seeds.clone()
        };

        let mut fips_cfg = fips_core::Config::new();
        fips_cfg.node.identity = fips_core::IdentityConfig {
            nsec: Some(buyer_nsec),
            persistent: false,
        };
        fips_cfg.node.routing.mode = RoutingMode::Tree;
        fips_cfg.node.control.enabled = false;
        fips_cfg.tun.enabled = false;
        fips_cfg.dns.enabled = false;
        fips_cfg.node.system_files_enabled = false;
        fips_cfg.node.discovery.lan.enabled = false;
        fips_cfg.node.discovery.nostr.enabled = false;
        fips_cfg.node.discovery.nostr.advertise = false;
        fips_cfg.transports.websocket = TransportInstances::Single(WebSocketConfig {
            seed_urls: seed_urls.clone(),
            ..Default::default()
        });

        let endpoint = Arc::new(
            FipsEndpoint::builder()
                .config(fips_cfg)
                .without_system_tun()
                .packet_channel_capacity(1024)
                .bind()
                .await
                .map_err(|e| ExitError::Fips(format!("failed binding ephemeral FIPS node: {e}")))?,
        );

        // Wait for >= 1 connected FIPS WebSocket seed, plus brief window for additional seeds & tree convergence.
        let seed_deadline = Instant::now() + SEED_WAIT_TIMEOUT;
        let mut connected_seeds = 0usize;
        while Instant::now() < seed_deadline {
            if let Ok(peers) = endpoint.peers().await {
                connected_seeds = peers.iter().filter(|p| p.connected).count();
                if connected_seeds >= 1 {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        if connected_seeds == 0 {
            let _ = endpoint.shutdown().await;
            return Err(ExitError::Fips(
                "could not connect to any FIPS bootstrap seed".into(),
            ));
        }
        if seed_urls.len() > 1 && connected_seeds < seed_urls.len() {
            let extra_deadline = Instant::now() + SEED_EXTRA_WAIT;
            while Instant::now() < extra_deadline {
                if let Ok(peers) = endpoint.peers().await {
                    if peers.iter().filter(|p| p.connected).count() >= seed_urls.len() {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        }
        tokio::time::sleep(TREE_CONVERGE_DELAY).await;

        let control = Arc::new(spawn_control_actor(endpoint.clone(), seller_peer).await?);

        // 1. Pre-flight reachability probe BEFORE locking Cashu funds at the mint.
        if let Err(err) = probe_seller_port_7370(&control).await {
            control.shutdown().await;
            let _ = endpoint.shutdown().await;
            return Err(err);
        }

        // 2. Fund Spilman channel (capped by offer & caller limit).
        let cap_sat = options
            .max_capacity_sat
            .min(offer.max_channel_capacity_sat)
            .max(1);
        let token = match funder.fund_exit_channel(&offer, cap_sat).await {
            Ok(t) => t,
            Err(err) => {
                control.shutdown().await;
                let _ = endpoint.shutdown().await;
                return Err(err);
            }
        };

        let expiry_secs = offer.channel_expiry_secs.clamp(600, 86_400);
        let channel = match open_spilman_channel(
            &token,
            &offer.receiver_pubkey,
            cap_sat,
            expiry_secs,
        )
        .await
        {
            Ok(ch) => Arc::new(ch),
            Err(err) => {
                // Attempt to return unused token to funder on swap failure.
                let _ = funder
                    .deposit_token(
                        offer
                            .accepted_mints
                            .first()
                            .map(String::as_str)
                            .unwrap_or(""),
                        &token,
                        cap_sat,
                    )
                    .await;
                control.shutdown().await;
                let _ = endpoint.shutdown().await;
                return Err(err);
            }
        };

        // Persist reclaim record immediately with last_paid_sat = 0 so funds can be refunded if open fails.
        if let Some(store) = &options.reclaim_store {
            let _ = store.upsert(channel.reclaim_record(0, None));
        }
        if let Some(change) = &channel.change_token {
            if let Ok(dec) = crate::spilman::decode_cashu_token(change) {
                let change_sat: u64 = dec.proofs.iter().map(|p| p.amount).sum();
                let _ = funder
                    .deposit_token(&dec.mint_url, change, change_sat)
                    .await;
            }
        }

        let lease_id = random_lease_id();
        let initial_sat = channel.params.capacity.min(1);
        let initial_commitment = channel.sign_commitment(initial_sat)?;

        // 3. Send `channel_open` payment envelope and await `paid_route_payment_ack`.
        let funding_json = serde_json::Value::Array(
            channel
                .funding_proofs
                .iter()
                .map(|p| p.to_canonical_json())
                .collect(),
        );
        let open_env = PaidRoutePaymentEnvelope {
            version: 1,
            service_id: offer.offer_id.clone(),
            lease_id: lease_id.clone(),
            buyer: buyer_npub.clone(),
            seller: offer.seller_npub.clone(),
            sent_at_unix: now_unix_sec(),
            payload: PaidRoutePaymentPayload::ChannelOpen {
                mint_url: channel.params.mint.clone(),
                unit: channel.params.unit.clone(),
                capacity: channel.params.capacity,
                expires_unix: channel.params.expiry_timestamp,
                receiver_pubkey_hex: channel.params.receiver_pubkey.clone(),
                paid_msat: initial_sat * 1000,
                payment: SpilmanPaymentProof {
                    channel_id: channel.channel_id.clone(),
                    balance: initial_sat,
                    signature: initial_commitment.signature,
                    params: Some(channel.params.to_canonical_json()),
                    funding_proofs: Some(funding_json),
                },
            },
        };
        let open_id = payment_envelope_id(&open_env)?;
        let open_frame = ControlFrame::PaidRoutePayment {
            id: open_id.clone(),
            envelope: open_env,
        };

        let mut open_acked = false;
        let mut last_err = None;
        for _ in 0..2 {
            if let Err(err) = control.send_frame(&open_frame, CONTROL_SEND_TIMEOUT).await {
                last_err = Some(err);
                continue;
            }
            match control
                .wait_for_ack(
                    CONTROL_ACK_TIMEOUT,
                    |f| matches!(f, ControlFrame::PaidRoutePaymentAck { id } if id == &open_id),
                )
                .await
            {
                Ok(_) => {
                    open_acked = true;
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        if !open_acked {
            control.shutdown().await;
            let _ = endpoint.shutdown().await;
            return Err(last_err.unwrap_or_else(|| {
                ExitError::Control("channel_open was not acknowledged by exit".into())
            }));
        }
        if let Some(store) = &options.reclaim_store {
            let _ = store.upsert(channel.reclaim_record(initial_sat, None));
        }

        // 4. Send `paid_route_session_open` (version "5") and await `paid_route_session_open_ack`.
        let session_frame = ControlFrame::PaidRouteSessionOpen {
            open: PaidRouteSessionOpen {
                version: "5".into(),
                service_id: offer.offer_id.clone(),
                lease_id: lease_id.clone(),
                channel_id: channel.channel_id.clone(),
                seller_npub: offer.seller_npub.clone(),
                buyer_tunnel_ip: format!("{local_ip}/32"),
                expires_at_unix: channel.params.expiry_timestamp,
            },
        };
        let mut session_acked = false;
        for _ in 0..2 {
            if let Err(err) = control
                .send_frame(&session_frame, CONTROL_SEND_TIMEOUT)
                .await
            {
                last_err = Some(err);
                continue;
            }
            match control
                .wait_for_ack(CONTROL_ACK_TIMEOUT, |f| {
                    matches!(f, ControlFrame::PaidRouteSessionOpenAck { lease_id: lid } if lid == &lease_id)
                })
                .await
            {
                Ok(_) => {
                    session_acked = true;
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        if !session_acked {
            control.shutdown().await;
            let _ = endpoint.shutdown().await;
            return Err(last_err.unwrap_or_else(|| {
                ExitError::Control("paid_route_session_open was not acknowledged".into())
            }));
        }

        let (rx_tx, rx_rx) = mpsc::channel::<Vec<u8>>(512);
        let tunnel = Arc::new(Self {
            offer,
            seller_peer,
            buyer_npub,
            local_ip,
            lease_id,
            endpoint: endpoint.clone(),
            control,
            channel,
            reclaim_store: options.reclaim_store,
            on_near_capacity: options.on_near_capacity,
            connected: AtomicBool::new(true),
            near_capacity_fired: AtomicBool::new(false),
            payment_in_flight: AtomicBool::new(false),
            tx_bytes: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
            tx_packets: AtomicU64::new(0),
            rx_packets: AtomicU64::new(0),
            paid_sat: AtomicU64::new(initial_sat),
            rx_slot: Mutex::new(Some(rx_rx)),
            rx_task: Mutex::new(None),
        });

        // Background receiver draining FSP_MSG_ENDPOINT_DATA (`recv_batch_into`).
        let weak = Arc::downgrade(&tunnel);
        let rx_handle = tokio::spawn(async move {
            let mut batch: Vec<FipsEndpointMessage> = Vec::with_capacity(32);
            loop {
                batch.clear();
                let count = match endpoint.recv_batch_into(&mut batch, 32).await {
                    Some(n) if n > 0 => n,
                    _ => break,
                };
                let Some(this) = weak.upgrade() else {
                    break;
                };
                for msg in batch.drain(..count) {
                    if msg.source_peer != this.seller_peer {
                        continue;
                    }
                    let payload = msg.data.as_slice();
                    if is_control_frame_bytes(payload) {
                        if let Ok(ControlFrame::Ping {
                            network_id,
                            sent_at,
                        }) = decode_control_frame(payload)
                        {
                            let pong = ControlFrame::Pong {
                                network_id,
                                sent_at,
                                replied_at: now_unix_sec(),
                            };
                            if let Ok(encoded) = encode_control_frame(&pong) {
                                let _ = this
                                    .endpoint
                                    .send_batch_to_peer(this.seller_peer, vec![encoded])
                                    .await;
                            }
                        }
                        continue;
                    }
                    if payload.len() >= 20 && (payload[0] >> 4) == 4 {
                        this.rx_bytes
                            .fetch_add(payload.len() as u64, Ordering::Relaxed);
                        this.rx_packets.fetch_add(1, Ordering::Relaxed);
                        let _ = rx_tx.try_send(payload.to_vec());
                        this.maybe_top_up_payment();
                    }
                }
            }
            if let Some(this) = weak.upgrade() {
                this.connected.store(false, Ordering::Relaxed);
            }
        });
        *tunnel.rx_task.lock().unwrap() = Some(rx_handle);

        Ok(tunnel)
    }

    fn maybe_top_up_payment(self: &Arc<Self>) {
        if !self.connected.load(Ordering::Relaxed) {
            return;
        }
        let delivered =
            self.tx_bytes.load(Ordering::Relaxed) + self.rx_bytes.load(Ordering::Relaxed);
        let due_msat = price_due_msat(
            delivered,
            self.offer.free_probe_units,
            self.offer.price_msat_per_gb,
        );
        // Proactively renew at 50% traffic credit consumed OR <= 60s before the 12h collection cutoff.
        if channel_needs_renewal(
            self.channel.params.setup_timestamp,
            self.channel.params.expiry_timestamp,
            self.channel.params.capacity,
            self.offer.price_msat_per_gb,
            self.offer.free_probe_units,
            delivered,
            now_unix_sec(),
        ) {
            self.fire_near_capacity();
        }
        let paid = self.paid_sat.load(Ordering::Relaxed);
        if due_msat.saturating_add(250) < paid.saturating_mul(1000) {
            return;
        }
        let capacity = self.channel.params.capacity;
        if paid >= capacity {
            self.fire_near_capacity();
            return;
        }
        if self
            .payment_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let target_sat = capacity.min(
            paid.saturating_add(1)
                .max(due_msat.saturating_add(500).div_ceil(1000)),
        );
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let res = this
                .send_balance_update(delivered, due_msat, target_sat)
                .await;
            this.payment_in_flight.store(false, Ordering::SeqCst);
            if res.is_ok() && this.paid_sat.load(Ordering::Relaxed) >= this.channel.params.capacity
            {
                this.fire_near_capacity();
            }
        });
    }

    fn fire_near_capacity(&self) {
        if self
            .near_capacity_fired
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            if let Some(cb) = &self.on_near_capacity {
                cb();
            }
        }
    }

    async fn send_balance_update(
        &self,
        delivered_units: u64,
        amount_due_msat: u64,
        target_sat: u64,
    ) -> Result<()> {
        let commitment = self.channel.sign_commitment(target_sat)?;
        let env = PaidRoutePaymentEnvelope {
            version: 1,
            service_id: self.offer.offer_id.clone(),
            lease_id: self.lease_id.clone(),
            buyer: self.buyer_npub.clone(),
            seller: self.offer.seller_npub.clone(),
            sent_at_unix: now_unix_sec(),
            payload: PaidRoutePaymentPayload::BalanceUpdate {
                delivered_units,
                amount_due_msat,
                paid_msat: target_sat * 1000,
                payment: SpilmanPaymentProof {
                    channel_id: self.channel.channel_id.clone(),
                    balance: target_sat,
                    signature: commitment.signature,
                    params: None,
                    funding_proofs: None,
                },
            },
        };
        let id = payment_envelope_id(&env)?;
        let frame = ControlFrame::PaidRoutePayment { id, envelope: env };
        self.control
            .send_frame(&frame, PAYMENT_UPDATE_TIMEOUT)
            .await?;
        self.paid_sat.store(target_sat, Ordering::Relaxed);
        if let Some(store) = &self.reclaim_store {
            let _ = store.upsert(self.channel.reclaim_record(target_sat, None));
        }
        Ok(())
    }
}

#[async_trait]
impl IpPacketTunnel for NostrVpnExitTunnel {
    fn local_ip(&self) -> Ipv4Addr {
        self.local_ip
    }

    fn mtu(&self) -> u16 {
        MESH_TUNNEL_MTU
    }

    fn stats(&self) -> ExitTunnelStats {
        ExitTunnelStats {
            connected: self.connected.load(Ordering::Relaxed),
            seller_pubkey: self.offer.seller_pubkey.clone(),
            seller_npub: self.offer.seller_npub.clone(),
            country: self.offer.country.clone(),
            price_msat_per_gb: self.offer.price_msat_per_gb,
            tx_bytes: self.tx_bytes.load(Ordering::Relaxed),
            rx_bytes: self.rx_bytes.load(Ordering::Relaxed),
            tx_packets: self.tx_packets.load(Ordering::Relaxed),
            rx_packets: self.rx_packets.load(Ordering::Relaxed),
            paid_sat: self.paid_sat.load(Ordering::Relaxed),
            capacity_sat: self.channel.params.capacity,
            exit_count: 1,
        }
    }

    async fn send_ipv4(&self, packet: Vec<u8>) -> Result<()> {
        if !self.connected.load(Ordering::Relaxed) {
            return Err(ExitError::Closed);
        }
        let len = packet.len() as u64;
        self.endpoint
            .send_batch_to_peer(self.seller_peer, vec![packet])
            .await
            .map_err(|e| ExitError::Fips(format!("FIPS send_batch_to_peer failed: {e}")))?;
        self.tx_bytes.fetch_add(len, Ordering::Relaxed);
        self.tx_packets.fetch_add(1, Ordering::Relaxed);
        // Trigger proactive top-up if approaching paid threshold (requires Arc; handled in close & rx,
        // and we also check synchronously here by spawning if needed via control).
        let delivered =
            self.tx_bytes.load(Ordering::Relaxed) + self.rx_bytes.load(Ordering::Relaxed);
        let due_msat = price_due_msat(
            delivered,
            self.offer.free_probe_units,
            self.offer.price_msat_per_gb,
        );
        let paid = self.paid_sat.load(Ordering::Relaxed);
        if due_msat.saturating_add(250) >= paid.saturating_mul(1000) {
            let capacity = self.channel.params.capacity;
            if paid >= capacity {
                self.fire_near_capacity();
            } else if self
                .payment_in_flight
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                let target_sat = capacity.min(
                    paid.saturating_add(1)
                        .max(due_msat.saturating_add(500).div_ceil(1000)),
                );
                let _ = self
                    .send_balance_update(delivered, due_msat, target_sat)
                    .await;
                self.payment_in_flight.store(false, Ordering::SeqCst);
                if self.paid_sat.load(Ordering::Relaxed) >= capacity {
                    self.fire_near_capacity();
                }
            }
        }
        Ok(())
    }

    fn take_rx(&self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.rx_slot.lock().unwrap().take()
    }

    async fn close(&self) -> Result<()> {
        if !self.connected.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        let delivered =
            self.tx_bytes.load(Ordering::Relaxed) + self.rx_bytes.load(Ordering::Relaxed);
        let due_msat = price_due_msat(
            delivered,
            self.offer.free_probe_units,
            self.offer.price_msat_per_gb,
        );
        let paid = self.paid_sat.load(Ordering::Relaxed);
        let capacity = self.channel.params.capacity;
        let final_sat = capacity.min(paid.max(1).max(due_msat.div_ceil(1000)));

        if let Ok(commitment) = self.channel.sign_commitment(final_sat) {
            let env = PaidRoutePaymentEnvelope {
                version: 1,
                service_id: self.offer.offer_id.clone(),
                lease_id: self.lease_id.clone(),
                buyer: self.buyer_npub.clone(),
                seller: self.offer.seller_npub.clone(),
                sent_at_unix: now_unix_sec(),
                payload: PaidRoutePaymentPayload::CooperativeClose {
                    final_paid_msat: final_sat * 1000,
                    payment: SpilmanPaymentProof {
                        channel_id: self.channel.channel_id.clone(),
                        balance: final_sat,
                        signature: commitment.signature,
                        params: None,
                        funding_proofs: None,
                    },
                },
            };
            if let Ok(id) = payment_envelope_id(&env) {
                let frame = ControlFrame::PaidRoutePayment { id, envelope: env };
                let _ = self
                    .control
                    .send_frame(&frame, COOPERATIVE_CLOSE_TIMEOUT)
                    .await;
            }
        }
        self.paid_sat.store(final_sat, Ordering::Relaxed);

        if let Some(store) = &self.reclaim_store {
            if final_sat < capacity {
                let _ = store.upsert(self.channel.reclaim_record(final_sat, Some(now_unix_sec())));
            } else {
                let _ = store.remove(&self.channel.channel_id);
            }
        }

        self.control.shutdown().await;
        if let Some(task) = self.rx_task.lock().unwrap().take() {
            task.abort();
        }
        let _ = self.endpoint.shutdown().await;
        Ok(())
    }
}

/// Reclaim unspent Spilman sender change or refund expired unsettled channels from `store`.
pub async fn reclaim_pending_spilman_channels<F, Fut>(
    store: &FileReclaimStore,
    min_close_age_secs: u64,
    mut deliver: F,
) -> Result<u64>
where
    F: FnMut(String, u64, String) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let records = store.load()?;
    if records.is_empty() {
        return Ok(0);
    }
    let now_sec = now_unix_sec();
    let mut total_reclaimed = 0u64;

    for rec in records {
        let is_closed = rec.closed_at.is_some_and(|t| t > 0);
        let routing_cutoff =
            channel_routing_expires_at_unix(rec.setup_timestamp, rec.expiry_timestamp);
        let is_past_collection = routing_cutoff > 0 && now_sec >= routing_cutoff;
        let is_expired = now_sec > rec.expiry_timestamp;
        if !is_closed && !is_past_collection && !is_expired {
            continue;
        }
        if is_closed && !is_expired && !is_past_collection {
            let closed_at = rec.closed_at.unwrap_or(0);
            if now_sec.saturating_sub(closed_at) < min_close_age_secs {
                continue;
            }
        }

        match reclaim_spilman_sender_change(&rec).await {
            Ok(ReclaimStatus::Reclaimed { token, amount_sat }) if amount_sat > 0 => {
                if deliver(token, amount_sat, rec.mint_url.clone())
                    .await
                    .is_ok()
                {
                    total_reclaimed = total_reclaimed.saturating_add(amount_sat);
                    let _ = store.remove(&rec.channel_id);
                }
                continue;
            }
            Ok(ReclaimStatus::NothingToReclaim | ReclaimStatus::AlreadySpent) => {
                let _ = store.remove(&rec.channel_id);
                continue;
            }
            _ => {}
        }

        if is_expired {
            match refund_expired_spilman_channel(&rec).await {
                Ok(ReclaimStatus::Reclaimed { token, amount_sat }) if amount_sat > 0 => {
                    if deliver(token, amount_sat, rec.mint_url.clone())
                        .await
                        .is_ok()
                    {
                        total_reclaimed = total_reclaimed.saturating_add(amount_sat);
                        let _ = store.remove(&rec.channel_id);
                    }
                }
                Ok(ReclaimStatus::NothingToReclaim | ReclaimStatus::AlreadySpent) => {
                    let _ = store.remove(&rec.channel_id);
                }
                _ => {
                    if now_sec.saturating_sub(rec.expiry_timestamp) > 7 * 86_400 {
                        let _ = store.remove(&rec.channel_id);
                    }
                }
            }
        }
    }
    Ok(total_reclaimed)
}
