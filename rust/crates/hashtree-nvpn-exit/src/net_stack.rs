//! Userspace IPv4 / TCP / UDP / DNS / HTTP/1.1 stack over an `IpPacketTunnel`, plus
//! `DirectNetTransport` (standard Tokio sockets) implementing the same `NetTransport` trait.
//!
//! TCP supports RFC 793 state machine, MSS 1100 (fits 1150B FIPS MTU), RFC 7323 Window Scaling
//! (shift 2 -> 262 KiB recv window), RFC 2018 SACK (up to 3 blocks), OOO reassembly (up to 256
//! segments), delayed ACK (25ms / 2 segments), RTT/RTO estimation, and polite RST for stale flows.

use std::collections::{HashMap, VecDeque};
use std::io::Read as _;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use flate2::read::GzDecoder;
use rand::Rng;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use url::Url;

use crate::tunnel::IpPacketTunnel;
use crate::{ExitError, Result};

pub const DEFAULT_TCP_MSS: u16 = 1_100;
const TCP_RCV_WSCALE: u8 = 2; // 4x -> up to 262,140 bytes
const MAX_TCP_RECV_WINDOW: u32 = 65_535 << TCP_RCV_WSCALE;
const MAX_OOO_SEGMENTS: usize = 256;
const MAX_TCP_RETRIES: u32 = 6;
const TCP_TICK_INTERVAL: Duration = Duration::from_millis(50);
const TCP_DELAYED_ACK_MS: u64 = 25;
const TCP_DUP_ACK_COOLDOWN_MS: u64 = 40;
const DNS_CACHE_TTL: Duration = Duration::from_secs(600);
const EPHEMERAL_MIN: u16 = 40_000;
const EPHEMERAL_MAX: u16 = 62_000;

const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_PSH: u8 = 0x08;
const TCP_ACK: u8 = 0x10;

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

/// Async TCP byte stream over either `NetStack` (nvpn exit) or direct Tokio TCP.
#[async_trait]
pub trait TcpStreamHandle: Send + Sync {
    async fn read(&self, max_bytes: usize) -> Result<Vec<u8>>;
    async fn write_all(&self, data: &[u8]) -> Result<()>;
    async fn close(&self);
    fn is_closed(&self) -> bool;
}

/// Async IPv4 UDP datagram socket over either `NetStack`, `MultiExitNetStack`, or direct Tokio UDP.
#[async_trait]
pub trait UdpSocketHandle: Send + Sync {
    async fn send_to(&self, dst_ip: Ipv4Addr, dst_port: u16, data: &[u8]) -> Result<()>;
    async fn recv_from(&self, timeout: Duration) -> Result<(Ipv4Addr, u16, Vec<u8>)>;
    async fn close(&self);
}

/// Unified network transport interface consumed by the pure-Rust BitTorrent engine and DHT.
#[async_trait]
pub trait NetTransport: Send + Sync {
    async fn resolve_a(&self, host: &str) -> Result<Vec<Ipv4Addr>>;
    async fn create_udp_socket(&self) -> Result<Arc<dyn UdpSocketHandle>>;
    async fn connect_tcp(
        &self,
        dst_ip: Ipv4Addr,
        dst_port: u16,
        timeout: Duration,
    ) -> Result<Arc<dyn TcpStreamHandle>>;
    async fn http_request(
        &self,
        url: &str,
        extra_headers: &[(String, String)],
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<HttpResponse>;
    fn is_connected(&self) -> bool;
    async fn close(&self);
}

// ---------------------------------------------------------------------------
// IPv4 / TCP / UDP Checksum & Packet Builders
// ---------------------------------------------------------------------------

fn ones_complement_sum(mut sum: u32, data: &[u8]) -> u32 {
    let mut chunks = data.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let Some(&rem) = chunks.remainder().first() {
        sum += (rem as u32) << 8;
    }
    sum
}

fn finish_checksum(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn ipv4_checksum(header: &[u8]) -> u16 {
    finish_checksum(ones_complement_sum(0, header))
}

fn transport_checksum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, segment: &[u8]) -> u16 {
    let mut sum = 0u32;
    sum = ones_complement_sum(sum, &src.octets());
    sum = ones_complement_sum(sum, &dst.octets());
    sum += proto as u32;
    sum += segment.len() as u32;
    sum = ones_complement_sum(sum, segment);
    finish_checksum(sum)
}

fn build_ipv4_packet(
    src: Ipv4Addr,
    dst: Ipv4Addr,
    proto: u8,
    ip_id: u16,
    payload: &[u8],
) -> Vec<u8> {
    let total_len = (20 + payload.len()) as u16;
    let mut pkt = vec![0u8; 20 + payload.len()];
    pkt[0] = 0x45;
    pkt[1] = 0x00;
    pkt[2..4].copy_from_slice(&total_len.to_be_bytes());
    pkt[4..6].copy_from_slice(&ip_id.to_be_bytes());
    pkt[6..8].copy_from_slice(&0x4000u16.to_be_bytes()); // Don't Fragment
    pkt[8] = 64; // TTL
    pkt[9] = proto;
    pkt[12..16].copy_from_slice(&src.octets());
    pkt[16..20].copy_from_slice(&dst.octets());
    let csum = ipv4_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&csum.to_be_bytes());
    pkt[20..].copy_from_slice(payload);
    pkt
}

fn build_udp_packet(
    src: Ipv4Addr,
    src_port: u16,
    dst: Ipv4Addr,
    dst_port: u16,
    ip_id: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = (8 + payload.len()) as u16;
    let mut seg = vec![0u8; 8 + payload.len()];
    seg[0..2].copy_from_slice(&src_port.to_be_bytes());
    seg[2..4].copy_from_slice(&dst_port.to_be_bytes());
    seg[4..6].copy_from_slice(&udp_len.to_be_bytes());
    seg[8..].copy_from_slice(payload);
    let mut csum = transport_checksum(src, dst, 17, &seg);
    if csum == 0 {
        csum = 0xffff;
    }
    seg[6..8].copy_from_slice(&csum.to_be_bytes());
    build_ipv4_packet(src, dst, 17, ip_id, &seg)
}

#[allow(clippy::too_many_arguments)]
fn build_tcp_packet(
    src: Ipv4Addr,
    src_port: u16,
    dst: Ipv4Addr,
    dst_port: u16,
    ip_id: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    options: &[u8],
    payload: &[u8],
) -> Vec<u8> {
    let opt_padded_len = (options.len() + 3) & !3;
    let hdr_len = 20 + opt_padded_len;
    let mut seg = vec![0u8; hdr_len + payload.len()];
    seg[0..2].copy_from_slice(&src_port.to_be_bytes());
    seg[2..4].copy_from_slice(&dst_port.to_be_bytes());
    seg[4..8].copy_from_slice(&seq.to_be_bytes());
    seg[8..12].copy_from_slice(&ack.to_be_bytes());
    seg[12] = ((hdr_len / 4) as u8) << 4;
    seg[13] = flags;
    seg[14..16].copy_from_slice(&window.to_be_bytes());
    seg[20..20 + options.len()].copy_from_slice(options);
    seg[hdr_len..].copy_from_slice(payload);
    let csum = transport_checksum(src, dst, 6, &seg);
    seg[16..18].copy_from_slice(&csum.to_be_bytes());
    build_ipv4_packet(src, dst, 6, ip_id, &seg)
}

fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

fn seq_gt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

fn seq_ge(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) >= 0
}

