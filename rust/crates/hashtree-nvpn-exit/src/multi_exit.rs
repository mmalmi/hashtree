//! Multi-exit userspace pooling, TCP failover, UDP `(dst_ip, dst_port)` pinning,
//! country-diverse secondary leg opening, and seamless Spilman capacity rollover.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::discovery::{
    discover_paid_exit_market, normalize_seller_pubkey, rank_automatic_exit_offers, PaidExitOffer,
    AUTO_EXIT_MAX_PRICE_MSAT_PER_GB, LEG_COOLDOWN_MS,
};
use crate::net_stack::{
    http_request_over_transport, HttpResponse, NetTransport, SharedNetStack, TcpStreamHandle,
    UdpSocketHandle,
};
use crate::spilman::FileReclaimStore;
use crate::tunnel::{
    CashuFunder, ExitTunnelStats, IpPacketTunnel, NostrVpnExitTunnel, OpenExitTunnelOptions,
};
use crate::{ExitError, Result};

pub const DEFAULT_AUTO_MULTI_EXITS: usize = 2;
pub const MAX_MANUAL_MULTI_EXITS: usize = 4;
const MAX_UDP_DEST_PINS: usize = 1_024;
const LEG_OPEN_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone)]
struct ExitLeg {
    id: String,
    stack: SharedNetStack,
    failures: usize,
    active_tcp: usize,
    last_rx_packets: u64,
    disposed: bool,
}

impl ExitLeg {
    fn refresh_health(&mut self) -> bool {
        if self.disposed {
            return false;
        }
        let st = self.stack.tunnel().stats();
        if !st.connected {
            return false;
        }
        if st.rx_packets > self.last_rx_packets {
            self.last_rx_packets = st.rx_packets;
            self.failures = 0;
        }
        true
    }
}

/// Multiplexes TCP, UDP, DNS, and HTTP across 1..N concurrent Nostr VPN exit legs.
pub struct MultiExitNetStack {
    legs: Mutex<Vec<ExitLeg>>,
    rr_cursor: AtomicUsize,
    closed: AtomicBool,
}

impl MultiExitNetStack {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            legs: Mutex::new(Vec::new()),
            rr_cursor: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        })
    }

    pub fn add_exit(&self, tunnel: Arc<dyn IpPacketTunnel>, offer: PaidExitOffer) -> String {
        let id = format!("{}:{}", offer.seller_pubkey, offer.offer_id);
        let stack = SharedNetStack::new(tunnel);
        let mut legs = self.legs.lock().unwrap();
        if let Some(existing) = legs.iter_mut().find(|l| l.id == id) {
            existing.disposed = true;
        }
        legs.retain(|l| !l.disposed);
        legs.push(ExitLeg {
            id: id.clone(),
            stack,
            failures: 0,
            active_tcp: 0,
            last_rx_packets: 0,
            disposed: false,
        });
        id
    }

    pub async fn remove_exit(&self, leg_id: &str) {
        let removed = {
            let mut legs = self.legs.lock().unwrap();
            let mut found = None;
            legs.retain(|l| {
                if l.id == leg_id {
                    found = Some(l.stack.clone());
                    false
                } else {
                    true
                }
            });
            found
        };
        if let Some(stack) = removed {
            stack.close().await;
        }
    }

    pub fn leg_count(&self) -> usize {
        let mut legs = self.legs.lock().unwrap();
        let mut count = 0usize;
        for l in legs.iter_mut() {
            if l.refresh_health() {
                count += 1;
            }
        }
        count
    }

    pub fn aggregated_stats(&self) -> ExitTunnelStats {
        let legs = self.legs.lock().unwrap();
        let mut out = ExitTunnelStats::default();
        let mut countries: Vec<String> = Vec::new();
        let mut min_price: Option<u64> = None;
        for leg in legs.iter() {
            if leg.disposed {
                continue;
            }
            let st = leg.stack.tunnel().stats();
            out.connected |= st.connected;
            out.exit_count = out.exit_count.saturating_add(1);
            out.tx_bytes = out.tx_bytes.saturating_add(st.tx_bytes);
            out.rx_bytes = out.rx_bytes.saturating_add(st.rx_bytes);
            out.tx_packets = out.tx_packets.saturating_add(st.tx_packets);
            out.rx_packets = out.rx_packets.saturating_add(st.rx_packets);
            out.paid_sat = out.paid_sat.saturating_add(st.paid_sat);
            out.capacity_sat = out.capacity_sat.saturating_add(st.capacity_sat);
            if out.seller_pubkey.is_empty() {
                out.seller_pubkey = st.seller_pubkey;
                out.seller_npub = st.seller_npub;
            }
            if let Some(c) = st.country {
                if !c.is_empty() && !countries.contains(&c) && countries.len() < 3 {
                    countries.push(c);
                }
            }
            if st.price_msat_per_gb > 0 {
                min_price =
                    Some(min_price.map_or(st.price_msat_per_gb, |p| p.min(st.price_msat_per_gb)));
            }
        }
        if !countries.is_empty() {
            out.country = Some(countries.join(" + "));
        }
        out.price_msat_per_gb = min_price.unwrap_or(0);
        out
    }

    fn usable_legs_snapshot(&self) -> Vec<(String, SharedNetStack, usize, usize)> {
        let mut legs = self.legs.lock().unwrap();
        let mut healthy = Vec::new();
        let mut fallback = Vec::new();
        for leg in legs.iter_mut() {
            if !leg.refresh_health() {
                continue;
            }
            let item = (
                leg.id.clone(),
                leg.stack.clone(),
                leg.failures,
                leg.active_tcp,
            );
            if leg.failures < 3 {
                healthy.push(item);
            } else {
                fallback.push(item);
            }
        }
        if !healthy.is_empty() {
            healthy
        } else {
            fallback
        }
    }

    fn pick_leg(&self, exclude_id: Option<&str>) -> Option<(String, SharedNetStack)> {
        let candidates: Vec<_> = self
            .usable_legs_snapshot()
            .into_iter()
            .filter(|(id, _, _, _)| exclude_id != Some(id.as_str()))
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let n = candidates.len();
        let start = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % n;
        let mut best_idx = start;
        let mut best_score = (candidates[start].2, candidates[start].3);
        for off in 1..n {
            let idx = (start + off) % n;
            let score = (candidates[idx].2, candidates[idx].3);
            if score < best_score {
                best_score = score;
                best_idx = idx;
            }
        }
        let chosen_id = candidates[best_idx].0.clone();
        let chosen_stack = candidates[best_idx].1.clone();
        Some((chosen_id, chosen_stack))
    }

    fn record_tcp_open(&self, leg_id: &str) {
        if let Some(leg) = self
            .legs
            .lock()
            .unwrap()
            .iter_mut()
            .find(|l| l.id == leg_id)
        {
            leg.active_tcp = leg.active_tcp.saturating_add(1);
        }
    }

    fn record_tcp_close(&self, leg_id: &str) {
        if let Some(leg) = self
            .legs
            .lock()
            .unwrap()
            .iter_mut()
            .find(|l| l.id == leg_id)
        {
            leg.active_tcp = leg.active_tcp.saturating_sub(1);
        }
    }

    fn record_failure(&self, leg_id: &str) {
        if let Some(leg) = self
            .legs
            .lock()
            .unwrap()
            .iter_mut()
            .find(|l| l.id == leg_id)
        {
            leg.failures = leg.failures.saturating_add(1);
        }
    }

    fn reset_failure(&self, leg_id: &str) {
        if let Some(leg) = self
            .legs
            .lock()
            .unwrap()
            .iter_mut()
            .find(|l| l.id == leg_id)
        {
            leg.failures = 0;
        }
    }
}

