//! BEP 5 iterative Kademlia DHT `get_peers` lookup over `NetTransport` plus IPv4
//! routability & compact peer parsing.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hashtree_nvpn_exit::NetTransport;
use rand::RngCore;
use tokio::sync::watch;

use crate::bencode::{self, BencodeValue};

pub const DEFAULT_DHT_BOOTSTRAP_NODES: &[(&str, u16)] = &[
    ("router.bittorrent.com", 6881),
    ("dht.transmissionbt.com", 6881),
    ("router.utorrent.com", 6881),
];

const KADEMLIA_ALPHA: usize = 8;
const KADEMLIA_K: usize = 8;
const MAX_DHT_QUERIES: usize = 160;
const MAX_DHT_CANDIDATES: usize = 512;
const RPC_TIMEOUT: Duration = Duration::from_millis(2_400);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DiscoveredPeer {
    pub addr: SocketAddrV4,
    pub is_seed: bool,
}

/// Filter out non-routable / private / multicast IPv4 addresses unless `allow_private` is true.
pub fn is_routable_ipv4(ip: Ipv4Addr, allow_private: bool) -> bool {
    let [a, b, _, _] = ip.octets();
    if a == 0 || a >= 224 {
        return false;
    }
    if allow_private {
        return true;
    }
    !(a == 10
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 100 && (64..=127).contains(&b)))
}

/// Parse 6-byte compact IPv4 peers (`4B IP + 2B BE port`) with optional BEP 11 `added.f` flags.
pub fn parse_compact_peers(
    bytes: &[u8],
    flags: Option<&[u8]>,
    allow_private: bool,
) -> Vec<DiscoveredPeer> {
    let mut out = Vec::with_capacity(bytes.len() / 6);
    for (idx, chunk) in bytes.chunks_exact(6).enumerate() {
        let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        if port == 0 || !is_routable_ipv4(ip, allow_private) {
            continue;
        }
        let is_seed = flags
            .and_then(|f| f.get(idx))
            .is_some_and(|b| (b & 0x02) != 0);
        out.push(DiscoveredPeer {
            addr: SocketAddrV4::new(ip, port),
            is_seed,
        });
    }
    out
}