// ---------------------------------------------------------------------------
// Userspace TCP Connection State
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TcpState {
    SynSent,
    Established,
    FinWait,
    Closed,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct TcpConnKey {
    local_port: u16,
    remote_ip: Ipv4Addr,
    remote_port: u16,
}

struct SentSeg {
    seq: u32,
    flags: u8,
    data: Vec<u8>,
    sent_at: Instant,
    retries: u32,
    rto_ms: u64,
}

impl SentSeg {
    fn seq_len(&self) -> u32 {
        let mut n = self.data.len() as u32;
        if (self.flags & TCP_SYN) != 0 {
            n += 1;
        }
        if (self.flags & TCP_FIN) != 0 {
            n += 1;
        }
        n
    }
}

struct TcpConnInner {
    key: TcpConnKey,
    state: TcpState,
    snd_una: u32,
    snd_nxt: u32,
    rcv_nxt: u32,
    peer_wnd: u32,
    peer_wscale: u8,
    peer_mss: u16,
    peer_sack_permitted: bool,
    srtt_ms: f64,
    tx_queue: VecDeque<u8>,
    unacked: VecDeque<SentSeg>,
    ooo_segs: Vec<(u32, Vec<u8>)>,
    ooo_bytes: usize,
    peer_fin_seq: Option<u32>,
    unacked_in_order_segs: u32,
    delayed_ack_since: Option<Instant>,
    last_dup_ack: Option<Instant>,
    rx_buf: VecDeque<u8>,
    rx_notify: Arc<Notify>,
    connect_tx: Option<oneshot::Sender<Result<()>>>,
    error_reason: Option<String>,
    closed: bool,
}

impl TcpConnInner {
    fn new(key: TcpConnKey, isn: u32, connect_tx: oneshot::Sender<Result<()>>) -> Self {
        Self {
            key,
            state: TcpState::SynSent,
            snd_una: isn,
            snd_nxt: isn,
            rcv_nxt: 0,
            peer_wnd: 65_535,
            peer_wscale: 0,
            peer_mss: DEFAULT_TCP_MSS,
            peer_sack_permitted: false,
            srtt_ms: 350.0,
            tx_queue: VecDeque::new(),
            unacked: VecDeque::new(),
            ooo_segs: Vec::new(),
            ooo_bytes: 0,
            peer_fin_seq: None,
            unacked_in_order_segs: 0,
            delayed_ack_since: None,
            last_dup_ack: None,
            rx_buf: VecDeque::new(),
            rx_notify: Arc::new(Notify::new()),
            connect_tx: Some(connect_tx),
            error_reason: None,
            closed: false,
        }
    }

    fn advertised_window(&self) -> u16 {
        let used = self.ooo_bytes.saturating_add(self.rx_buf.len()) as u32;
        let avail = MAX_TCP_RECV_WINDOW.saturating_sub(used).max(4_096);
        if self.state == TcpState::SynSent {
            65_535
        } else {
            (avail >> TCP_RCV_WSCALE).min(65_535) as u16
        }
    }

    fn build_sack_options(&self) -> Vec<u8> {
        if !self.peer_sack_permitted || self.ooo_segs.is_empty() {
            return Vec::new();
        }
        // Merge contiguous OOO ranges and emit up to 3 SACK blocks (RFC 2018).
        let mut ranges: Vec<(u32, u32)> = self
            .ooo_segs
            .iter()
            .map(|(seq, data)| (*seq, seq.wrapping_add(data.len() as u32)))
            .collect();
        ranges.sort_by(|a, b| {
            if seq_lt(a.0, b.0) {
                std::cmp::Ordering::Less
            } else if a.0 == b.0 {
                std::cmp::Ordering::Equal
            } else {
                std::cmp::Ordering::Greater
            }
        });
        let mut merged: Vec<(u32, u32)> = Vec::new();
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut() {
                if seq_le(start, last.1) {
                    if seq_gt(end, last.1) {
                        last.1 = end;
                    }
                    continue;
                }
            }
            merged.push((start, end));
            if merged.len() >= 3 {
                break;
            }
        }
        if merged.is_empty() {
            return Vec::new();
        }
        let mut opts = Vec::with_capacity(2 + 2 + merged.len() * 8);
        opts.push(1); // NOP
        opts.push(1); // NOP
        opts.push(5); // SACK kind
        opts.push((2 + merged.len() * 8) as u8);
        for (l, r) in merged {
            opts.extend_from_slice(&l.to_be_bytes());
            opts.extend_from_slice(&r.to_be_bytes());
        }
        opts
    }

    fn insert_ooo(&mut self, mut seq: u32, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        // Trim anything already delivered before rcv_nxt
        if seq_lt(seq, self.rcv_nxt) {
            let skip = self.rcv_nxt.wrapping_sub(seq) as usize;
            if skip >= data.len() {
                return;
            }
            data = &data[skip..];
            seq = self.rcv_nxt;
        }
        if self.ooo_segs.len() >= MAX_OOO_SEGMENTS {
            return;
        }
        // Avoid exact duplicate start seq with >= len
        for (existing_seq, existing_data) in &mut self.ooo_segs {
            if *existing_seq == seq {
                if data.len() > existing_data.len() {
                    self.ooo_bytes += data.len() - existing_data.len();
                    *existing_data = data.to_vec();
                }
                return;
            }
        }
        self.ooo_bytes += data.len();
        self.ooo_segs.push((seq, data.to_vec()));
    }

    fn drain_ooo_into_rx(&mut self) -> bool {
        let mut advanced = false;
        loop {
            let mut progressed = false;
            let mut i = 0;
            while i < self.ooo_segs.len() {
                let (seq, _) = &self.ooo_segs[i];
                if seq_le(*seq, self.rcv_nxt) {
                    let (seg_seq, seg_data) = self.ooo_segs.swap_remove(i);
                    self.ooo_bytes = self.ooo_bytes.saturating_sub(seg_data.len());
                    let overlap = self.rcv_nxt.wrapping_sub(seg_seq) as usize;
                    if overlap < seg_data.len() {
                        let fresh = &seg_data[overlap..];
                        self.rx_buf.extend(fresh);
                        self.rcv_nxt = self.rcv_nxt.wrapping_add(fresh.len() as u32);
                        advanced = true;
                        progressed = true;
                    }
                } else {
                    i += 1;
                }
            }
            if !progressed {
                break;
            }
        }
        advanced
    }

    fn fail(&mut self, reason: String) {
        self.state = TcpState::Closed;
        self.closed = true;
        self.error_reason = Some(reason.clone());
        if let Some(tx) = self.connect_tx.take() {
            let _ = tx.send(Err(ExitError::Network(reason)));
        }
        self.rx_notify.notify_waiters();
    }
}