struct TrackedTcpStream {
    pool: Arc<MultiExitNetStack>,
    leg_id: String,
    inner: Arc<dyn TcpStreamHandle>,
    released: AtomicBool,
}

impl TrackedTcpStream {
    fn release(&self) {
        if !self.released.swap(true, Ordering::SeqCst) {
            self.pool.record_tcp_close(&self.leg_id);
        }
    }
}

impl Drop for TrackedTcpStream {
    fn drop(&mut self) {
        self.release();
    }
}

#[async_trait]
impl TcpStreamHandle for TrackedTcpStream {
    async fn read(&self, max_bytes: usize) -> Result<Vec<u8>> {
        self.inner.read(max_bytes).await
    }

    async fn write_all(&self, data: &[u8]) -> Result<()> {
        self.inner.write_all(data).await
    }

    async fn close(&self) {
        self.inner.close().await;
        self.release();
    }

    fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
}

struct MultiExitUdpSocket {
    pool: Arc<MultiExitNetStack>,
    leg_sockets: tokio::sync::Mutex<HashMap<String, (Arc<dyn UdpSocketHandle>, JoinHandle<()>)>>,
    dest_pin: Mutex<HashMap<(Ipv4Addr, u16), String>>,
    dest_order: Mutex<VecDeque<(Ipv4Addr, u16)>>,
    rx_tx: mpsc::Sender<(Ipv4Addr, u16, Vec<u8>)>,
    rx: tokio::sync::Mutex<mpsc::Receiver<(Ipv4Addr, u16, Vec<u8>)>>,
    closed: AtomicBool,
}