fn xor_distance(a: &[u8; 20], b: &[u8; 20]) -> [u8; 20] {
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = a[i] ^ b[i];
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidateState {
    Unqueried,
    Inflight,
    Responded,
    Failed,
}

struct DhtCandidate {
    addr: SocketAddrV4,
    node_id: Option<[u8; 20]>,
    state: CandidateState,
}

/// Run a query-only BEP 5 Kademlia `get_peers` lookup for `target_hash` over `transport`,
/// delivering discovered peers via `on_peers` until `max_peers`, convergence, or `cancel_rx`.
pub async fn run_dht_get_peers<F>(
    transport: Arc<dyn NetTransport>,
    target_hash: [u8; 20],
    bootstrap_nodes: Vec<(String, u16)>,
    allow_private: bool,
    max_peers: usize,
    mut cancel_rx: watch::Receiver<bool>,
    mut on_peers: F,
) where
    F: FnMut(Vec<DiscoveredPeer>) + Send,
{
    if *cancel_rx.borrow() {
        return;
    }
    let Ok(sock) = transport.create_udp_socket().await else {
        return;
    };

    let mut my_node_id = [0u8; 20];
    rand::thread_rng().fill_bytes(&mut my_node_id);

    let mut candidates: HashMap<SocketAddrV4, DhtCandidate> = HashMap::new();
    let nodes_to_resolve: Vec<(String, u16)> = if bootstrap_nodes.is_empty() {
        DEFAULT_DHT_BOOTSTRAP_NODES
            .iter()
            .map(|(h, p)| ((*h).to_string(), *p))
            .collect()
    } else {
        bootstrap_nodes
    };

    // Resolve bootstrap hosts in parallel.
    let mut futs = Vec::new();
    for (host, port) in nodes_to_resolve {
        let tr = transport.clone();
        futs.push(async move {
            let ips = tr.resolve_a(&host).await.ok()?;
            Some((*ips.first()?, port))
        });
    }
    for res in futures::future::join_all(futs).await {
        if let Some((ip, port)) = res {
            if port > 0 && is_routable_ipv4(ip, allow_private) {
                let addr = SocketAddrV4::new(ip, port);
                candidates.insert(
                    addr,
                    DhtCandidate {
                        addr,
                        node_id: None,
                        state: CandidateState::Unqueried,
                    },
                );
            }
        }
    }
    if candidates.is_empty() {
        sock.close().await;
        return;
    }

    let mut found_peers: HashSet<SocketAddrV4> = HashSet::new();
    let mut inflight: HashMap<u16, (SocketAddrV4, Instant)> = HashMap::new();
    let mut next_tx_id = 1u16;
    let mut total_queries = 0usize;

    loop {
        if *cancel_rx.borrow() || !transport.is_connected() {
            break;
        }

        // Expire timed-out RPCs.
        let now = Instant::now();
        let expired: Vec<(u16, SocketAddrV4)> = inflight
            .iter()
            .filter(|(_, (_, sent_at))| now.duration_since(*sent_at) >= RPC_TIMEOUT)
            .map(|(&tx, &(addr, _))| (tx, addr))
            .collect();
        for (tx, addr) in expired {
            inflight.remove(&tx);
            if let Some(c) = candidates.get_mut(&addr) {
                if c.state == CandidateState::Inflight {
                    c.state = CandidateState::Failed;
                }
            }
        }

        // Dispatch up to ALPHA concurrent queries sorted by XOR distance.
        if found_peers.len() < max_peers && total_queries < MAX_DHT_QUERIES {
            let mut order: Vec<(Option<[u8; 20]>, SocketAddrV4)> = candidates
                .values()
                .filter(|c| c.state == CandidateState::Unqueried)
                .map(|c| (c.node_id.map(|id| xor_distance(&id, &target_hash)), c.addr))
                .collect();
            order.sort_by(|a, b| match (&a.0, &b.0) {
                (Some(da), Some(db)) => da.cmp(db),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.1.cmp(&b.1),
            });

            for (_, addr) in order {
                if inflight.len() >= KADEMLIA_ALPHA || total_queries >= MAX_DHT_QUERIES {
                    break;
                }
                let tx_id = loop {
                    let t = next_tx_id;
                    next_tx_id = next_tx_id.wrapping_add(1);
                    if next_tx_id == 0 {
                        next_tx_id = 1;
                    }
                    if !inflight.contains_key(&t) {
                        break t;
                    }
                };
                let mut a_dict = BTreeMap::new();
                a_dict.insert(b"id".to_vec(), BencodeValue::Bytes(my_node_id.to_vec()));
                a_dict.insert(
                    b"info_hash".to_vec(),
                    BencodeValue::Bytes(target_hash.to_vec()),
                );
                let mut root = BTreeMap::new();
                root.insert(b"a".to_vec(), BencodeValue::Dict(a_dict));
                root.insert(b"q".to_vec(), BencodeValue::Bytes(b"get_peers".to_vec()));
                root.insert(
                    b"t".to_vec(),
                    BencodeValue::Bytes(tx_id.to_be_bytes().to_vec()),
                );
                root.insert(b"y".to_vec(), BencodeValue::Bytes(b"q".to_vec()));
                let pkt = bencode::encode(&BencodeValue::Dict(root));

                if sock.send_to(*addr.ip(), addr.port(), &pkt).await.is_ok() {
                    inflight.insert(tx_id, (addr, Instant::now()));
                    if let Some(c) = candidates.get_mut(&addr) {
                        c.state = CandidateState::Inflight;
                    }
                    total_queries += 1;
                } else if let Some(c) = candidates.get_mut(&addr) {
                    c.state = CandidateState::Failed;
                }
            }
        }

        // Check stop conditions.
        if inflight.is_empty() {
            if found_peers.len() >= max_peers || total_queries >= MAX_DHT_QUERIES {
                break;
            }
            let has_unqueried = candidates
                .values()
                .any(|c| c.state == CandidateState::Unqueried);
            if !has_unqueried {
                break;
            }
            // Check K-closest convergence.
            let mut known: Vec<([u8; 20], CandidateState)> = candidates
                .values()
                .filter(|c| c.state != CandidateState::Failed)
                .filter_map(|c| {
                    c.node_id
                        .map(|id| (xor_distance(&id, &target_hash), c.state))
                })
                .collect();
            known.sort_by_key(|(d, _)| *d);
            if known.len() >= KADEMLIA_K
                && known
                    .iter()
                    .take(KADEMLIA_K)
                    .all(|(_, st)| *st == CandidateState::Responded)
            {
                break;
            }
        }

        // Wait briefly for next UDP reply or cancellation.
        tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    break;
                }
            }
            recv = sock.recv_from(Duration::from_millis(350)) => {
                let Ok((_src_ip, _src_port, data)) = recv else { continue; };
                let Ok(val) = bencode::decode(&data) else { continue; };
                if val.dict_get(b"y").and_then(BencodeValue::as_bytes) != Some(b"r") {
                    continue;
                }
                let Some(t_bytes) = val.dict_get(b"t").and_then(BencodeValue::as_bytes) else {
                    continue;
                };
                if t_bytes.len() != 2 {
                    continue;
                }
                let tx_id = u16::from_be_bytes([t_bytes[0], t_bytes[1]]);
                let Some((from_addr, _)) = inflight.remove(&tx_id) else {
                    continue;
                };
                let Some(r) = val.dict_get(b"r").and_then(BencodeValue::as_dict) else {
                    continue;
                };
                if let Some(c) = candidates.get_mut(&from_addr) {
                    c.state = CandidateState::Responded;
                    if let Some(id_bytes) = r.get(b"id".as_slice()).and_then(BencodeValue::as_bytes) {
                        if id_bytes.len() == 20 {
                            let mut id = [0u8; 20];
                            id.copy_from_slice(id_bytes);
                            c.node_id = Some(id);
                        }
                    }
                }

                // Extract peers from `r.values` (list of 6-byte compact IPv4 entries).
                if let Some(values) = r.get(b"values".as_slice()).and_then(BencodeValue::as_list) {
                    let mut batch = Vec::new();
                    for item in values {
                        if let Some(b) = item.as_bytes() {
                            for p in parse_compact_peers(b, None, allow_private) {
                                if found_peers.insert(p.addr) {
                                    batch.push(p);
                                }
                            }
                        }
                    }
                    if !batch.is_empty() {
                        on_peers(batch);
                    }
                }

                // Extract closer routing nodes from `r.nodes` (26B each: 20B id + 4B IP + 2B port).
                if found_peers.len() < max_peers && candidates.len() < MAX_DHT_CANDIDATES {
                    if let Some(nodes) = r.get(b"nodes".as_slice()).and_then(BencodeValue::as_bytes) {
                        for chunk in nodes.chunks_exact(26) {
                            if candidates.len() >= MAX_DHT_CANDIDATES {
                                break;
                            }
                            let mut id = [0u8; 20];
                            id.copy_from_slice(&chunk[..20]);
                            let ip = Ipv4Addr::new(chunk[20], chunk[21], chunk[22], chunk[23]);
                            let port = u16::from_be_bytes([chunk[24], chunk[25]]);
                            if port == 0 || !is_routable_ipv4(ip, allow_private) {
                                continue;
                            }
                            let addr = SocketAddrV4::new(ip, port);
                            candidates.entry(addr).or_insert(DhtCandidate {
                                addr,
                                node_id: Some(id),
                                state: CandidateState::Unqueried,
                            });
                        }
                    }
                }
            }
        }
    }

    sock.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_nvpn_exit::DirectNetTransport;

    #[test]
    fn filters_private_ipv4_unless_allowed() {
        assert!(!is_routable_ipv4(Ipv4Addr::new(127, 0, 0, 1), false));
        assert!(is_routable_ipv4(Ipv4Addr::new(127, 0, 0, 1), true));
        assert!(!is_routable_ipv4(Ipv4Addr::new(10, 44, 1, 2), false));
        assert!(!is_routable_ipv4(Ipv4Addr::new(224, 0, 0, 1), true));
        assert!(is_routable_ipv4(Ipv4Addr::new(93, 184, 216, 34), false));
    }

    #[tokio::test]
    async fn dht_get_peers_discovers_peer_from_loopback_node() {
        let srv = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let srv_addr = match srv.local_addr().unwrap() {
            std::net::SocketAddr::V4(v4) => v4,
            _ => unreachable!(),
        };
        let target = [0x42u8; 20];

        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            if let Ok((n, from)) = srv.recv_from(&mut buf).await {
                let req = bencode::decode(&buf[..n]).unwrap();
                let tx = req.dict_get(b"t").unwrap().as_bytes().unwrap().to_vec();
                let mut peer_bytes = Vec::new();
                peer_bytes.extend_from_slice(&[127, 0, 0, 1]);
                peer_bytes.extend_from_slice(&6889u16.to_be_bytes());
                let mut r = BTreeMap::new();
                r.insert(b"id".to_vec(), BencodeValue::Bytes(vec![0x11; 20]));
                r.insert(
                    b"values".to_vec(),
                    BencodeValue::List(vec![BencodeValue::Bytes(peer_bytes)]),
                );
                let mut resp = BTreeMap::new();
                resp.insert(b"r".to_vec(), BencodeValue::Dict(r));
                resp.insert(b"t".to_vec(), BencodeValue::Bytes(tx));
                resp.insert(b"y".to_vec(), BencodeValue::Bytes(b"r".to_vec()));
                let _ = srv
                    .send_to(&bencode::encode(&BencodeValue::Dict(resp)), from)
                    .await;
            }
        });

        let tr = DirectNetTransport::loopback();
        let (_tx, rx) = watch::channel(false);
        let mut found = Vec::new();
        run_dht_get_peers(
            tr,
            target,
            vec![("127.0.0.1".into(), srv_addr.port())],
            true,
            10,
            rx,
            |peers| found.extend(peers),
        )
        .await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].addr, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 6889));
    }
}