/// Userspace IPv4/TCP/UDP/DNS/HTTP stack running over a single `IpPacketTunnel`.
pub struct NetStack {
    tunnel: Arc<dyn IpPacketTunnel>,
    local_ip: Ipv4Addr,
    ip_id: AtomicU16,
    next_ephemeral: AtomicU16,
    udp_sockets: Mutex<HashMap<u16, mpsc::Sender<(Ipv4Addr, u16, Vec<u8>)>>>,
    tcp_conns: Mutex<HashMap<TcpConnKey, Arc<Mutex<TcpConnInner>>>>,
    dns_cache: Mutex<HashMap<String, (Instant, Vec<Ipv4Addr>)>>,
    closed: AtomicBool,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl NetStack {
    pub fn new(tunnel: Arc<dyn IpPacketTunnel>) -> Arc<Self> {
        let local_ip = tunnel.local_ip();
        let start_port = rand::thread_rng().gen_range(EPHEMERAL_MIN..=EPHEMERAL_MAX);
        let stack = Arc::new(Self {
            tunnel: tunnel.clone(),
            local_ip,
            ip_id: AtomicU16::new(rand::thread_rng().gen()),
            next_ephemeral: AtomicU16::new(start_port),
            udp_sockets: Mutex::new(HashMap::new()),
            tcp_conns: Mutex::new(HashMap::new()),
            dns_cache: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
        });

        let mut handles = Vec::new();
        if let Some(mut rx) = tunnel.take_rx() {
            let weak = Arc::downgrade(&stack);
            handles.push(tokio::spawn(async move {
                while let Some(pkt) = rx.recv().await {
                    let Some(s) = weak.upgrade() else { break };
                    s.handle_ipv4_packet(&pkt);
                }
            }));
        }

        // TCP retransmission & delayed-ACK timer loop.
        let weak_timer = Arc::downgrade(&stack);
        handles.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(TCP_TICK_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let Some(s) = weak_timer.upgrade() else { break };
                if s.closed.load(Ordering::Relaxed) {
                    break;
                }
                s.tcp_timer_tick();
            }
        }));
        *stack.tasks.lock().unwrap() = handles;
        stack
    }

    pub fn local_ip(&self) -> Ipv4Addr {
        self.local_ip
    }

    pub fn tunnel(&self) -> &Arc<dyn IpPacketTunnel> {
        &self.tunnel
    }

    fn next_ip_id(&self) -> u16 {
        self.ip_id.fetch_add(1, Ordering::Relaxed)
    }

    fn alloc_ephemeral_port(&self) -> u16 {
        let udp = self.udp_sockets.lock().unwrap();
        let span = (EPHEMERAL_MAX - EPHEMERAL_MIN + 1) as u32;
        for _ in 0..span {
            let cur = self.next_ephemeral.fetch_add(1, Ordering::Relaxed);
            let port = EPHEMERAL_MIN + ((cur.wrapping_sub(EPHEMERAL_MIN)) as u32 % span) as u16;
            if !udp.contains_key(&port) {
                return port;
            }
        }
        EPHEMERAL_MIN
    }

    fn send_packet_async(&self, pkt: Vec<u8>) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        let tunnel = self.tunnel.clone();
        tokio::spawn(async move {
            let _ = tunnel.send_ipv4(pkt).await;
        });
    }

    fn handle_ipv4_packet(&self, pkt: &[u8]) {
        if pkt.len() < 20 || (pkt[0] >> 4) != 4 {
            return;
        }
        let ihl = ((pkt[0] & 0x0f) as usize) * 4;
        let total_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
        if ihl < 20 || total_len < ihl || total_len > pkt.len() {
            return;
        }
        let dst_ip = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
        if dst_ip != self.local_ip {
            return;
        }
        let src_ip = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
        let proto = pkt[9];
        let payload = &pkt[ihl..total_len];
        match proto {
            17 => self.handle_udp(src_ip, payload),
            6 => self.handle_tcp(src_ip, payload),
            _ => {}
        }
    }

    fn handle_udp(&self, src_ip: Ipv4Addr, seg: &[u8]) {
        if seg.len() < 8 {
            return;
        }
        let src_port = u16::from_be_bytes([seg[0], seg[1]]);
        let dst_port = u16::from_be_bytes([seg[2], seg[3]]);
        let udp_len = u16::from_be_bytes([seg[4], seg[5]]) as usize;
        if udp_len < 8 || udp_len > seg.len() {
            return;
        }
        let tx = self.udp_sockets.lock().unwrap().get(&dst_port).cloned();
        if let Some(tx) = tx {
            let _ = tx.try_send((src_ip, src_port, seg[8..udp_len].to_vec()));
        }
    }

    fn handle_tcp(&self, src_ip: Ipv4Addr, seg: &[u8]) {
        if seg.len() < 20 {
            return;
        }
        let src_port = u16::from_be_bytes([seg[0], seg[1]]);
        let dst_port = u16::from_be_bytes([seg[2], seg[3]]);
        let seq = u32::from_be_bytes([seg[4], seg[5], seg[6], seg[7]]);
        let ack = u32::from_be_bytes([seg[8], seg[9], seg[10], seg[11]]);
        let data_off = ((seg[12] >> 4) as usize) * 4;
        if data_off < 20 || data_off > seg.len() {
            return;
        }
        let flags = seg[13];
        let raw_wnd = u16::from_be_bytes([seg[14], seg[15]]);
        let opts = &seg[20..data_off];
        let payload = &seg[data_off..];

        let key = TcpConnKey {
            local_port: dst_port,
            remote_ip: src_ip,
            remote_port: src_port,
        };
        let conn = self.tcp_conns.lock().unwrap().get(&key).cloned();
        let Some(conn) = conn else {
            // Polite RFC 793 RST for unknown/stale non-RST TCP packets.
            if (flags & TCP_RST) == 0 {
                let (rst_seq, rst_ack, rst_flags) = if (flags & TCP_ACK) != 0 {
                    (ack, 0, TCP_RST)
                } else {
                    let mut seg_len = payload.len() as u32;
                    if (flags & TCP_SYN) != 0 {
                        seg_len += 1;
                    }
                    if (flags & TCP_FIN) != 0 {
                        seg_len += 1;
                    }
                    (0, seq.wrapping_add(seg_len), TCP_RST | TCP_ACK)
                };
                let pkt = build_tcp_packet(
                    self.local_ip,
                    dst_port,
                    src_ip,
                    src_port,
                    self.next_ip_id(),
                    rst_seq,
                    rst_ack,
                    rst_flags,
                    0,
                    &[],
                    &[],
                );
                self.send_packet_async(pkt);
            }
            return;
        };

        let mut packets_to_send: Vec<Vec<u8>> = Vec::new();
        let mut remove_conn = false;

        {
            let mut c = conn.lock().unwrap();
            if c.closed {
                return;
            }
            if (flags & TCP_RST) != 0 {
                c.fail("TCP connection reset by peer".into());
                remove_conn = true;
            } else {
                match c.state {
                    TcpState::SynSent => {
                        if (flags & (TCP_SYN | TCP_ACK)) == (TCP_SYN | TCP_ACK) && ack == c.snd_nxt
                        {
                            // Parse peer TCP options (MSS, WScale, SACK-Permitted).
                            let mut idx = 0;
                            while idx < opts.len() {
                                match opts[idx] {
                                    0 => break,
                                    1 => idx += 1,
                                    kind => {
                                        if idx + 1 >= opts.len() {
                                            break;
                                        }
                                        let olen = opts[idx + 1] as usize;
                                        if olen < 2 || idx + olen > opts.len() {
                                            break;
                                        }
                                        if kind == 2 && olen == 4 {
                                            let mss =
                                                u16::from_be_bytes([opts[idx + 2], opts[idx + 3]]);
                                            c.peer_mss = mss.clamp(536, DEFAULT_TCP_MSS);
                                        } else if kind == 3 && olen == 3 {
                                            c.peer_wscale = opts[idx + 2].min(14);
                                        } else if kind == 4 && olen == 2 {
                                            c.peer_sack_permitted = true;
                                        }
                                        idx += olen;
                                    }
                                }
                            }
                            if let Some(syn) = c.unacked.pop_front() {
                                let sample = syn.sent_at.elapsed().as_millis() as f64;
                                c.srtt_ms = (c.srtt_ms * 0.75 + sample * 0.25).clamp(40.0, 2000.0);
                            }
                            c.snd_una = ack;
                            c.rcv_nxt = seq.wrapping_add(1);
                            c.peer_wnd = (raw_wnd as u32) << c.peer_wscale;
                            c.state = TcpState::Established;

                            // Send handshake ACK
                            packets_to_send.push(build_tcp_packet(
                                self.local_ip,
                                key.local_port,
                                key.remote_ip,
                                key.remote_port,
                                self.next_ip_id(),
                                c.snd_nxt,
                                c.rcv_nxt,
                                TCP_ACK,
                                c.advertised_window(),
                                &[],
                                &[],
                            ));
                            if let Some(tx) = c.connect_tx.take() {
                                let _ = tx.send(Ok(()));
                            }
                            self.flush_tx_locked(&mut c, &mut packets_to_send);
                        }
                    }
                    TcpState::Established | TcpState::FinWait => {
                        if (flags & TCP_ACK) != 0 {
                            c.peer_wnd = (raw_wnd as u32) << c.peer_wscale;
                            if seq_gt(ack, c.snd_una) && seq_le(ack, c.snd_nxt) {
                                c.snd_una = ack;
                                while let Some(front) = c.unacked.front() {
                                    let seg_end = front.seq.wrapping_add(front.seq_len());
                                    if seq_le(seg_end, ack) {
                                        let done = c.unacked.pop_front().unwrap();
                                        if done.retries == 0 {
                                            let sample = done.sent_at.elapsed().as_millis() as f64;
                                            c.srtt_ms = (c.srtt_ms * 0.75 + sample * 0.25)
                                                .clamp(40.0, 2000.0);
                                        }
                                    } else {
                                        break;
                                    }
                                }
                            }
                        }

                        let mut send_immediate_ack = false;
                        if !payload.is_empty() {
                            if seq == c.rcv_nxt {
                                c.rx_buf.extend(payload);
                                c.rcv_nxt = c.rcv_nxt.wrapping_add(payload.len() as u32);
                                let drained = c.drain_ooo_into_rx();
                                c.rx_notify.notify_waiters();
                                c.unacked_in_order_segs += 1;
                                if drained || c.unacked_in_order_segs >= 2 {
                                    send_immediate_ack = true;
                                } else if c.delayed_ack_since.is_none() {
                                    c.delayed_ack_since = Some(Instant::now());
                                }
                            } else if seq_gt(seq, c.rcv_nxt) {
                                c.insert_ooo(seq, payload);
                                send_immediate_ack = true;
                            } else {
                                // Duplicate / partially overlapping segment
                                let end = seq.wrapping_add(payload.len() as u32);
                                if seq_gt(end, c.rcv_nxt) {
                                    let off = c.rcv_nxt.wrapping_sub(seq) as usize;
                                    c.rx_buf.extend(&payload[off..]);
                                    c.rcv_nxt = end;
                                    c.drain_ooo_into_rx();
                                    c.rx_notify.notify_waiters();
                                    send_immediate_ack = true;
                                } else {
                                    let allow_dup = c.last_dup_ack.is_none_or(|t| {
                                        t.elapsed()
                                            >= Duration::from_millis(TCP_DUP_ACK_COOLDOWN_MS)
                                    });
                                    if allow_dup {
                                        c.last_dup_ack = Some(Instant::now());
                                        send_immediate_ack = true;
                                    }
                                }
                            }
                        }

                        if (flags & TCP_FIN) != 0 {
                            let fin_seq = seq.wrapping_add(payload.len() as u32);
                            c.peer_fin_seq = Some(fin_seq);
                        }

                        if let Some(fin_seq) = c.peer_fin_seq {
                            if seq_ge(c.rcv_nxt, fin_seq) {
                                c.peer_fin_seq = None;
                                if c.rcv_nxt == fin_seq {
                                    c.rcv_nxt = c.rcv_nxt.wrapping_add(1);
                                }
                                // Reply with FIN|ACK and mark closed for reads.
                                let reply_flags = if c.state == TcpState::FinWait {
                                    TCP_ACK
                                } else {
                                    TCP_FIN | TCP_ACK
                                };
                                packets_to_send.push(build_tcp_packet(
                                    self.local_ip,
                                    key.local_port,
                                    key.remote_ip,
                                    key.remote_port,
                                    self.next_ip_id(),
                                    c.snd_nxt,
                                    c.rcv_nxt,
                                    reply_flags,
                                    c.advertised_window(),
                                    &[],
                                    &[],
                                ));
                                if (reply_flags & TCP_FIN) != 0 {
                                    c.snd_nxt = c.snd_nxt.wrapping_add(1);
                                }
                                c.state = TcpState::Closed;
                                c.closed = true;
                                c.rx_notify.notify_waiters();
                                remove_conn = true;
                                send_immediate_ack = false;
                            }
                        }

                        if send_immediate_ack {
                            c.unacked_in_order_segs = 0;
                            c.delayed_ack_since = None;
                            let sack = c.build_sack_options();
                            packets_to_send.push(build_tcp_packet(
                                self.local_ip,
                                key.local_port,
                                key.remote_ip,
                                key.remote_port,
                                self.next_ip_id(),
                                c.snd_nxt,
                                c.rcv_nxt,
                                TCP_ACK,
                                c.advertised_window(),
                                &sack,
                                &[],
                            ));
                        }

                        if c.state == TcpState::Established {
                            self.flush_tx_locked(&mut c, &mut packets_to_send);
                        } else if c.state == TcpState::FinWait && c.unacked.is_empty() {
                            c.state = TcpState::Closed;
                            c.closed = true;
                            c.rx_notify.notify_waiters();
                            remove_conn = true;
                        }
                    }
                    TcpState::Closed => {}
                }
            }
        }

        if remove_conn {
            self.tcp_conns.lock().unwrap().remove(&key);
        }
        for pkt in packets_to_send {
            self.send_packet_async(pkt);
        }
    }

    fn flush_tx_locked(&self, c: &mut TcpConnInner, out: &mut Vec<Vec<u8>>) {
        let mss = (c.peer_mss.min(DEFAULT_TCP_MSS) as usize).max(536);
        let max_win = c.peer_wnd.min(65_536);
        while !c.tx_queue.is_empty() {
            let in_flight = c.snd_nxt.wrapping_sub(c.snd_una);
            if in_flight >= max_win {
                break;
            }
            let avail = (max_win - in_flight) as usize;
            let take = avail.min(mss).min(c.tx_queue.len());
            if take == 0 {
                break;
            }
            let mut chunk = Vec::with_capacity(take);
            for _ in 0..take {
                chunk.push(c.tx_queue.pop_front().unwrap());
            }
            let seq = c.snd_nxt;
            c.snd_nxt = c.snd_nxt.wrapping_add(chunk.len() as u32);
            c.unacked_in_order_segs = 0;
            c.delayed_ack_since = None;
            let pkt = build_tcp_packet(
                self.local_ip,
                c.key.local_port,
                c.key.remote_ip,
                c.key.remote_port,
                self.next_ip_id(),
                seq,
                c.rcv_nxt,
                TCP_ACK | TCP_PSH,
                c.advertised_window(),
                &[],
                &chunk,
            );
            let rto_ms = ((c.srtt_ms * 2.0) as u64).clamp(450, 2_000);
            c.unacked.push_back(SentSeg {
                seq,
                flags: TCP_ACK | TCP_PSH,
                data: chunk,
                sent_at: Instant::now(),
                retries: 0,
                rto_ms,
            });
            out.push(pkt);
        }
    }

    fn tcp_timer_tick(&self) {
        let conns: Vec<(TcpConnKey, Arc<Mutex<TcpConnInner>>)> = self
            .tcp_conns
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (*k, Arc::clone(v)))
            .collect();
        let mut to_send = Vec::new();
        let mut dead_keys = Vec::new();
        let now = Instant::now();

        for (key, conn) in conns {
            let mut c = conn.lock().unwrap();
            if c.closed {
                dead_keys.push(key);
                continue;
            }
            // Delayed ACK check
            if let Some(since) = c.delayed_ack_since {
                if now.duration_since(since) >= Duration::from_millis(TCP_DELAYED_ACK_MS) {
                    c.delayed_ack_since = None;
                    c.unacked_in_order_segs = 0;
                    let sack = c.build_sack_options();
                    to_send.push(build_tcp_packet(
                        self.local_ip,
                        key.local_port,
                        key.remote_ip,
                        key.remote_port,
                        self.next_ip_id(),
                        c.snd_nxt,
                        c.rcv_nxt,
                        TCP_ACK,
                        c.advertised_window(),
                        &sack,
                        &[],
                    ));
                }
            }

            // Retransmit expired head segment
            if let Some(front) = c.unacked.front_mut() {
                if now.duration_since(front.sent_at) >= Duration::from_millis(front.rto_ms) {
                    if front.retries >= MAX_TCP_RETRIES {
                        c.fail("TCP retransmission limit exceeded".into());
                        dead_keys.push(key);
                        continue;
                    }
                    front.retries += 1;
                    front.sent_at = now;
                    front.rto_ms = (((front.rto_ms as f64) * 1.7).round() as u64).min(4_000);
                    let opts: Vec<u8> = if (front.flags & TCP_SYN) != 0 {
                        syn_options()
                    } else {
                        Vec::new()
                    };
                    let seg_seq = front.seq;
                    let seg_flags = front.flags;
                    let seg_data = front.data.clone();
                    let rcv_nxt = c.rcv_nxt;
                    let wnd = c.advertised_window();
                    to_send.push(build_tcp_packet(
                        self.local_ip,
                        key.local_port,
                        key.remote_ip,
                        key.remote_port,
                        self.next_ip_id(),
                        seg_seq,
                        rcv_nxt,
                        seg_flags,
                        wnd,
                        &opts,
                        &seg_data,
                    ));
                }
            }
        }

        if !dead_keys.is_empty() {
            let mut map = self.tcp_conns.lock().unwrap();
            for k in dead_keys {
                map.remove(&k);
            }
        }
        for pkt in to_send {
            self.send_packet_async(pkt);
        }
    }

    fn close_tcp_conn(&self, key: TcpConnKey) {
        let conn = self.tcp_conns.lock().unwrap().get(&key).cloned();
        let Some(conn) = conn else { return };
        let mut fin_pkt = None;
        let mut remove_now = false;
        {
            let mut c = conn.lock().unwrap();
            if c.closed {
                remove_now = true;
            } else if c.state == TcpState::Established {
                let seq = c.snd_nxt;
                c.snd_nxt = c.snd_nxt.wrapping_add(1);
                c.state = TcpState::FinWait;
                let pkt = build_tcp_packet(
                    self.local_ip,
                    key.local_port,
                    key.remote_ip,
                    key.remote_port,
                    self.next_ip_id(),
                    seq,
                    c.rcv_nxt,
                    TCP_FIN | TCP_ACK,
                    c.advertised_window(),
                    &[],
                    &[],
                );
                c.unacked.push_back(SentSeg {
                    seq,
                    flags: TCP_FIN | TCP_ACK,
                    data: Vec::new(),
                    sent_at: Instant::now(),
                    retries: 0,
                    rto_ms: 700,
                });
                fin_pkt = Some(pkt);
            } else {
                c.state = TcpState::Closed;
                c.closed = true;
                c.rx_notify.notify_waiters();
                remove_now = true;
            }
        }
        if remove_now {
            self.tcp_conns.lock().unwrap().remove(&key);
        }
        if let Some(pkt) = fin_pkt {
            self.send_packet_async(pkt);
        }
    }
}