impl MultiExitUdpSocket {
    async fn sync_legs(&self) -> Result<()> {
        let usable = self.pool.usable_legs_snapshot();
        let active_ids: HashSet<String> = usable.iter().map(|(id, _, _, _)| id.clone()).collect();
        let mut map = self.leg_sockets.lock().await;

        // Detach removed legs and drop their destination pins.
        let stale: Vec<String> = map
            .keys()
            .filter(|id| !active_ids.contains(*id))
            .cloned()
            .collect();
        for id in stale {
            if let Some((sock, task)) = map.remove(&id) {
                task.abort();
                sock.close().await;
            }
            self.dest_pin.lock().unwrap().retain(|_, leg| leg != &id);
        }

        // Attach new legs.
        for (id, stack, _, _) in usable {
            if map.contains_key(&id) {
                continue;
            }
            if let Ok(sock) = stack.create_udp_socket().await {
                let tx = self.rx_tx.clone();
                let pool = self.pool.clone();
                let leg_id = id.clone();
                let sock_rx = sock.clone();
                let task = tokio::spawn(async move {
                    loop {
                        match sock_rx.recv_from(Duration::from_secs(30)).await {
                            Ok(pkt) => {
                                pool.reset_failure(&leg_id);
                                if tx.try_send(pkt).is_err() && tx.is_closed() {
                                    break;
                                }
                            }
                            Err(ExitError::Timeout(_)) => continue,
                            Err(_) => break,
                        }
                    }
                });
                map.insert(id, (sock, task));
            }
        }
        Ok(())
    }
}

#[async_trait]
impl UdpSocketHandle for MultiExitUdpSocket {
    async fn send_to(&self, dst_ip: Ipv4Addr, dst_port: u16, data: &[u8]) -> Result<()> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(ExitError::Closed);
        }
        self.sync_legs().await?;

        let key = (dst_ip, dst_port);
        let pinned_id = self.dest_pin.lock().unwrap().get(&key).cloned();
        let chosen_sock = {
            let map = self.leg_sockets.lock().await;
            if let Some(id) = pinned_id.as_deref() {
                map.get(id).map(|(s, _)| (id.to_string(), s.clone()))
            } else {
                None
            }
        };

        let (leg_id, sock) = match chosen_sock {
            Some(pair) => pair,
            None => {
                let Some((id, _)) = self.pool.pick_leg(None) else {
                    return Err(ExitError::Network("no active exit leg for UDP send".into()));
                };
                let sock = {
                    let map = self.leg_sockets.lock().await;
                    map.get(&id).map(|(s, _)| s.clone())
                }
                .ok_or_else(|| {
                    ExitError::Network("selected exit leg UDP socket unavailable".into())
                })?;
                {
                    let mut pins = self.dest_pin.lock().unwrap();
                    let mut order = self.dest_order.lock().unwrap();
                    if pins.insert(key, id.clone()).is_none() {
                        order.push_back(key);
                        while order.len() > MAX_UDP_DEST_PINS {
                            if let Some(old) = order.pop_front() {
                                pins.remove(&old);
                            }
                        }
                    }
                }
                (id, sock)
            }
        };

        if let Err(err) = sock.send_to(dst_ip, dst_port, data).await {
            self.pool.record_failure(&leg_id);
            self.dest_pin.lock().unwrap().remove(&key);
            return Err(err);
        }
        Ok(())
    }

    async fn recv_from(&self, timeout: Duration) -> Result<(Ipv4Addr, u16, Vec<u8>)> {
        let mut rx = self.rx.lock().await;
        match tokio::time::timeout(timeout, rx.recv()).await {
            Ok(Some(pkt)) => Ok(pkt),
            Ok(None) => Err(ExitError::Closed),
            Err(_) => Err(ExitError::Timeout("MultiExit UDP recv timed out".into())),
        }
    }

    async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut map = self.leg_sockets.lock().await;
        for (_, (sock, task)) in map.drain() {
            task.abort();
            sock.close().await;
        }
    }
}

#[async_trait]
impl NetTransport for MultiExitNetStack {
    async fn resolve_a(&self, host: &str) -> Result<Vec<Ipv4Addr>> {
        if let Ok(ip) = host.trim().parse::<Ipv4Addr>() {
            return Ok(vec![ip]);
        }
        let legs = self.usable_legs_snapshot();
        if legs.is_empty() {
            return Err(ExitError::Network("no connected exit legs for DNS".into()));
        }
        let mut last_err = None;
        for (id, stack, _, _) in legs {
            match stack.resolve_a(host).await {
                Ok(ips) if !ips.is_empty() => {
                    self.reset_failure(&id);
                    return Ok(ips);
                }
                Ok(_) => {}
                Err(e) => {
                    self.record_failure(&id);
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| ExitError::Network(format!("DNS failed for {host}"))))
    }

    async fn create_udp_socket(&self) -> Result<Arc<dyn UdpSocketHandle>> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(ExitError::Closed);
        }
        let (rx_tx, rx) = mpsc::channel(512);
        let sock = Arc::new(MultiExitUdpSocket {
            pool: self.clone_arc_fallback()?,
            leg_sockets: tokio::sync::Mutex::new(HashMap::new()),
            dest_pin: Mutex::new(HashMap::new()),
            dest_order: Mutex::new(VecDeque::new()),
            rx_tx,
            rx: tokio::sync::Mutex::new(rx),
            closed: AtomicBool::new(false),
        });
        sock.sync_legs().await?;
        Ok(sock)
    }

    async fn connect_tcp(
        &self,
        _dst_ip: Ipv4Addr,
        _dst_port: u16,
        _timeout: Duration,
    ) -> Result<Arc<dyn TcpStreamHandle>> {
        Err(ExitError::Invalid("use SharedMultiExitStack".into()))
    }

    async fn http_request(
        &self,
        url: &str,
        extra_headers: &[(String, String)],
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<HttpResponse> {
        let Some((primary_id, primary)) = self.pick_leg(None) else {
            return Err(ExitError::Network("no active exit legs for HTTP".into()));
        };
        match http_request_over_transport(&primary, url, extra_headers, timeout, max_bytes).await {
            Ok(resp) => {
                self.reset_failure(&primary_id);
                Ok(resp)
            }
            Err(err) => {
                self.record_failure(&primary_id);
                if let Some((backup_id, backup)) = self.pick_leg(Some(&primary_id)) {
                    let res = http_request_over_transport(
                        &backup,
                        url,
                        extra_headers,
                        timeout,
                        max_bytes,
                    )
                    .await;
                    if res.is_ok() {
                        self.reset_failure(&backup_id);
                    } else {
                        self.record_failure(&backup_id);
                    }
                    res
                } else {
                    Err(err)
                }
            }
        }
    }

    fn is_connected(&self) -> bool {
        !self.closed.load(Ordering::Relaxed) && self.leg_count() > 0
    }

    async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let stacks: Vec<SharedNetStack> = {
            let mut legs = self.legs.lock().unwrap();
            legs.drain(..).map(|l| l.stack).collect()
        };
        for s in stacks {
            s.close().await;
        }
    }
}

impl MultiExitNetStack {
    fn clone_arc_fallback(&self) -> Result<Arc<MultiExitNetStack>> {
        Err(ExitError::Invalid("use SharedMultiExitStack".into()))
    }
}

/// Arc-backed `MultiExitNetStack` implementing `NetTransport` cleanly without interior Arc tricks.
#[derive(Clone)]
pub struct SharedMultiExitStack {
    inner: Arc<MultiExitNetStack>,
}

impl SharedMultiExitStack {
    pub fn new() -> Self {
        Self {
            inner: MultiExitNetStack::new(),
        }
    }

    pub fn add_exit(&self, tunnel: Arc<dyn IpPacketTunnel>, offer: PaidExitOffer) -> String {
        self.inner.add_exit(tunnel, offer)
    }

    pub async fn remove_exit(&self, leg_id: &str) {
        self.inner.remove_exit(leg_id).await;
    }

    pub fn leg_count(&self) -> usize {
        self.inner.leg_count()
    }

    pub fn aggregated_stats(&self) -> ExitTunnelStats {
        self.inner.aggregated_stats()
    }
}

impl Default for SharedMultiExitStack {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl NetTransport for SharedMultiExitStack {
    async fn resolve_a(&self, host: &str) -> Result<Vec<Ipv4Addr>> {
        self.inner.resolve_a(host).await
    }

    async fn create_udp_socket(&self) -> Result<Arc<dyn UdpSocketHandle>> {
        if self.inner.closed.load(Ordering::Relaxed) {
            return Err(ExitError::Closed);
        }
        let (rx_tx, rx) = mpsc::channel(512);
        let sock = Arc::new(MultiExitUdpSocket {
            pool: Arc::clone(&self.inner),
            leg_sockets: tokio::sync::Mutex::new(HashMap::new()),
            dest_pin: Mutex::new(HashMap::new()),
            dest_order: Mutex::new(VecDeque::new()),
            rx_tx,
            rx: tokio::sync::Mutex::new(rx),
            closed: AtomicBool::new(false),
        });
        sock.sync_legs().await?;
        Ok(sock)
    }