fn syn_options() -> Vec<u8> {
    let mss = DEFAULT_TCP_MSS.to_be_bytes();
    vec![
        2,
        4,
        mss[0],
        mss[1], // MSS = 1100
        4,
        2, // SACK Permitted
        1, // NOP
        3,
        3,
        TCP_RCV_WSCALE, // Window Scale = 2
        1,
        1, // NOP, NOP (12 bytes total)
    ]
}

struct NetStackTcpStream {
    stack: Arc<NetStack>,
    conn: Arc<Mutex<TcpConnInner>>,
    key: TcpConnKey,
    rx_notify: Arc<Notify>,
}

#[async_trait]
impl TcpStreamHandle for NetStackTcpStream {
    async fn read(&self, max_bytes: usize) -> Result<Vec<u8>> {
        loop {
            let notified = self.rx_notify.notified();
            {
                let mut c = self.conn.lock().unwrap();
                if !c.rx_buf.is_empty() {
                    let take = max_bytes.min(c.rx_buf.len());
                    let mut out = Vec::with_capacity(take);
                    for _ in 0..take {
                        out.push(c.rx_buf.pop_front().unwrap());
                    }
                    return Ok(out);
                }
                if c.closed {
                    if let Some(err) = &c.error_reason {
                        return Err(ExitError::Network(err.clone()));
                    }
                    return Ok(Vec::new()); // clean EOF
                }
            }
            notified.await;
        }
    }

    async fn write_all(&self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut packets = Vec::new();
        {
            let mut c = self.conn.lock().unwrap();
            if c.closed || c.state != TcpState::Established {
                return Err(ExitError::Closed);
            }
            c.tx_queue.extend(data);
            self.stack.flush_tx_locked(&mut c, &mut packets);
        }
        for pkt in packets {
            self.stack.tunnel.send_ipv4(pkt).await?;
        }
        Ok(())
    }

    async fn close(&self) {
        self.stack.close_tcp_conn(self.key);
    }

    fn is_closed(&self) -> bool {
        self.conn.lock().unwrap().closed
    }
}

struct NetStackUdpSocket {
    stack: Arc<NetStack>,
    local_port: u16,
    rx: tokio::sync::Mutex<mpsc::Receiver<(Ipv4Addr, u16, Vec<u8>)>>,
    closed: AtomicBool,
}

impl Drop for NetStackUdpSocket {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.stack
                .udp_sockets
                .lock()
                .unwrap()
                .remove(&self.local_port);
        }
    }
}

#[async_trait]
impl UdpSocketHandle for NetStackUdpSocket {
    async fn send_to(&self, dst_ip: Ipv4Addr, dst_port: u16, data: &[u8]) -> Result<()> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(ExitError::Closed);
        }
        let pkt = build_udp_packet(
            self.stack.local_ip,
            self.local_port,
            dst_ip,
            dst_port,
            self.stack.next_ip_id(),
            data,
        );
        self.stack.tunnel.send_ipv4(pkt).await
    }

    async fn recv_from(&self, timeout: Duration) -> Result<(Ipv4Addr, u16, Vec<u8>)> {
        let mut rx = self.rx.lock().await;
        match tokio::time::timeout(timeout, rx.recv()).await {
            Ok(Some(pkt)) => Ok(pkt),
            Ok(None) => Err(ExitError::Closed),
            Err(_) => Err(ExitError::Timeout("UDP recv timed out".into())),
        }
    }

    async fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.stack
                .udp_sockets
                .lock()
                .unwrap()
                .remove(&self.local_port);
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal RFC 1035 DNS A-Record Codec
// ---------------------------------------------------------------------------

fn encode_dns_a_query(tx_id: u16, host: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&tx_id.to_be_bytes());
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
    buf.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    buf.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    for label in host.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(ExitError::Invalid(format!("invalid DNS hostname: {host}")));
        }
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0);
    buf.extend_from_slice(&1u16.to_be_bytes()); // QTYPE=A
    buf.extend_from_slice(&1u16.to_be_bytes()); // QCLASS=IN
    Ok(buf)
}

fn skip_dns_name(buf: &[u8], mut pos: usize) -> Option<usize> {
    let mut jumps = 0;
    while pos < buf.len() {
        let len = buf[pos];
        if len == 0 {
            return Some(pos + 1);
        }
        if (len & 0xc0) == 0xc0 {
            return if pos + 2 <= buf.len() {
                Some(pos + 2)
            } else {
                None
            };
        }
        pos += 1 + (len as usize);
        jumps += 1;
        if jumps > 128 {
            return None;
        }
    }
    None
}

fn parse_dns_a_response(buf: &[u8], expected_tx_id: u16) -> Option<Vec<Ipv4Addr>> {
    if buf.len() < 12 {
        return None;
    }
    if u16::from_be_bytes([buf[0], buf[1]]) != expected_tx_id {
        return None;
    }
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    if (flags & 0x8000) == 0 {
        return None; // not a response
    }
    let qdcount = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let mut pos = 12;
    for _ in 0..qdcount {
        pos = skip_dns_name(buf, pos)?;
        pos += 4;
        if pos > buf.len() {
            return None;
        }
    }
    let mut addrs = Vec::new();
    for _ in 0..ancount {
        pos = skip_dns_name(buf, pos)?;
        if pos + 10 > buf.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let rclass = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]);
        let rdlen = u16::from_be_bytes([buf[pos + 8], buf[pos + 9]]) as usize;
        pos += 10;
        if pos + rdlen > buf.len() {
            return None;
        }
        if rtype == 1 && rclass == 1 && rdlen == 4 {
            addrs.push(Ipv4Addr::new(
                buf[pos],
                buf[pos + 1],
                buf[pos + 2],
                buf[pos + 3],
            ));
        }
        pos += rdlen;
    }
    Some(addrs)
}