    async fn connect_tcp(
        &self,
        dst_ip: Ipv4Addr,
        dst_port: u16,
        timeout: Duration,
    ) -> Result<Arc<dyn TcpStreamHandle>> {
        let Some((primary_id, primary)) = self.inner.pick_leg(None) else {
            return Err(ExitError::Network("no connected exit legs for TCP".into()));
        };
        self.inner.record_tcp_open(&primary_id);
        match primary.connect_tcp(dst_ip, dst_port, timeout).await {
            Ok(stream) => {
                self.inner.reset_failure(&primary_id);
                Ok(Arc::new(TrackedTcpStream {
                    pool: Arc::clone(&self.inner),
                    leg_id: primary_id,
                    inner: stream,
                    released: AtomicBool::new(false),
                }))
            }
            Err(err) => {
                self.inner.record_tcp_close(&primary_id);
                let msg = err.to_string().to_ascii_lowercase();
                if msg.contains("reset by peer") {
                    // Remote peer actively sent RST: proves exit routed both ways; don't demote or retry.
                    self.inner.reset_failure(&primary_id);
                    return Err(err);
                }
                self.inner.record_failure(&primary_id);
                if let Some((backup_id, backup)) = self.inner.pick_leg(Some(&primary_id)) {
                    let retry_timeout = Duration::from_millis(
                        ((timeout.as_millis() as f64) * 0.8).round().max(2500.0) as u64,
                    );
                    self.inner.record_tcp_open(&backup_id);
                    match backup.connect_tcp(dst_ip, dst_port, retry_timeout).await {
                        Ok(stream) => {
                            self.inner.reset_failure(&backup_id);
                            Ok(Arc::new(TrackedTcpStream {
                                pool: Arc::clone(&self.inner),
                                leg_id: backup_id,
                                inner: stream,
                                released: AtomicBool::new(false),
                            }))
                        }
                        Err(e2) => {
                            self.inner.record_tcp_close(&backup_id);
                            self.inner.record_failure(&backup_id);
                            Err(e2)
                        }
                    }
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn http_request(
        &self,
        url: &str,
        extra_headers: &[(String, String)],
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<HttpResponse> {
        self.inner
            .http_request(url, extra_headers, timeout, max_bytes)
            .await
    }

    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    async fn close(&self) {
        self.inner.close().await;
    }
}

// ---------------------------------------------------------------------------
// High-Level ExitSessionPool Orchestration (Discovery + Multi-Exit + Rollover)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct ExitSessionOptions {
    pub relays: Vec<String>,
    pub fips_ws_seeds: Vec<String>,
    pub preferred_sellers: Vec<String>,
    pub desired_exits: Option<usize>,
    pub max_price_msat_per_gb: u64,
    pub max_capacity_sat: Option<u64>,
    pub discovery_timeout: Duration,
    pub reclaim_store: Option<FileReclaimStore>,
}

impl Default for ExitSessionOptions {
    fn default() -> Self {
        Self {
            relays: Vec::new(),
            fips_ws_seeds: Vec::new(),
            preferred_sellers: Vec::new(),
            desired_exits: None,
            max_price_msat_per_gb: AUTO_EXIT_MAX_PRICE_MSAT_PER_GB,
            max_capacity_sat: None,
            discovery_timeout: Duration::from_secs(6),
            reclaim_store: None,
        }
    }
}

pub struct ExitSessionPool {
    stack: SharedMultiExitStack,
    bg_tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl ExitSessionPool {
    /// Discover live paid exits, open primary leg immediately, and spawn background
    /// opening of secondary diverse-country leg(s) + automatic capacity rollover.
    pub async fn connect(
        funder: Arc<dyn CashuFunder>,
        options: ExitSessionOptions,
    ) -> Result<Arc<Self>> {
        let market = discover_paid_exit_market(&options.relays, options.discovery_timeout).await?;
        if market.offers.is_empty() {
            return Err(ExitError::Network(
                "no live Nostr VPN paid exit offers (kind 37196) found on relays".into(),
            ));
        }

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let mut cooldowns: HashMap<String, u64> = HashMap::new();
        let ranked = rank_automatic_exit_offers(
            &market.offers,
            &market.ratings,
            &options.preferred_sellers,
            &cooldowns,
            now_ms,
            options.max_price_msat_per_gb,
        );

        let target_legs = if let Some(n) = options.desired_exits {
            n.clamp(1, MAX_MANUAL_MULTI_EXITS)
        } else if options.preferred_sellers.len() == 1 {
            1
        } else if options.preferred_sellers.len() > 1 {
            options.preferred_sellers.len().min(MAX_MANUAL_MULTI_EXITS)
        } else {
            DEFAULT_AUTO_MULTI_EXITS
        };

        let per_leg_cap = options
            .max_capacity_sat
            .unwrap_or(if target_legs > 1 { 8 } else { 16 })
            .max(1);

        let stack = SharedMultiExitStack::new();
        let pool = Arc::new(Self {
            stack: stack.clone(),
            bg_tasks: Mutex::new(Vec::new()),
        });

        let preferred_norm: HashSet<String> = options
            .preferred_sellers
            .iter()
            .filter_map(|s| normalize_seller_pubkey(s))
            .collect();

        let mut primary_offer: Option<PaidExitOffer> = None;
        let mut tried_sellers: HashSet<String> = HashSet::new();
        let mut transport_failures = 0usize;
        let mut unfunded_mints: HashSet<String> = HashSet::new();
        let mut attempt_errors: Vec<String> = Vec::new();

        for offer in &ranked {
            if !preferred_norm.is_empty()
                && !preferred_norm.contains(&offer.seller_pubkey)
                && ranked
                    .iter()
                    .any(|o| preferred_norm.contains(&o.seller_pubkey))
            {
                continue;
            }
            if offer
                .accepted_mints
                .iter()
                .all(|m| unfunded_mints.contains(m))
            {
                continue;
            }
            if transport_failures >= 4 {
                break;
            }

            tried_sellers.insert(offer.seller_pubkey.clone());
            let leg_cap = split_leg_cap(
                per_leg_cap,
                funder.available_balance_sat(offer).await,
                target_legs,
            );
            let leg_id_preview = format!("{}:{}", offer.seller_pubkey, offer.offer_id);
            let rollover_cb = Self::make_rollover_callback(
                Arc::downgrade(&pool),
                funder.clone(),
                offer.clone(),
                leg_id_preview,
                options.clone(),
                per_leg_cap,
            );
            let open_opts = OpenExitTunnelOptions {
                fips_ws_seeds: options.fips_ws_seeds.clone(),
                max_capacity_sat: leg_cap,
                reclaim_store: options.reclaim_store.clone(),
                on_near_capacity: Some(rollover_cb),
            };
            match tokio::time::timeout(
                LEG_OPEN_TIMEOUT,
                NostrVpnExitTunnel::open(offer.clone(), funder.as_ref(), open_opts),
            )
            .await
            {
                Ok(Ok(tunnel)) => {
                    stack.add_exit(tunnel, offer.clone());
                    primary_offer = Some(offer.clone());
                    break;
                }
                Ok(Err(ExitError::Funding(msg))) => {
                    for m in &offer.accepted_mints {
                        unfunded_mints.insert(m.clone());
                    }
                    attempt_errors.push(format!("{}: {msg}", offer.seller_npub));
                }
                Ok(Err(err)) => {
                    transport_failures += 1;
                    cooldowns.insert(offer.seller_pubkey.clone(), now_ms + LEG_COOLDOWN_MS);
                    attempt_errors.push(format!("{}: {err}", offer.seller_npub));
                }
                Err(_) => {
                    transport_failures += 1;
                    cooldowns.insert(offer.seller_pubkey.clone(), now_ms + LEG_COOLDOWN_MS);
                    attempt_errors
                        .push(format!("{}: exit tunnel open timed out", offer.seller_npub));
                }
            }
        }

        let Some(primary) = primary_offer else {
            let detail = if attempt_errors.is_empty() {
                "failed to connect to any Nostr VPN exit".to_string()
            } else {
                format!(
                    "failed to connect to any Nostr VPN exit: {}",
                    attempt_errors.join("; ")
                )
            };
            return Err(ExitError::Network(detail));
        };

        // Background open secondary leg(s) (preferring distinct country from primary).
        if target_legs > 1 {
            let remaining =
                select_secondary_candidates(ranked, &primary, &tried_sellers, &preferred_norm);
            let weak_pool = Arc::downgrade(&pool);
            let bg_funder = funder.clone();
            let bg_opts = options.clone();
            let handle = tokio::spawn(async move {
                let mut opened = 1usize;
                let mut failures = 0usize;

                for offer in remaining {
                    if opened >= target_legs || failures >= 4 {
                        break;
                    }
                    let Some(pool_arc) = weak_pool.upgrade() else {
                        break;
                    };
                    if !pool_arc.stack.is_connected() {
                        break;
                    }
                    let remaining_legs = target_legs.saturating_sub(opened).max(1);
                    let leg_cap = split_leg_cap(
                        per_leg_cap,
                        bg_funder.available_balance_sat(&offer).await,
                        remaining_legs,
                    );
                    let leg_id_preview = format!("{}:{}", offer.seller_pubkey, offer.offer_id);
                    let rollover_cb = Self::make_rollover_callback(
                        Arc::downgrade(&pool_arc),
                        bg_funder.clone(),
                        offer.clone(),
                        leg_id_preview,
                        bg_opts.clone(),
                        per_leg_cap,
                    );
                    let open_opts = OpenExitTunnelOptions {
                        fips_ws_seeds: bg_opts.fips_ws_seeds.clone(),
                        max_capacity_sat: leg_cap,
                        reclaim_store: bg_opts.reclaim_store.clone(),
                        on_near_capacity: Some(rollover_cb),
                    };
                    match tokio::time::timeout(
                        LEG_OPEN_TIMEOUT,
                        NostrVpnExitTunnel::open(offer.clone(), bg_funder.as_ref(), open_opts),
                    )
                    .await
                    {
                        Ok(Ok(tunnel)) => {
                            pool_arc.stack.add_exit(tunnel, offer);
                            opened += 1;
                        }
                        Ok(Err(ExitError::Funding(_))) => continue,
                        _ => failures += 1,
                    }
                }
            });
            pool.bg_tasks.lock().unwrap().push(handle);
        }

        Ok(pool)
    }

    fn make_rollover_callback(
        weak_pool: std::sync::Weak<Self>,
        funder: Arc<dyn CashuFunder>,
        offer: PaidExitOffer,
        exhausted_leg_id: String,
        options: ExitSessionOptions,
        per_leg_cap: u64,
    ) -> crate::tunnel::NearCapacityCallback {
        Arc::new(move || {
            let weak = weak_pool.clone();
            let funder = funder.clone();
            let offer = offer.clone();
            let exhausted_id = exhausted_leg_id.clone();
            let opts = options.clone();
            tokio::spawn(async move {
                let Some(pool) = weak.upgrade() else { return };
                if !pool.stack.is_connected() {
                    return;
                }
                let next_cb = Self::make_rollover_callback(
                    Arc::downgrade(&pool),
                    funder.clone(),
                    offer.clone(),
                    exhausted_id.clone(),
                    opts.clone(),
                    per_leg_cap,
                );
                let open_opts = OpenExitTunnelOptions {
                    fips_ws_seeds: opts.fips_ws_seeds.clone(),
                    max_capacity_sat: per_leg_cap,
                    reclaim_store: opts.reclaim_store.clone(),
                    on_near_capacity: Some(next_cb),
                };
                if let Ok(Ok(replacement)) = tokio::time::timeout(
                    LEG_OPEN_TIMEOUT,
                    NostrVpnExitTunnel::open(offer.clone(), funder.as_ref(), open_opts),
                )
                .await
                {
                    pool.stack.remove_exit(&exhausted_id).await;
                    pool.stack.add_exit(replacement, offer);
                }
            });
        })
    }

    pub fn transport(&self) -> Arc<dyn NetTransport> {
        Arc::new(self.stack.clone())
    }

    pub fn stats(&self) -> ExitTunnelStats {
        self.stack.aggregated_stats()
    }

    pub async fn close(&self) {
        for task in self.bg_tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        self.stack.close().await;
    }
}

fn split_leg_cap(per_leg_cap: u64, available_sat: Option<u64>, remaining_legs: usize) -> u64 {
    let base = per_leg_cap.max(1);
    if remaining_legs <= 1 {
        return base;
    }
    match available_sat {
        Some(avail) if avail > 1 => base.min((avail / (remaining_legs as u64)).max(1)),
        _ => base,
    }
}

fn select_secondary_candidates(
    ranked: Vec<PaidExitOffer>,
    primary: &PaidExitOffer,
    tried_sellers: &HashSet<String>,
    preferred_norm: &HashSet<String>,
) -> Vec<PaidExitOffer> {
    let manual_multi = preferred_norm.len() > 1;
    let mut candidates: Vec<PaidExitOffer> = ranked
        .into_iter()
        .filter(|o| {
            if o.seller_pubkey == primary.seller_pubkey || tried_sellers.contains(&o.seller_pubkey)
            {
                return false;
            }
            if manual_multi && !preferred_norm.contains(&o.seller_pubkey) {
                return false;
            }
            true
        })
        .collect();
    // Prefer distinct country from primary exit first for geographic & NAT diversity.
    candidates.sort_by_key(|o| {
        let same = primary.country.is_some() && o.country == primary.country;
        if same {
            1u8
        } else {
            0u8
        }
    });
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    struct CountingMockTunnel {
        ip: Ipv4Addr,
        seller: String,
        country: Option<String>,
        tx_to_peer: mpsc::Sender<Vec<u8>>,
        rx_slot: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
        tx_packets: AtomicU64,
        rx_packets: AtomicU64,
        connected: AtomicBool,
    }

    impl CountingMockTunnel {
        fn new(
            ip: Ipv4Addr,
            seller: &str,
            country: &str,
        ) -> (Arc<Self>, mpsc::Receiver<Vec<u8>>, mpsc::Sender<Vec<u8>>) {
            let (tx_out, rx_out) = mpsc::channel(256);
            let (tx_in, rx_in) = mpsc::channel(256);
            let t = Arc::new(Self {
                ip,
                seller: seller.to_string(),
                country: Some(country.to_string()),
                tx_to_peer: tx_out,
                rx_slot: Mutex::new(Some(rx_in)),
                tx_packets: AtomicU64::new(0),
                rx_packets: AtomicU64::new(0),
                connected: AtomicBool::new(true),
            });
            (t, rx_out, tx_in)
        }
    }

    #[async_trait]
    impl IpPacketTunnel for CountingMockTunnel {
        fn local_ip(&self) -> Ipv4Addr {
            self.ip
        }
        fn mtu(&self) -> u16 {
            1150
        }
        fn stats(&self) -> ExitTunnelStats {
            ExitTunnelStats {
                connected: self.connected.load(Ordering::Relaxed),
                seller_pubkey: self.seller.clone(),
                seller_npub: self.seller.clone(),
                country: self.country.clone(),
                price_msat_per_gb: 10_000,
                tx_packets: self.tx_packets.load(Ordering::Relaxed),
                rx_packets: self.rx_packets.load(Ordering::Relaxed),
                ..Default::default()
            }
        }
        async fn send_ipv4(&self, packet: Vec<u8>) -> Result<()> {
            self.tx_packets.fetch_add(1, Ordering::Relaxed);
            self.tx_to_peer
                .send(packet)
                .await
                .map_err(|_| ExitError::Closed)
        }
        fn take_rx(&self) -> Option<mpsc::Receiver<Vec<u8>>> {
            self.rx_slot.lock().unwrap().take()
        }
        async fn close(&self) -> Result<()> {
            self.connected.store(false, Ordering::Relaxed);
            Ok(())
        }
    }

    fn dummy_offer(seller: &str, country: &str) -> PaidExitOffer {
        PaidExitOffer {
            event_id: "e".into(),
            offer_id: "exit-1".into(),
            seller_pubkey: seller.into(),
            seller_npub: seller.into(),
            receiver_pubkey: "02".to_string() + &"11".repeat(32),
            protocol_version: "5".into(),
            accepted_mints: vec!["https://mint.example".into()],
            price_msat_per_gb: 10_000,
            max_channel_capacity_sat: 16,
            channel_expiry_secs: 86_400,
            free_probe_units: 0,
            grace_units: 0,
            country: Some(country.into()),
            network_class: None,
            asn: None,
            latency_ms: None,
            fips_endpoints: vec![],
            created_at: 1_700_000_000,
            expires_at: 1_700_003_600,
        }
    }

    #[tokio::test]
    async fn multi_exit_udp_pins_destinations_and_aggregates_stats() {
        let ip1 = Ipv4Addr::new(10, 44, 20, 2);
        let ip2 = Ipv4Addr::new(10, 44, 20, 3);
        let (t1, mut rx1, _tx1) = CountingMockTunnel::new(ip1, "seller1", "DE");
        let (t2, mut rx2, _tx2) = CountingMockTunnel::new(ip2, "seller2", "US");

        let pool = SharedMultiExitStack::new();
        pool.add_exit(t1.clone(), dummy_offer("seller1", "DE"));
        pool.add_exit(t2.clone(), dummy_offer("seller2", "US"));
        assert_eq!(pool.leg_count(), 2);

        let stats = pool.aggregated_stats();
        assert_eq!(stats.country.as_deref(), Some("DE + US"));
        assert_eq!(stats.exit_count, 2);

        let sock = pool.create_udp_socket().await.unwrap();
        let dst_a = Ipv4Addr::new(93, 184, 216, 34);
        let dst_b = Ipv4Addr::new(198, 51, 100, 1);

        // Send 3 packets to dst_a: all 3 must stay pinned on the same exit leg.
        for _ in 0..3 {
            sock.send_to(dst_a, 1337, b"hello").await.unwrap();
        }
        // Send 1 packet to dst_b: round-robin picks the second exit leg.
        sock.send_to(dst_b, 6881, b"world").await.unwrap();

        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut c1 = 0usize;
        while rx1.try_recv().is_ok() {
            c1 += 1;
        }
        let mut c2 = 0usize;
        while rx2.try_recv().is_ok() {
            c2 += 1;
        }
        assert_eq!(c1 + c2, 4);
        assert!(
            (c1 == 3 && c2 == 1) || (c1 == 1 && c2 == 3),
            "expected destination pinning (3+1), got {c1}+{c2}"
        );
        sock.close().await;
        pool.close().await;
    }

    #[test]
    fn split_leg_cap_divides_small_balances_and_filters_manual_secondary_candidates() {
        assert_eq!(split_leg_cap(8, Some(6), 2), 3);
        assert_eq!(split_leg_cap(8, Some(20), 2), 8);
        assert_eq!(split_leg_cap(8, Some(3), 2), 1);
        assert_eq!(split_leg_cap(8, Some(1), 2), 8);
        assert_eq!(split_leg_cap(8, None, 2), 8);

        let a = dummy_offer("seller_a", "DE");
        let b = dummy_offer("seller_b", "DE");
        let c = dummy_offer("seller_c", "US");
        let d = dummy_offer("seller_d", "NL");

        // Auto mode skips primary + tried_sellers and sorts distinct country ahead of same country.
        let tried: HashSet<String> = ["seller_a".into(), "seller_d".into()].into_iter().collect();
        let auto = select_secondary_candidates(
            vec![a.clone(), b.clone(), c.clone(), d.clone()],
            &a,
            &tried,
            &HashSet::new(),
        );
        assert_eq!(
            auto.iter()
                .map(|o| o.seller_pubkey.as_str())
                .collect::<Vec<_>>(),
            vec!["seller_c", "seller_b"]
        );

        // Manual multi-exit mode restricts secondary candidates strictly to preferred_norm.
        let preferred: HashSet<String> =
            ["seller_a".into(), "seller_b".into()].into_iter().collect();
        let manual = select_secondary_candidates(
            vec![a.clone(), b.clone(), c.clone(), d.clone()],
            &a,
            &HashSet::new(),
            &preferred,
        );
        assert_eq!(
            manual
                .iter()
                .map(|o| o.seller_pubkey.as_str())
                .collect::<Vec<_>>(),
            vec!["seller_b"]
        );
    }
}