// ---------------------------------------------------------------------------
// Raw HTTP/1.1 Over NetTransport (chunked + gzip + redirects + Range)
// ---------------------------------------------------------------------------

pub async fn http_request_over_transport(
    transport: &dyn NetTransport,
    initial_url: &str,
    extra_headers: &[(String, String)],
    timeout: Duration,
    max_bytes: usize,
) -> Result<HttpResponse> {
    let mut current_url = initial_url.to_string();
    let deadline = Instant::now() + timeout;

    for _redirect in 0..=4 {
        let parsed = Url::parse(&current_url)
            .map_err(|e| ExitError::Invalid(format!("invalid HTTP URL {current_url}: {e}")))?;
        if parsed.scheme() != "http" {
            return Err(ExitError::Invalid(format!(
                "only http:// URLs are supported over raw exit TCP: {current_url}"
            )));
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| ExitError::Invalid("HTTP URL missing host".into()))?;
        let port = parsed.port().unwrap_or(80);
        let path_and_query = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_string(),
        };

        let ips = transport.resolve_a(host).await?;
        let ip = *ips
            .first()
            .ok_or_else(|| ExitError::Network(format!("DNS returned no A records for {host}")))?;

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ExitError::Timeout("HTTP request timed out".into()));
        }
        let stream = transport.connect_tcp(ip, port, remaining).await?;

        let host_hdr = if port == 80 {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };
        let mut req = format!(
            "GET {path_and_query} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: htree/1\r\nAccept-Encoding: identity\r\nConnection: close\r\n"
        );
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await?;

        let mut raw = Vec::new();
        let cap = max_bytes.saturating_add(64 * 1024);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                stream.close().await;
                return Err(ExitError::Timeout("HTTP read timed out".into()));
            }
            match tokio::time::timeout(rem, stream.read(32 * 1024)).await {
                Ok(Ok(chunk)) if !chunk.is_empty() => {
                    if raw.len() + chunk.len() > cap {
                        stream.close().await;
                        return Err(ExitError::Network("HTTP response exceeds max size".into()));
                    }
                    raw.extend_from_slice(&chunk);
                }
                Ok(Ok(_)) => break,
                Ok(Err(e)) => {
                    stream.close().await;
                    // Some HTTP/1.0 servers RST after sending full body.
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    return Err(e);
                }
                Err(_) => {
                    stream.close().await;
                    return Err(ExitError::Timeout("HTTP response timed out".into()));
                }
            }
        }
        stream.close().await;

        let hdr_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| ExitError::Network("malformed HTTP response (no header end)".into()))?;
        let hdr_str = String::from_utf8_lossy(&raw[..hdr_end]);
        let mut lines = hdr_str.split("\r\n");
        let status_line = lines
            .next()
            .ok_or_else(|| ExitError::Network("empty HTTP status line".into()))?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| ExitError::Network(format!("invalid HTTP status: {status_line}")))?;

        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = headers.get("location") {
                if let Ok(next_url) = parsed.join(loc) {
                    current_url = next_url.to_string();
                    continue;
                }
            }
        }

        let mut body = raw[hdr_end + 4..].to_vec();
        if headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
        {
            body = decode_chunked_body(&body)?;
        }
        if headers
            .get("content-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"))
        {
            let dec = GzDecoder::new(body.as_slice());
            let mut inflated = Vec::new();
            dec.take((max_bytes as u64).saturating_add(1))
                .read_to_end(&mut inflated)
                .map_err(|e| ExitError::Network(format!("gzip decode failed: {e}")))?;
            if inflated.len() > max_bytes {
                return Err(ExitError::Network(
                    "decompressed HTTP body exceeds limit".into(),
                ));
            }
            body = inflated;
        }
        if body.len() > max_bytes {
            return Err(ExitError::Network("HTTP body exceeds max size".into()));
        }
        return Ok(HttpResponse {
            status,
            headers,
            body,
        });
    }
    Err(ExitError::Network("too many HTTP redirects".into()))
}

fn decode_chunked_body(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < input.len() {
        let Some(crlf) = input[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = String::from_utf8_lossy(&input[pos..pos + crlf]);
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| ExitError::Network(format!("invalid chunked size: {hex_part}")))?;
        pos += crlf + 2;
        if chunk_len == 0 {
            break;
        }
        if pos + chunk_len > input.len() {
            return Err(ExitError::Network("truncated chunked HTTP body".into()));
        }
        out.extend_from_slice(&input[pos..pos + chunk_len]);
        pos += chunk_len;
        if input.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

impl NetStack {
    fn is_connected(&self) -> bool {
        !self.closed.load(Ordering::Relaxed) && self.tunnel.stats().connected
    }

    async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        for (_, conn) in self.tcp_conns.lock().unwrap().drain() {
            conn.lock().unwrap().fail("NetStack closed".into());
        }
        self.udp_sockets.lock().unwrap().clear();
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        let _ = self.tunnel.close().await;
    }
}

/// Wrapper holding `Arc<NetStack>` so `NetTransport` methods can clone `Arc<NetStack>` cleanly.
#[derive(Clone)]
pub struct SharedNetStack {
    inner: Arc<NetStack>,
}

impl SharedNetStack {
    pub fn new(tunnel: Arc<dyn IpPacketTunnel>) -> Self {
        Self {
            inner: NetStack::new(tunnel),
        }
    }

    pub fn inner(&self) -> &Arc<NetStack> {
        &self.inner
    }

    pub fn tunnel(&self) -> &Arc<dyn IpPacketTunnel> {
        self.inner.tunnel()
    }
}

#[async_trait]
impl NetTransport for SharedNetStack {
    async fn resolve_a(&self, host: &str) -> Result<Vec<Ipv4Addr>> {
        let trimmed = host.trim().trim_end_matches('.');
        if let Ok(ip) = trimmed.parse::<Ipv4Addr>() {
            return Ok(vec![ip]);
        }
        let key = trimmed.to_ascii_lowercase();
        {
            let cache = self.inner.dns_cache.lock().unwrap();
            if let Some((at, ips)) = cache.get(&key) {
                if at.elapsed() < DNS_CACHE_TTL {
                    return Ok(ips.clone());
                }
            }
        }
        let sock = self.create_udp_socket().await?;
        let tx_id: u16 = rand::thread_rng().gen();
        let query = encode_dns_a_query(tx_id, trimmed)?;
        let primary = Ipv4Addr::new(1, 1, 1, 1);
        let fallback = Ipv4Addr::new(8, 8, 8, 8);
        sock.send_to(primary, 53, &query).await?;

        let deadline = Instant::now() + Duration::from_millis(4_500);
        let fallback_at = Instant::now() + Duration::from_millis(1_200);
        let mut sent_fallback = false;

        while Instant::now() < deadline {
            if !sent_fallback && Instant::now() >= fallback_at {
                sent_fallback = true;
                let _ = sock.send_to(fallback, 53, &query).await;
            }
            let wait = if !sent_fallback {
                fallback_at.saturating_duration_since(Instant::now())
            } else {
                deadline.saturating_duration_since(Instant::now())
            }
            .min(Duration::from_millis(500));
            if let Ok((_src, port, data)) = sock.recv_from(wait).await {
                if port == 53 {
                    if let Some(ips) = parse_dns_a_response(&data, tx_id) {
                        sock.close().await;
                        if !ips.is_empty() {
                            self.inner
                                .dns_cache
                                .lock()
                                .unwrap()
                                .insert(key, (Instant::now(), ips.clone()));
                            return Ok(ips);
                        }
                        return Err(ExitError::Network(format!(
                            "DNS returned no A records for {host}"
                        )));
                    }
                }
            }
        }
        sock.close().await;
        Err(ExitError::Timeout(format!(
            "DNS lookup timed out for {host}"
        )))
    }

    async fn create_udp_socket(&self) -> Result<Arc<dyn UdpSocketHandle>> {
        if self.inner.closed.load(Ordering::Relaxed) {
            return Err(ExitError::Closed);
        }
        let local_port = self.inner.alloc_ephemeral_port();
        let (tx, rx) = mpsc::channel(256);
        self.inner
            .udp_sockets
            .lock()
            .unwrap()
            .insert(local_port, tx);
        Ok(Arc::new(NetStackUdpSocket {
            stack: Arc::clone(&self.inner),
            local_port,
            rx: tokio::sync::Mutex::new(rx),
            closed: AtomicBool::new(false),
        }))
    }

    async fn connect_tcp(
        &self,
        dst_ip: Ipv4Addr,
        dst_port: u16,
        timeout: Duration,
    ) -> Result<Arc<dyn TcpStreamHandle>> {
        if self.inner.closed.load(Ordering::Relaxed) {
            return Err(ExitError::Closed);
        }
        let local_port = self.inner.alloc_ephemeral_port();
        let key = TcpConnKey {
            local_port,
            remote_ip: dst_ip,
            remote_port: dst_port,
        };
        let isn: u32 = rand::thread_rng().gen();
        let (tx, rx) = oneshot::channel();
        let mut inner = TcpConnInner::new(key, isn, tx);
        let rx_notify = Arc::clone(&inner.rx_notify);
        inner.snd_nxt = isn.wrapping_add(1);
        inner.unacked.push_back(SentSeg {
            seq: isn,
            flags: TCP_SYN,
            data: Vec::new(),
            sent_at: Instant::now(),
            retries: 0,
            rto_ms: 700,
        });
        let syn_pkt = build_tcp_packet(
            self.inner.local_ip,
            local_port,
            dst_ip,
            dst_port,
            self.inner.next_ip_id(),
            isn,
            0,
            TCP_SYN,
            65_535,
            &syn_options(),
            &[],
        );

        let conn = Arc::new(Mutex::new(inner));
        self.inner
            .tcp_conns
            .lock()
            .unwrap()
            .insert(key, Arc::clone(&conn));

        if let Err(err) = self.inner.tunnel.send_ipv4(syn_pkt).await {
            self.inner.tcp_conns.lock().unwrap().remove(&key);
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => Ok(Arc::new(NetStackTcpStream {
                stack: Arc::clone(&self.inner),
                conn,
                key,
                rx_notify,
            })),
            Ok(Ok(Err(e))) => {
                self.inner.tcp_conns.lock().unwrap().remove(&key);
                Err(e)
            }
            Ok(Err(_)) => {
                self.inner.tcp_conns.lock().unwrap().remove(&key);
                Err(ExitError::Closed)
            }
            Err(_) => {
                self.inner.tcp_conns.lock().unwrap().remove(&key);
                Err(ExitError::Timeout(format!(
                    "TCP connect to {dst_ip}:{dst_port} timed out"
                )))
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
        http_request_over_transport(self, url, extra_headers, timeout, max_bytes).await
    }

    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    async fn close(&self) {
        self.inner.close().await;
    }
}

// ---------------------------------------------------------------------------
// DirectNetTransport (standard Tokio TCP/UDP for direct --peer & local tests)
// ---------------------------------------------------------------------------

pub struct DirectNetTransport {
    closed: AtomicBool,
    allow_private: bool,
    bind_ip: Ipv4Addr,
    counter: AtomicU32,
}

impl DirectNetTransport {
    pub fn new(allow_private: bool) -> Arc<Self> {
        Arc::new(Self {
            closed: AtomicBool::new(false),
            allow_private,
            bind_ip: Ipv4Addr::UNSPECIFIED,
            counter: AtomicU32::new(0),
        })
    }

    pub fn loopback() -> Arc<Self> {
        Arc::new(Self {
            closed: AtomicBool::new(false),
            allow_private: true,
            bind_ip: Ipv4Addr::LOCALHOST,
            counter: AtomicU32::new(0),
        })
    }

    pub fn allow_private(&self) -> bool {
        self.allow_private
    }
}

struct DirectTcpStream {
    reader: tokio::sync::Mutex<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>,
    closed: AtomicBool,
}

#[async_trait]
impl TcpStreamHandle for DirectTcpStream {
    async fn read(&self, max_bytes: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; max_bytes.max(1)];
        let mut r = self.reader.lock().await;
        match r.read(&mut buf).await {
            Ok(0) => {
                self.closed.store(true, Ordering::Relaxed);
                Ok(Vec::new())
            }
            Ok(n) => {
                buf.truncate(n);
                Ok(buf)
            }
            Err(e) => {
                self.closed.store(true, Ordering::Relaxed);
                Err(ExitError::Io(e))
            }
        }
    }

    async fn write_all(&self, data: &[u8]) -> Result<()> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(ExitError::Closed);
        }
        let mut w = self.writer.lock().await;
        w.write_all(data).await.map_err(ExitError::Io)
    }

    async fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        let mut w = self.writer.lock().await;
        let _ = w.shutdown().await;
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

struct DirectUdpSocket {
    sock: Arc<tokio::net::UdpSocket>,
    closed: AtomicBool,
}

#[async_trait]
impl UdpSocketHandle for DirectUdpSocket {
    async fn send_to(&self, dst_ip: Ipv4Addr, dst_port: u16, data: &[u8]) -> Result<()> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(ExitError::Closed);
        }
        self.sock
            .send_to(data, SocketAddr::V4(SocketAddrV4::new(dst_ip, dst_port)))
            .await
            .map_err(ExitError::Io)?;
        Ok(())
    }

    async fn recv_from(&self, timeout: Duration) -> Result<(Ipv4Addr, u16, Vec<u8>)> {
        let mut buf = vec![0u8; 65_535];
        match tokio::time::timeout(timeout, self.sock.recv_from(&mut buf)).await {
            Ok(Ok((n, SocketAddr::V4(v4)))) => {
                buf.truncate(n);
                Ok((*v4.ip(), v4.port(), buf))
            }
            Ok(Ok(_)) => Err(ExitError::Network("ignoring IPv6 UDP packet".into())),
            Ok(Err(e)) => Err(ExitError::Io(e)),
            Err(_) => Err(ExitError::Timeout("UDP recv timed out".into())),
        }
    }

    async fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

#[async_trait]
impl NetTransport for DirectNetTransport {
    async fn resolve_a(&self, host: &str) -> Result<Vec<Ipv4Addr>> {
        let trimmed = host.trim();
        if let Ok(ip) = trimmed.parse::<Ipv4Addr>() {
            return Ok(vec![ip]);
        }
        let addrs = tokio::net::lookup_host((trimmed, 0))
            .await
            .map_err(|e| ExitError::Network(format!("DNS resolve failed for {host}: {e}")))?;
        let ips: Vec<Ipv4Addr> = addrs
            .filter_map(|sa| match sa {
                SocketAddr::V4(v4) => Some(*v4.ip()),
                SocketAddr::V6(_) => None,
            })
            .collect();
        if ips.is_empty() {
            return Err(ExitError::Network(format!("no IPv4 records for {host}")));
        }
        Ok(ips)
    }

    async fn create_udp_socket(&self) -> Result<Arc<dyn UdpSocketHandle>> {
        let _ = self.counter.fetch_add(1, Ordering::Relaxed);
        let sock = tokio::net::UdpSocket::bind(SocketAddrV4::new(self.bind_ip, 0))
            .await
            .map_err(ExitError::Io)?;
        Ok(Arc::new(DirectUdpSocket {
            sock: Arc::new(sock),
            closed: AtomicBool::new(false),
        }))
    }

    async fn connect_tcp(
        &self,
        dst_ip: Ipv4Addr,
        dst_port: u16,
        timeout: Duration,
    ) -> Result<Arc<dyn TcpStreamHandle>> {
        let addr = SocketAddr::V4(SocketAddrV4::new(dst_ip, dst_port));
        let stream = tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr))
            .await
            .map_err(|_| ExitError::Timeout(format!("TCP connect to {addr} timed out")))?
            .map_err(ExitError::Io)?;
        let _ = stream.set_nodelay(true);
        let (r, w) = stream.into_split();
        Ok(Arc::new(DirectTcpStream {
            reader: tokio::sync::Mutex::new(r),
            writer: tokio::sync::Mutex::new(w),
            closed: AtomicBool::new(false),
        }))
    }

    async fn http_request(
        &self,
        url: &str,
        extra_headers: &[(String, String)],
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<HttpResponse> {
        http_request_over_transport(self, url, extra_headers, timeout, max_bytes).await
    }

    fn is_connected(&self) -> bool {
        !self.closed.load(Ordering::Relaxed)
    }

    async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::ExitTunnelStats;

    /// In-memory IPv4 loopback tunnel pair for testing `SharedNetStack` TCP/UDP/DNS/HTTP
    /// without opening a single real OS socket!
    struct MockTunnel {
        ip: Ipv4Addr,
        tx_to_peer: mpsc::Sender<Vec<u8>>,
        rx_slot: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
        connected: AtomicBool,
    }

    impl MockTunnel {
        fn pair(ip_a: Ipv4Addr, ip_b: Ipv4Addr) -> (Arc<Self>, Arc<Self>) {
            let (tx_ab, rx_b) = mpsc::channel(256);
            let (tx_ba, rx_a) = mpsc::channel(256);
            let a = Arc::new(Self {
                ip: ip_a,
                tx_to_peer: tx_ab,
                rx_slot: Mutex::new(Some(rx_a)),
                connected: AtomicBool::new(true),
            });
            let b = Arc::new(Self {
                ip: ip_b,
                tx_to_peer: tx_ba,
                rx_slot: Mutex::new(Some(rx_b)),
                connected: AtomicBool::new(true),
            });
            (a, b)
        }
    }

    #[async_trait]
    impl IpPacketTunnel for MockTunnel {
        fn local_ip(&self) -> Ipv4Addr {
            self.ip
        }
        fn mtu(&self) -> u16 {
            1150
        }
        fn stats(&self) -> ExitTunnelStats {
            ExitTunnelStats {
                connected: self.connected.load(Ordering::Relaxed),
                ..Default::default()
            }
        }
        async fn send_ipv4(&self, packet: Vec<u8>) -> Result<()> {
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

    #[tokio::test]
    async fn userspace_udp_and_dns_over_mock_tunnel() {
        let client_ip = Ipv4Addr::new(10, 44, 21, 5);
        let dns_ip = Ipv4Addr::new(1, 1, 1, 1);
        let (t_client, t_dns) = MockTunnel::pair(client_ip, dns_ip);
        let client_stack = SharedNetStack::new(t_client);

        // Simulated DNS server at 1.1.1.1:53 replying with 93.184.216.34
        let mut dns_rx = t_dns.take_rx().unwrap();
        let dns_tx = t_dns.clone();
        tokio::spawn(async move {
            while let Some(pkt) = dns_rx.recv().await {
                if pkt.len() < 28 || pkt[9] != 17 {
                    continue;
                }
                let src_port = u16::from_be_bytes([pkt[20], pkt[21]]);
                let q = &pkt[28..];
                let mut resp = Vec::new();
                resp.extend_from_slice(&q[0..2]); // txid
                resp.extend_from_slice(&0x8180u16.to_be_bytes()); // standard response
                resp.extend_from_slice(&1u16.to_be_bytes()); // qd=1
                resp.extend_from_slice(&1u16.to_be_bytes()); // an=1
                resp.extend_from_slice(&[0, 0, 0, 0]);
                resp.extend_from_slice(&q[12..]); // copy question
                                                  // Answer: pointer to name (0xc00c), A, IN, TTL 60, rdlen 4, IP
                resp.extend_from_slice(&[
                    0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 93, 184, 216, 34,
                ]);
                let reply = build_udp_packet(dns_ip, 53, client_ip, src_port, 1, &resp);
                let _ = dns_tx.send_ipv4(reply).await;
            }
        });

        let ips = client_stack.resolve_a("example.com").await.unwrap();
        assert_eq!(ips, vec![Ipv4Addr::new(93, 184, 216, 34)]);
        client_stack.close().await;
    }

    #[tokio::test]
    async fn userspace_tcp_handshake_ooo_reassembly_and_fin() {
        let client_ip = Ipv4Addr::new(10, 44, 21, 6);
        let server_ip = Ipv4Addr::new(198, 51, 100, 10);
        let (t_client, t_server) = MockTunnel::pair(client_ip, server_ip);
        let client_stack = SharedNetStack::new(t_client);

        let mut srv_rx = t_server.take_rx().unwrap();
        let srv_tx = t_server.clone();
        tokio::spawn(async move {
            let mut srv_seq = 5000u32;
            while let Some(pkt) = srv_rx.recv().await {
                if pkt.len() < 40 || pkt[9] != 6 {
                    continue;
                }
                let src_port = u16::from_be_bytes([pkt[20], pkt[21]]);
                let dst_port = u16::from_be_bytes([pkt[22], pkt[23]]);
                let seq = u32::from_be_bytes([pkt[24], pkt[25], pkt[26], pkt[27]]);
                let doff = ((pkt[32] >> 4) as usize) * 4;
                let flags = pkt[33];
                let payload = &pkt[20 + doff..];

                if (flags & TCP_SYN) != 0 {
                    let syn_ack = build_tcp_packet(
                        server_ip,
                        dst_port,
                        client_ip,
                        src_port,
                        1,
                        srv_seq,
                        seq.wrapping_add(1),
                        TCP_SYN | TCP_ACK,
                        65_535,
                        &[2, 4, 4, 76, 4, 2],
                        &[],
                    );
                    srv_seq = srv_seq.wrapping_add(1);
                    let _ = srv_tx.send_ipv4(syn_ack).await;
                } else if !payload.is_empty() {
                    let c_ack = seq.wrapping_add(payload.len() as u32);
                    // Send two out-of-order chunks ("WORLD" then "HELLO ") + FIN to test OOO reassembly!
                    let p2 = build_tcp_packet(
                        server_ip,
                        dst_port,
                        client_ip,
                        src_port,
                        2,
                        srv_seq.wrapping_add(6),
                        c_ack,
                        TCP_ACK | TCP_PSH | TCP_FIN,
                        65_535,
                        &[],
                        b"WORLD",
                    );
                    let p1 = build_tcp_packet(
                        server_ip,
                        dst_port,
                        client_ip,
                        src_port,
                        3,
                        srv_seq,
                        c_ack,
                        TCP_ACK | TCP_PSH,
                        65_535,
                        &[],
                        b"HELLO ",
                    );
                    let _ = srv_tx.send_ipv4(p2).await;
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    let _ = srv_tx.send_ipv4(p1).await;
                    break;
                }
            }
        });

        let stream = client_stack
            .connect_tcp(server_ip, 80, Duration::from_secs(3))
            .await
            .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut got = Vec::new();
        loop {
            let chunk = stream.read(1024).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            got.extend_from_slice(&chunk);
        }
        assert_eq!(got, b"HELLO WORLD");
        client_stack.close().await;
    }
}
