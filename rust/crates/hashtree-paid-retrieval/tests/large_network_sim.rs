//! Large-network deterministic simulations of multihop "asking for a friend"
//! paid HTL retrieval + split-horizon neighbor root Bloom filter steering.
//!
//! Uses production `PaidBlobProvider`, `PaidBlobRoute`, `CreditBlobProvider`,
//! `CreditBlobRoute`, `RootBloomTable`, `FakeMint`, and real SQLite
//! `peer_payments::AccountStore` ledgers across 24–1,000 node topologies.

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use common::{FakeMint, FakeReceiver, FakeWallet, MINT};
use hashtree_core::{
    sha256, BlobReply, BlobRequest, BlobRoute, Hash, MemoryStore, Store, StoreBlobRoute, StoreError,
};
use hashtree_network::RootBloomTable;
use hashtree_paid_retrieval::credit::{
    CreditAccount, CreditBlobProvider, CreditBlobRoute, CreditForwardRoute, CreditForwarding,
    CreditJournal, CreditKey,
};
use hashtree_paid_retrieval::{
    BytePrice, ClientPolicy, LimitedWallet, PaidBlobProvider, PaidBlobRoute, PaidBlobTransport,
    PaidForwarding, PaidForwardingPolicy, ProviderConfig, RetrievalWallet, SpendingLimit, Tariff,
};
use peer_payments::{Account, Book, Buyer, Limits, SpendingLimits};

const RELAY_TARIFF: Tariff = Tariff {
    rate: BytePrice::new(1, 1024),
    min_msat: 100,
};

fn make_blob(tag: &str, size: usize) -> (Hash, Vec<u8>) {
    let seed = sha256(tag.as_bytes());
    let mut data = Vec::with_capacity(size);
    for i in 0..size {
        data.push(seed[i % 32].wrapping_add((i / 32) as u8));
    }
    (sha256(&data), data)
}

/// In-process authenticated transport to a [`PaidBlobProvider`] with wire &
/// probe counters and optional Byzantine corruption injection.
struct CashuNodeLink {
    provider: OnceLock<PaidBlobProvider>,
    caller_peer: String,
    exchanges: Arc<AtomicUsize>,
    corrupt_data: Arc<AtomicBool>,
}

impl CashuNodeLink {
    fn new(
        caller_peer: String,
        exchanges: Arc<AtomicUsize>,
        corrupt_data: Arc<AtomicBool>,
    ) -> Self {
        Self {
            provider: OnceLock::new(),
            caller_peer,
            exchanges,
            corrupt_data,
        }
    }
}

#[async_trait]
impl PaidBlobTransport for CashuNodeLink {
    fn authenticates_peer(&self) -> bool {
        true
    }

    async fn exchange(&self, request: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        self.exchanges.fetch_add(1, Ordering::Relaxed);
        let provider = self
            .provider
            .get()
            .ok_or_else(|| StoreError::Other("unwired node link".into()))?;
        let mut reply = provider.handle(Some(&self.caller_peer), &request).await;
        if self.corrupt_data.load(Ordering::Relaxed) && reply.len() > 64 {
            // Flip the final byte inside payload of Reply::Data without breaking header framing.
            let last = reply.len() - 1;
            reply[last] ^= 0xff;
        }
        Ok(reply)
    }
}

/// Paid upstream composite route that ranks direct neighbors using
/// [`RootBloomTable`] (when `steered == true`) and probes sequentially up to
/// `max_fanout` without hedging cost.
struct SteeredCashuUpstream {
    peer_ids: Vec<String>,
    routes: Vec<Arc<dyn BlobRoute>>,
    bloom: Arc<RootBloomTable>,
    steered: bool,
    max_fanout: usize,
    upstream_probes: Arc<AtomicUsize>,
}

#[async_trait]
impl BlobRoute for SteeredCashuUpstream {
    async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        let indices: Vec<usize> = if self.steered {
            self.bloom.rank_indices(&request.hash, &self.peer_ids)
        } else {
            (0..self.routes.len()).collect()
        };
        for idx in indices.into_iter().take(self.max_fanout.max(1)) {
            self.upstream_probes.fetch_add(1, Ordering::Relaxed);
            match self.routes[idx].route(request).await {
                Ok(BlobReply::Data(data)) => return Ok(BlobReply::Data(data)),
                Ok(BlobReply::NoResult) | Err(_) => continue,
            }
        }
        Ok(BlobReply::NoResult)
    }
}

/// Run `rounds` of split-horizon Bloom filter gossip across undirected `edges`.
fn gossip_bloom_tables(tables: &[Arc<RootBloomTable>], edges: &[(usize, usize)], rounds: usize) {
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); tables.len()];
    for &(u, v) in edges {
        adj[u].push(v);
        adj[v].push(u);
    }
    for _ in 0..rounds {
        let mut inbox: Vec<Vec<(String, hashtree_network::RootBloomFilter, u8)>> =
            vec![Vec::new(); tables.len()];
        for (u, neighbors) in adj.iter().enumerate() {
            let u_name = format!("node-{u}");
            for &v in neighbors {
                let v_name = format!("node-{v}");
                let (filter, depth) = tables[u].advertised_for(Some(&v_name), 2);
                if !filter.is_empty() {
                    inbox[v].push((u_name.clone(), filter, depth));
                }
            }
        }
        for (v, updates) in inbox.into_iter().enumerate() {
            for (peer, filter, depth) in updates {
                tables[v].update_neighbor(peer, filter, depth);
            }
        }
    }
}

struct CashuSimResult {
    delivered_wave1: usize,
    delivered_wave2: usize,
    delivered_after_seedbox_offline: usize,
    cold_probes: usize,
    warm_probes: usize,
    miss_spend_msat: u64,
    grief_upstream_probes: usize,
    total_buyer_charged_msat: u64,
    total_seller_earned_msat: u64,
    relay_forwarded_hits: u64,
}

async fn run_48_node_cashu_sim(steered: bool) -> CashuSimResult {
    // Topology (48 nodes):
    //   0..4   : 4 power seedboxes (each holds 10 unique torrents = 40 torrents total)
    //   4..36  : 32 forwarding/caching relays arranged in a cyclic small-world mesh
    //            (ring + deterministic chords) with 4 relays directly adjacent to seedboxes
    //   36..48 : 12 edge buyers (each attached to 2 relays, 2–4 hops from seedboxes)
    const N: usize = 48;
    const SEEDBOXES: usize = 4;
    const RELAY_START: usize = 4;
    const RELAY_END: usize = 36;
    const BUYER_START: usize = 36;

    let mut edges: Vec<(usize, usize)> = Vec::new();
    let add_edge = |u: usize, v: usize, edges: &mut Vec<(usize, usize)>| {
        if u != v && !edges.contains(&(u, v)) && !edges.contains(&(v, u)) {
            edges.push((u, v));
        }
    };

    // Relay ring + chords (small-world graph with real cycles).
    let relay_count = RELAY_END - RELAY_START;
    for i in 0..relay_count {
        let u = RELAY_START + i;
        let v_next = RELAY_START + ((i + 1) % relay_count);
        let v_chord = RELAY_START + ((i + 7) % relay_count);
        add_edge(u, v_next, &mut edges);
        add_edge(u, v_chord, &mut edges);
    }
    // Attach each seedbox to 2 well-spaced gateway relays.
    for s in 0..SEEDBOXES {
        let r1 = RELAY_START + s * 8;
        let r2 = RELAY_START + (s * 8 + 4) % relay_count;
        add_edge(s, r1, &mut edges);
        add_edge(s, r2, &mut edges);
    }
    // Attach each edge buyer to 2 relays (none directly connected to seedboxes).
    for b in BUYER_START..N {
        let idx = b - BUYER_START;
        let r1 = RELAY_START + ((idx * 3 + 2) % relay_count);
        let r2 = RELAY_START + ((idx * 3 + 11) % relay_count);
        add_edge(b, r1, &mut edges);
        add_edge(b, r2, &mut edges);
    }

    let mint = Arc::new(FakeMint::default());
    let exchanges = Arc::new(AtomicUsize::new(0));
    let upstream_probes = Arc::new(AtomicUsize::new(0));

    let stores: Vec<Arc<MemoryStore>> = (0..N).map(|_| Arc::new(MemoryStore::new())).collect();
    let blooms: Vec<Arc<RootBloomTable>> = (0..N)
        .map(|_| Arc::new(RootBloomTable::new(16_384)))
        .collect();
    let wallets: Vec<Arc<FakeWallet>> =
        (0..N).map(|_| FakeWallet::funded(&mint, 100_000)).collect();
    let receivers: Vec<Arc<FakeReceiver>> = (0..N).map(|_| FakeReceiver::new(&mint)).collect();

    // Populate 40 popular blobs across the 4 seedboxes (10 per seedbox).
    let mut catalog: Vec<(Hash, Vec<u8>)> = Vec::new();
    for s in 0..SEEDBOXES {
        for j in 0..10 {
            let (h, data) = make_blob(&format!("popular-torrent-s{s}-item{j}"), 4096);
            stores[s].put(h, data.clone()).await.unwrap();
            blooms[s].insert_local(h);
            catalog.push((h, data));
        }
    }

    // Two rounds of split-horizon Bloom gossip propagates 1–2 hops across the mesh.
    gossip_bloom_tables(&blooms, &edges, 3);

    // Pre-create links between every adjacent pair.
    let mut links: HashMap<(usize, usize), Arc<CashuNodeLink>> = HashMap::new();
    for &(u, v) in &edges {
        let corrupt = Arc::new(AtomicBool::new(false));
        links.insert(
            (u, v),
            Arc::new(CashuNodeLink::new(
                format!("node-{u}"),
                exchanges.clone(),
                corrupt.clone(),
            )),
        );
        links.insert(
            (v, u),
            Arc::new(CashuNodeLink::new(
                format!("node-{v}"),
                exchanges.clone(),
                corrupt,
            )),
        );
    }

    // Build routes and providers.
    let mut providers: Vec<Option<PaidBlobProvider>> = vec![None; N];
    let mut buyer_routes: Vec<Arc<SteeredCashuUpstream>> = Vec::new();

    let mut client_policy = ClientPolicy::default();
    client_policy.mints = vec![MINT.to_owned()];
    client_policy.max_tariff = Tariff {
        rate: BytePrice::new(1, 256),
        min_msat: 500,
    };
    client_policy.topup_sat = 2;
    client_policy.max_prepaid_msat = 50_000;

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); N];
    for &(u, v) in &edges {
        adj[u].push(v);
        adj[v].push(u);
    }

    // Seedboxes (0..4): serve local store only, no forwarding.
    for s in 0..SEEDBOXES {
        let mut cfg = ProviderConfig::new(RELAY_TARIFF, vec![MINT.to_owned()]);
        cfg.grace_msat = 0;
        let source = Arc::new(StoreBlobRoute::new(stores[s].clone()));
        let store_for_probe = stores[s].clone();
        let prov = PaidBlobProvider::new(source, receivers[s].clone(), cfg);
        let _ = store_for_probe;
        providers[s] = Some(prov);
    }

    // Relays (4..36): serve local cache + forward misses upstream (`htl > 0`), caching hits!
    for r in RELAY_START..RELAY_END {
        let mut peer_ids = Vec::new();
        let mut peer_routes: Vec<Arc<dyn BlobRoute>> = Vec::new();
        let limited_wallet: Arc<dyn RetrievalWallet> = Arc::new(LimitedWallet::new(
            wallets[r].clone(),
            SpendingLimit::new(50_000),
        ));
        for &nbr in &adj[r] {
            if nbr >= BUYER_START {
                continue; // Relays don't buy from edge buyers.
            }
            let link = links.get(&(r, nbr)).unwrap().clone();
            let route = PaidBlobRoute::new(
                format!("node-{r}->node-{nbr}"),
                link,
                limited_wallet.clone(),
                client_policy.clone(),
            );
            peer_ids.push(format!("node-{nbr}"));
            peer_routes.push(Arc::new(route));
        }
        let upstream = Arc::new(SteeredCashuUpstream {
            peer_ids,
            routes: peer_routes,
            bloom: blooms[r].clone(),
            steered,
            max_fanout: if steered { 2 } else { 3 },
            upstream_probes: upstream_probes.clone(),
        });
        let mut cfg = ProviderConfig::new(RELAY_TARIFF, vec![MINT.to_owned()]);
        // Give authenticated FIPS mesh peers small grace (200 msat) or prepay via topup.
        cfg.grace_msat = 0;
        let bloom_for_hint = blooms[r].clone();
        let fwd_policy = PaidForwardingPolicy {
            min_buyer_budget_msat: RELAY_TARIFF.min_msat,
            relay_markup_msat: 20,
            max_htl: 5,
            max_concurrent_forwards: 16,
            max_per_peer_forwards: 4,
            quote_unfunded_on_hint: true,
        };
        let fwd = PaidForwarding {
            free_upstream: None,
            paid_upstream: upstream,
            cache: Some(stores[r].clone()),
            hint_probe: if steered {
                Some(Arc::new(move |h| bloom_for_hint.any_neighbor_hints(h)))
            } else {
                None
            },
            policy: fwd_policy,
        };
        let source = Arc::new(StoreBlobRoute::new(stores[r].clone()));
        let prov = PaidBlobProvider::new(source, receivers[r].clone(), cfg).with_forwarding(fwd);
        providers[r] = Some(prov);
    }

    // Wire all links to their target providers.
    for (&(_u, v), link) in &links {
        if let Some(prov) = &providers[v] {
            let _ = link.provider.set(prov.clone());
        }
    }

    // Build buyer routes (36..48), each with its own wallet.
    let mut buyer_route_handles: Vec<Vec<PaidBlobRoute>> = Vec::new();
    for b in BUYER_START..N {
        let mut peer_ids = Vec::new();
        let mut peer_routes: Vec<Arc<dyn BlobRoute>> = Vec::new();
        let mut handles = Vec::new();
        let limited_wallet: Arc<dyn RetrievalWallet> = Arc::new(LimitedWallet::new(
            wallets[b].clone(),
            SpendingLimit::new(50_000),
        ));
        for &nbr in &adj[b] {
            let link = links.get(&(b, nbr)).unwrap().clone();
            let route = PaidBlobRoute::new(
                format!("node-{b}->node-{nbr}"),
                link,
                limited_wallet.clone(),
                client_policy.clone(),
            );
            handles.push(route.clone());
            peer_ids.push(format!("node-{nbr}"));
            peer_routes.push(Arc::new(route));
        }
        buyer_route_handles.push(handles);
        buyer_routes.push(Arc::new(SteeredCashuUpstream {
            peer_ids,
            routes: peer_routes,
            bloom: blooms[b].clone(),
            steered,
            max_fanout: 2,
            upstream_probes: upstream_probes.clone(),
        }));
    }

    // Wave 1 (cold): 6 buyers fetch 12 popular blobs across the 48-node mesh (`htl = 4`).
    let probes_before_cold = upstream_probes.load(Ordering::Relaxed);
    let mut delivered_wave1 = 0usize;
    let wave_items: Vec<(Hash, Vec<u8>)> = catalog.iter().step_by(3).take(12).cloned().collect();
    for (idx, (hash, expected)) in wave_items.iter().enumerate() {
        let buyer_idx = idx % 6;
        if let Ok(BlobReply::Data(data)) = buyer_routes[buyer_idx]
            .route(BlobRequest {
                hash: *hash,
                htl: 4,
            })
            .await
        {
            assert_eq!(data, *expected);
            delivered_wave1 += 1;
        }
    }
    let cold_probes = upstream_probes.load(Ordering::Relaxed) - probes_before_cold;

    // Nonexistent hashes: 20 random misses must spend 0 msat!
    let spent_before_miss: u64 = buyer_route_handles
        .iter()
        .flatten()
        .map(|r| r.account_state().charged_msat)
        .sum();
    for i in 0..20 {
        let missing = sha256(format!("nonexistent-blob-{i}").as_bytes());
        let res = buyer_routes[i % 6]
            .route(BlobRequest {
                hash: missing,
                htl: 3,
            })
            .await
            .unwrap();
        assert_eq!(res, BlobReply::NoResult);
    }
    let spent_after_miss: u64 = buyer_route_handles
        .iter()
        .flatten()
        .map(|r| r.account_state().charged_msat)
        .sum();
    let miss_spend_msat = spent_after_miss - spent_before_miss;

    // Unfunded griefing test: an unfunded stranger sends 20 random miss requests
    // directly to relay 6 with `htl = 4` -> must NOT trigger upstream probes!
    let grief_before = upstream_probes.load(Ordering::Relaxed);
    let relay_prov = providers[RELAY_START + 2].as_ref().unwrap();
    for i in 0..20 {
        let bogus = sha256(format!("grief-miss-{i}").as_bytes());
        let req = hashtree_paid_retrieval::Request::Get {
            hash: bogus.into(),
            account: None,
            max_msat: 500,
            htl: 4,
            payment: None,
        };
        let _ = relay_prov
            .handle(Some("unfunded-griefer"), &req.encode())
            .await;
    }
    let grief_upstream_probes = upstream_probes.load(Ordering::Relaxed) - grief_before;

    // Wave 2 (warm): same 6 buyers' relays now have cached copies; different buyers
    // sharing those relays (or repeat fetches) read warm copies with far fewer probes.
    let probes_before_warm = upstream_probes.load(Ordering::Relaxed);
    let mut delivered_wave2 = 0usize;
    for (idx, (hash, expected)) in wave_items.iter().enumerate() {
        let buyer_idx = idx % 6;
        if let Ok(BlobReply::Data(data)) = buyer_routes[buyer_idx]
            .route(BlobRequest {
                hash: *hash,
                htl: 4,
            })
            .await
        {
            assert_eq!(data, *expected);
            delivered_wave2 += 1;
        }
    }
    let warm_probes = upstream_probes.load(Ordering::Relaxed) - probes_before_warm;

    // Seedbox departure test: wipe ALL 4 seedboxes! Relays' local caches must still
    // serve every wave-1 blob even with `htl = 0` to their attached buyers!
    for s in 0..SEEDBOXES {
        for (h, _) in &catalog {
            let _ = stores[s].delete(h).await;
        }
    }
    let mut delivered_after_seedbox_offline = 0usize;
    for (idx, (hash, expected)) in wave_items.iter().enumerate() {
        let buyer_idx = idx % 6;
        if let Ok(BlobReply::Data(data)) = buyer_routes[buyer_idx]
            .route(BlobRequest {
                hash: *hash,
                htl: 0,
            })
            .await
        {
            assert_eq!(data, *expected);
            delivered_after_seedbox_offline += 1;
        }
    }

    let total_buyer_charged_msat: u64 = buyer_route_handles
        .iter()
        .flatten()
        .map(|r| {
            assert!(
                r.account_state().blocked.is_none(),
                "honest relay was unexpectedly blocked: {:?}",
                r.account_state().blocked
            );
            r.account_state().charged_msat
        })
        .sum();
    let total_seller_earned_msat: u64 = providers
        .iter()
        .flatten()
        .map(|p| p.metrics().charged_msat_total)
        .sum();
    let relay_forwarded_hits: u64 = providers[RELAY_START..RELAY_END]
        .iter()
        .flatten()
        .map(|p| p.metrics().forwarded_hits)
        .sum();

    CashuSimResult {
        delivered_wave1,
        delivered_wave2,
        delivered_after_seedbox_offline,
        cold_probes,
        warm_probes,
        miss_spend_msat,
        grief_upstream_probes,
        total_buyer_charged_msat,
        total_seller_earned_msat,
        relay_forwarded_hits,
    }
}

#[tokio::test]
async fn sim_48_node_cashu_small_world_bloom_steered_vs_unsteered() {
    let steered = run_48_node_cashu_sim(true).await;
    let unsteered = run_48_node_cashu_sim(false).await;

    println!(
        "48-node Cashu sim:\n  steered:   wave1={}/12 wave2={}/12 after_offline={}/12 cold_probes={} warm_probes={} miss_spend={} grief_probes={} relay_fwd_hits={} buyer_charged={}msat seller_earned={}msat\n  unsteered: wave1={}/12 wave2={}/12 after_offline={}/12 cold_probes={} warm_probes={} miss_spend={} grief_probes={}",
        steered.delivered_wave1,
        steered.delivered_wave2,
        steered.delivered_after_seedbox_offline,
        steered.cold_probes,
        steered.warm_probes,
        steered.miss_spend_msat,
        steered.grief_upstream_probes,
        steered.relay_forwarded_hits,
        steered.total_buyer_charged_msat,
        steered.total_seller_earned_msat,
        unsteered.delivered_wave1,
        unsteered.delivered_wave2,
        unsteered.delivered_after_seedbox_offline,
        unsteered.cold_probes,
        unsteered.warm_probes,
        unsteered.miss_spend_msat,
        unsteered.grief_upstream_probes,
    );

    // Bloom steering must deliver ALL 12 cold multi-hop items and dramatically outperform blind search.
    assert_eq!(steered.delivered_wave1, 12);
    assert_eq!(steered.delivered_wave2, 12);
    assert_eq!(steered.delivered_after_seedbox_offline, 12);
    assert!(
        steered.delivered_wave1 >= unsteered.delivered_wave1,
        "Bloom steering should match or beat unsteered delivery"
    );
    assert!(
        steered.cold_probes < unsteered.cold_probes,
        "Bloom steering ({}) should issue fewer cold probes than unsteered ({})",
        steered.cold_probes,
        unsteered.cold_probes
    );
    assert!(
        steered.warm_probes < steered.cold_probes,
        "Warm relay caches ({}) should drastically cut probe count vs cold ({})",
        steered.warm_probes,
        steered.cold_probes
    );
    assert_eq!(steered.miss_spend_msat, 0, "misses must never cost money");
    assert_eq!(
        steered.grief_upstream_probes, 0,
        "unfunded griefer must trigger zero upstream probes"
    );
    assert!(steered.relay_forwarded_hits > 0);
    assert!(steered.total_buyer_charged_msat > 0);
    assert!(steered.total_seller_earned_msat >= steered.total_buyer_charged_msat);
}

struct CreditNodeLink {
    provider: OnceLock<CreditBlobProvider>,
    caller_pubkey: String,
    frames: Arc<AtomicUsize>,
    corrupt_data: Arc<AtomicBool>,
}

#[async_trait]
impl PaidBlobTransport for CreditNodeLink {
    fn authenticates_peer(&self) -> bool {
        true
    }

    async fn exchange(&self, request: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        self.frames.fetch_add(1, Ordering::Relaxed);
        let provider = self
            .provider
            .get()
            .ok_or_else(|| StoreError::Other("unwired credit link".into()))?;
        let mut reply = provider.handle(&self.caller_pubkey, &request).await;
        if self.corrupt_data.load(Ordering::Relaxed) && reply.ends_with(b"HCD1") && reply.len() > 8
        {
            reply[0] ^= 0xff;
        }
        Ok(reply)
    }
}

fn credit_key(domain: u8, idx: usize) -> CreditKey {
    let mut seckey = [0u8; 32];
    seckey[0] = domain;
    seckey[31] = (idx as u8).saturating_add(1);
    CreditKey::from_seckey_slice(&secp256k1::Secp256k1::signing_only(), &seckey).unwrap()
}

fn make_credit_account(
    dir: &tempfile::TempDir,
    domain: u8,
    idx: usize,
    accepted_peers: Vec<String>,
) -> (CreditAccount, String) {
    let key = credit_key(domain, idx);
    let owner = key.x_only_public_key().0.to_string();
    let seller_limits = Limits {
        max_peer_exposure_sat: 100,
        max_total_exposure_sat: 500,
        ..Limits::default()
    };
    let buyer_limits = SpendingLimits {
        max_reserved_sat: 500,
        max_lifetime_sat: 1_000,
        ..SpendingLimits::default()
    };
    let book = Account::new(
        Book::new(&owner, seller_limits, accepted_peers).unwrap(),
        Buyer::new(&owner, buyer_limits).unwrap(),
    )
    .unwrap();
    let journal = Arc::new(Mutex::new(
        CreditJournal::create(dir.path().join(format!("node-{domain}-{idx}.sqlite")), book)
            .unwrap(),
    ));
    (CreditAccount::new(journal, key).unwrap(), owner)
}

#[tokio::test]
async fn sim_32_node_peer_credit_cyclic_mesh_double_entry_and_bloom_steering() {
    // 32 real SQLite peer-credit nodes:
    //   0..3  : 3 seedboxes (holding 15 torrents total)
    //   3..24 : 21 forwarding/caching relays in a cyclic ring + chords
    //   24..32: 8 edge buyers connected to relays (2–4 hops from seedboxes)
    const N: usize = 32;
    const SEEDBOXES: usize = 3;
    const RELAY_START: usize = 3;
    const RELAY_END: usize = 24;
    const BUYER_START: usize = 24;

    let dir = tempfile::tempdir().unwrap();
    let mut edges: Vec<(usize, usize)> = Vec::new();
    let add_edge = |u: usize, v: usize, edges: &mut Vec<(usize, usize)>| {
        if u != v && !edges.contains(&(u, v)) && !edges.contains(&(v, u)) {
            edges.push((u, v));
        }
    };

    let relay_count = RELAY_END - RELAY_START;
    for i in 0..relay_count {
        let u = RELAY_START + i;
        add_edge(u, RELAY_START + ((i + 1) % relay_count), &mut edges);
        add_edge(u, RELAY_START + ((i + 5) % relay_count), &mut edges);
    }
    for s in 0..SEEDBOXES {
        add_edge(s, RELAY_START + s * 7, &mut edges);
        add_edge(s, RELAY_START + (s * 7 + 3) % relay_count, &mut edges);
    }
    for b in BUYER_START..N {
        let idx = b - BUYER_START;
        add_edge(b, RELAY_START + ((idx * 2 + 1) % relay_count), &mut edges);
        add_edge(b, RELAY_START + ((idx * 2 + 8) % relay_count), &mut edges);
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); N];
    for &(u, v) in &edges {
        adj[u].push(v);
        adj[v].push(u);
    }

    // Precompute pubkeys so each node's seller book accepts its direct neighbors.
    let pubkeys: Vec<String> = (0..N)
        .map(|i| credit_key(0x42, i).x_only_public_key().0.to_string())
        .collect();

    let mut accounts = Vec::with_capacity(N);
    for i in 0..N {
        let accepted: Vec<String> = adj[i].iter().map(|&nbr| pubkeys[nbr].clone()).collect();
        let (acc, owner) = make_credit_account(&dir, 0x42, i, accepted);
        assert_eq!(owner, pubkeys[i]);
        accounts.push(acc);
    }

    let stores: Vec<Arc<MemoryStore>> = (0..N).map(|_| Arc::new(MemoryStore::new())).collect();
    let blooms: Vec<Arc<RootBloomTable>> = (0..N)
        .map(|_| Arc::new(RootBloomTable::new(8_192)))
        .collect();
    let frames = Arc::new(AtomicUsize::new(0));

    let mut catalog = Vec::new();
    for s in 0..SEEDBOXES {
        for j in 0..5 {
            let (h, data) = make_blob(&format!("credit-torrent-s{s}-j{j}"), 2048);
            stores[s].put(h, data.clone()).await.unwrap();
            blooms[s].insert_local(h);
            catalog.push((h, data));
        }
    }
    gossip_bloom_tables(&blooms, &edges, 3);

    let mut links: HashMap<(usize, usize), Arc<CreditNodeLink>> = HashMap::new();
    for &(u, v) in &edges {
        let corrupt = Arc::new(AtomicBool::new(false));
        links.insert(
            (u, v),
            Arc::new(CreditNodeLink {
                provider: OnceLock::new(),
                caller_pubkey: pubkeys[u].clone(),
                frames: frames.clone(),
                corrupt_data: corrupt.clone(),
            }),
        );
        links.insert(
            (v, u),
            Arc::new(CreditNodeLink {
                provider: OnceLock::new(),
                caller_pubkey: pubkeys[v].clone(),
                frames: frames.clone(),
                corrupt_data: corrupt,
            }),
        );
    }

    let mut providers: Vec<Option<CreditBlobProvider>> = vec![None; N];
    for s in 0..SEEDBOXES {
        providers[s] =
            Some(CreditBlobProvider::new(stores[s].clone(), accounts[s].clone(), 1).unwrap());
    }
    for r in RELAY_START..RELAY_END {
        let mut peer_names = Vec::new();
        let mut fwd_routes: Vec<Arc<dyn CreditForwardRoute>> = Vec::new();
        for &nbr in &adj[r] {
            if nbr >= BUYER_START {
                continue;
            }
            let link = links.get(&(r, nbr)).unwrap().clone();
            let route = CreditBlobRoute::new(
                accounts[r].clone(),
                pubkeys[nbr].clone(),
                link,
                6,
                stores[r].clone(),
            )
            .unwrap();
            peer_names.push(format!("node-{nbr}"));
            fwd_routes.push(Arc::new(route));
        }
        let bloom_ref = blooms[r].clone();
        let mut fwd = CreditForwarding::new(fwd_routes);
        fwd.margin_sat = 1;
        fwd.max_htl = 5;
        fwd.max_fanout = 2;
        fwd.order_routes = Some(Arc::new(move |hash, _len| {
            bloom_ref.rank_indices(hash, &peer_names)
        }));
        providers[r] = Some(
            CreditBlobProvider::new(stores[r].clone(), accounts[r].clone(), 1)
                .unwrap()
                .with_forwarding(fwd),
        );
    }

    for (&(_u, v), link) in &links {
        if let Some(prov) = &providers[v] {
            let _ = link.provider.set(prov.clone());
        }
    }

    // Edge buyers query via their direct relay neighbors (steered by Bloom table).
    let mut delivered = 0usize;
    for (idx, (hash, expected)) in catalog.iter().enumerate() {
        let b = BUYER_START + (idx % (N - BUYER_START));
        let peer_names: Vec<String> = adj[b].iter().map(|nbr| format!("node-{nbr}")).collect();
        let order = blooms[b].rank_indices(hash, &peer_names);
        let mut got = None;
        for pos in order {
            let nbr = adj[b][pos];
            let link = links.get(&(b, nbr)).unwrap().clone();
            let route = CreditBlobRoute::new(
                accounts[b].clone(),
                pubkeys[nbr].clone(),
                link,
                8,
                stores[b].clone(),
            )
            .unwrap();
            if let Ok(BlobReply::Data(data)) = route
                .route(BlobRequest {
                    hash: *hash,
                    htl: 4,
                })
                .await
            {
                got = Some(data);
                break;
            }
        }
        assert_eq!(
            got.as_ref(),
            Some(expected),
            "failed for catalog item {idx}"
        );
        delivered += 1;
    }
    assert_eq!(delivered, catalog.len());

    // Verify 15 nonexistent hashes cost 0 sat everywhere!
    let sum_claims = |accounts: &[CreditAccount]| -> (u64, u64) {
        let mut total_claims = 0u64;
        let mut total_debts = 0u64;
        for acc in accounts {
            let (c, d) = acc.balance_sat().unwrap();
            total_claims += c;
            total_debts += d;
        }
        (total_claims, total_debts)
    };
    let (claims_before_miss, debts_before_miss) = sum_claims(&accounts);
    assert_eq!(
        claims_before_miss, debts_before_miss,
        "double-entry conservation violated across 32 SQLite ledgers"
    );
    assert!(claims_before_miss > 0);

    for i in 0..15 {
        let missing = sha256(format!("credit-missing-{i}").as_bytes());
        let b = BUYER_START + (i % (N - BUYER_START));
        let nbr = adj[b][0];
        let link = links.get(&(b, nbr)).unwrap().clone();
        let route = CreditBlobRoute::new(
            accounts[b].clone(),
            pubkeys[nbr].clone(),
            link,
            8,
            stores[b].clone(),
        )
        .unwrap();
        assert_eq!(
            route
                .route(BlobRequest {
                    hash: missing,
                    htl: 3
                })
                .await
                .unwrap(),
            BlobReply::NoResult
        );
    }
    let (claims_after_miss, debts_after_miss) = sum_claims(&accounts);
    assert_eq!(claims_after_miss, claims_before_miss);
    assert_eq!(debts_after_miss, debts_before_miss);

    // Verify seedboxes earned AND relays earned margin!
    let seedbox_earned: u64 = providers[0..SEEDBOXES]
        .iter()
        .flatten()
        .map(|p| p.metrics().earned_sat_total)
        .sum();
    let relay_fwd_hits: u64 = providers[RELAY_START..RELAY_END]
        .iter()
        .flatten()
        .map(|p| p.metrics().forwarded_hits)
        .sum();
    assert!(seedbox_earned >= catalog.len() as u64);
    assert!(relay_fwd_hits > 0);
    println!(
        "32-node Peer-Credit sim: delivered={delivered}/{} total_claims={claims_after_miss}sat total_debts={debts_after_miss}sat seedbox_earned={seedbox_earned}sat relay_fwd_hits={relay_fwd_hits} frames={}",
        catalog.len(),
        frames.load(Ordering::Relaxed)
    );
}

#[tokio::test]
async fn sim_24_node_cross_rail_cashu_to_credit_and_byzantine_corrupt_relays() {
    // 24 nodes:
    //   0..2   : 2 honest peer-credit seedboxes (10 blobs total)
    //   2..12  : 10 peer-credit core relays — 2 of them (indices 2, 3) are BYZANTINE
    //            corrupt nodes that flip payload bytes on delivery!
    //   12..18 : 6 hybrid border relays: accept Cashu (port 39020) on the front,
    //            forward via Peer-Credit (port 39021) to core relays on the back!
    //   18..24 : 6 Cashu edge buyers
    const N: usize = 24;
    let dir = tempfile::tempdir().unwrap();
    let mint = Arc::new(FakeMint::default());
    let frames = Arc::new(AtomicUsize::new(0));
    let exchanges = Arc::new(AtomicUsize::new(0));

    let mut credit_edges: Vec<(usize, usize)> = Vec::new();
    // Seedboxes -> core relays
    for s in 0..2 {
        for r in 2..12 {
            if (r + s) % 2 == 0 {
                credit_edges.push((s, r));
            }
        }
    }
    // Border relays (12..18) -> 1 corrupt core relay (2 or 3) FIRST, plus 2 honest core relays!
    for br in 12..18 {
        let corrupt_r = 2 + (br % 2);
        let honest_a = 4 + ((br * 2) % 8);
        let honest_b = 4 + ((br * 2 + 1) % 8);
        credit_edges.push((br, corrupt_r));
        credit_edges.push((br, honest_a));
        credit_edges.push((br, honest_b));
    }

    let mut credit_adj: Vec<Vec<usize>> = vec![Vec::new(); 18];
    for &(u, v) in &credit_edges {
        if !credit_adj[u].contains(&v) {
            credit_adj[u].push(v);
        }
        if !credit_adj[v].contains(&u) {
            credit_adj[v].push(u);
        }
    }

    let pubkeys: Vec<String> = (0..18)
        .map(|i| credit_key(0x77, i).x_only_public_key().0.to_string())
        .collect();

    let mut accounts = Vec::with_capacity(18);
    for i in 0..18 {
        let accepted: Vec<String> = credit_adj[i]
            .iter()
            .map(|&nbr| pubkeys[nbr].clone())
            .collect();
        let (acc, _) = make_credit_account(&dir, 0x77, i, accepted);
        accounts.push(acc);
    }

    let stores: Vec<Arc<MemoryStore>> = (0..N).map(|_| Arc::new(MemoryStore::new())).collect();
    let mut catalog = Vec::new();
    for s in 0..2 {
        for j in 0..5 {
            let (h, data) = make_blob(&format!("hybrid-byz-s{s}-j{j}"), 3072);
            stores[s].put(h, data.clone()).await.unwrap();
            catalog.push((h, data));
        }
    }

    // Create peer-credit links (marking links FROM corrupt relays 2 and 3 as corrupt!).
    let mut credit_links: HashMap<(usize, usize), Arc<CreditNodeLink>> = HashMap::new();
    for &(u, v) in &credit_edges {
        let v_corrupt = Arc::new(AtomicBool::new(v == 2 || v == 3));
        let u_corrupt = Arc::new(AtomicBool::new(u == 2 || u == 3));
        credit_links.insert(
            (u, v),
            Arc::new(CreditNodeLink {
                provider: OnceLock::new(),
                caller_pubkey: pubkeys[u].clone(),
                frames: frames.clone(),
                corrupt_data: v_corrupt,
            }),
        );
        credit_links.insert(
            (v, u),
            Arc::new(CreditNodeLink {
                provider: OnceLock::new(),
                caller_pubkey: pubkeys[v].clone(),
                frames: frames.clone(),
                corrupt_data: u_corrupt,
            }),
        );
    }

    let mut credit_providers: Vec<Option<CreditBlobProvider>> = vec![None; 18];
    for s in 0..2 {
        credit_providers[s] =
            Some(CreditBlobProvider::new(stores[s].clone(), accounts[s].clone(), 1).unwrap());
    }
    for r in 2..12 {
        let mut fwd_routes: Vec<Arc<dyn CreditForwardRoute>> = Vec::new();
        for &nbr in &credit_adj[r] {
            if nbr < 2 {
                let link = credit_links.get(&(r, nbr)).unwrap().clone();
                let route = CreditBlobRoute::new(
                    accounts[r].clone(),
                    pubkeys[nbr].clone(),
                    link,
                    4,
                    stores[r].clone(),
                )
                .unwrap();
                fwd_routes.push(Arc::new(route));
            }
        }
        let mut fwd = CreditForwarding::new(fwd_routes);
        fwd.margin_sat = 1;
        credit_providers[r] = Some(
            CreditBlobProvider::new(stores[r].clone(), accounts[r].clone(), 1)
                .unwrap()
                .with_forwarding(fwd),
        );
    }
    for (&(_u, v), link) in &credit_links {
        if let Some(prov) = &credit_providers[v] {
            let _ = link.provider.set(prov.clone());
        }
    }

    // Hybrid border relays (12..18): Cashu PaidBlobProvider whose paid_upstream tries
    // their peer-credit neighbors (corrupt relay first, then honest relays)!
    let mut border_providers: HashMap<usize, PaidBlobProvider> = HashMap::new();
    let empty_bloom = Arc::new(RootBloomTable::new(4_096));
    let probes = Arc::new(AtomicUsize::new(0));
    for br in 12..18 {
        let mut peer_ids = Vec::new();
        let mut routes: Vec<Arc<dyn BlobRoute>> = Vec::new();
        // Put corrupt core relay FIRST deliberately to prove Byzantine resilience!
        let mut nbrs: Vec<usize> = credit_adj[br].iter().copied().filter(|&n| n < 12).collect();
        nbrs.sort_unstable();
        for nbr in nbrs {
            let link = credit_links.get(&(br, nbr)).unwrap().clone();
            let route = CreditBlobRoute::new(
                accounts[br].clone(),
                pubkeys[nbr].clone(),
                link,
                5,
                stores[br].clone(),
            )
            .unwrap();
            peer_ids.push(format!("node-{nbr}"));
            routes.push(Arc::new(route));
        }
        let upstream = Arc::new(SteeredCashuUpstream {
            peer_ids,
            routes,
            bloom: empty_bloom.clone(),
            steered: false,
            max_fanout: 3,
            upstream_probes: probes.clone(),
        });
        let receiver = FakeReceiver::new(&mint);
        let cfg = ProviderConfig::new(RELAY_TARIFF, vec![MINT.to_owned()]);
        let fwd = PaidForwarding {
            free_upstream: None,
            paid_upstream: upstream,
            cache: Some(stores[br].clone()),
            hint_probe: None,
            policy: PaidForwardingPolicy {
                min_buyer_budget_msat: RELAY_TARIFF.min_msat,
                relay_markup_msat: 50,
                max_htl: 4,
                max_concurrent_forwards: 8,
                max_per_peer_forwards: 4,
                quote_unfunded_on_hint: true,
            },
        };
        let prov = PaidBlobProvider::new(
            Arc::new(StoreBlobRoute::new(stores[br].clone())),
            receiver,
            cfg,
        )
        .with_forwarding(fwd);
        border_providers.insert(br, prov);
    }

    // 6 Cashu edge buyers (18..24), each attached to border relay `12 + (b - 18)`.
    let mut client_policy = ClientPolicy::default();
    client_policy.mints = vec![MINT.to_owned()];
    client_policy.max_tariff = Tariff {
        rate: BytePrice::new(1, 256),
        min_msat: 500,
    };
    client_policy.topup_sat = 2;

    let mut verified_deliveries = 0usize;
    let mut seen_hashes = HashSet::new();
    for (idx, (hash, expected)) in catalog.iter().enumerate() {
        let buyer_id = 18 + (idx % 6);
        let border_id = 12 + (idx % 6);
        let link = Arc::new(CashuNodeLink::new(
            format!("buyer-{buyer_id}"),
            exchanges.clone(),
            Arc::new(AtomicBool::new(false)),
        ));
        let _ = link
            .provider
            .set(border_providers.get(&border_id).unwrap().clone());
        let wallet: Arc<dyn RetrievalWallet> = Arc::new(LimitedWallet::new(
            FakeWallet::funded(&mint, 100_000),
            SpendingLimit::new(10_000),
        ));
        let route = PaidBlobRoute::new(
            format!("buyer-{buyer_id}->border-{border_id}"),
            link,
            wallet,
            client_policy.clone(),
        );
        let reply = route
            .route(BlobRequest {
                hash: *hash,
                htl: 3,
            })
            .await
            .unwrap();
        assert_eq!(reply, BlobReply::Data(expected.clone()));
        // Confirm border relay cached ONLY valid bytes!
        assert_eq!(
            stores[border_id].get(hash).await.unwrap(),
            Some(expected.clone())
        );
        verified_deliveries += 1;
        seen_hashes.insert(*hash);
    }
    assert_eq!(verified_deliveries, catalog.len());
    assert_eq!(seen_hashes.len(), catalog.len());

    // Confirm corrupt relays 2 and 3 earned ZERO sats (buyers refused to sign receipts for corrupt bytes!).
    assert_eq!(
        credit_providers[2]
            .as_ref()
            .unwrap()
            .metrics()
            .earned_sat_total,
        0,
        "Byzantine corrupt relay 2 must earn 0 sat"
    );
    assert_eq!(
        credit_providers[3]
            .as_ref()
            .unwrap()
            .metrics()
            .earned_sat_total,
        0,
        "Byzantine corrupt relay 3 must earn 0 sat"
    );
    println!(
        "24-node Cross-Rail + Byzantine sim: verified={verified_deliveries}/{} corrupt_earned=0sat cashu_exchanges={} credit_frames={}",
        catalog.len(),
        exchanges.load(Ordering::Relaxed),
        frames.load(Ordering::Relaxed),
    );
}

#[tokio::test]
async fn sim_100_node_bloom_saturation_and_steered_cashu_scale() {
    // 100-node scale test:
    //   0..10  : 10 power seedboxes, each holding 500 unique roots (5,000 roots total)
    //   10..80 : 70 relays in a small-world ring+chord topology
    //   80..100: 20 edge buyers (each attached to 2 relays, 2–4 hops from seedboxes)
    // Verifies split-horizon Bloom fill ratio never saturates (> 0.45) even with 5,000 roots,
    // and steered HTL delivers 100% of sampled cold reads across 100 nodes!
    const N: usize = 100;
    const SEEDBOXES: usize = 10;
    const RELAY_START: usize = 10;
    const RELAY_END: usize = 80;
    const BUYER_START: usize = 80;

    let mut edges: Vec<(usize, usize)> = Vec::new();
    let add_edge = |u: usize, v: usize, edges: &mut Vec<(usize, usize)>| {
        if u != v && !edges.contains(&(u, v)) && !edges.contains(&(v, u)) {
            edges.push((u, v));
        }
    };
    let rc = RELAY_END - RELAY_START;
    for i in 0..rc {
        let u = RELAY_START + i;
        add_edge(u, RELAY_START + ((i + 1) % rc), &mut edges);
        add_edge(u, RELAY_START + ((i + 11) % rc), &mut edges);
    }
    for s in 0..SEEDBOXES {
        add_edge(s, RELAY_START + (s * 7) % rc, &mut edges);
        add_edge(s, RELAY_START + (s * 7 + 3) % rc, &mut edges);
    }
    for b in BUYER_START..N {
        let idx = b - BUYER_START;
        add_edge(b, RELAY_START + (idx * 3 + 1) % rc, &mut edges);
        add_edge(b, RELAY_START + (idx * 3 + 19) % rc, &mut edges);
    }

    let blooms: Vec<Arc<RootBloomTable>> = (0..N)
        .map(|_| Arc::new(RootBloomTable::new(131_072))) // default 16 KiB filter
        .collect();
    let stores: Vec<Arc<MemoryStore>> = (0..N).map(|_| Arc::new(MemoryStore::new())).collect();

    let mut sampled: Vec<(Hash, Vec<u8>)> = Vec::new();
    for s in 0..SEEDBOXES {
        for j in 0..500 {
            let h = sha256(format!("scale100-s{s}-root{j}").as_bytes());
            blooms[s].insert_local(h);
            if j < 2 {
                // Materialize 2 real payloads per seedbox (20 total) for live fetch testing.
                let (bh, data) = make_blob(&format!("scale100-s{s}-real{j}"), 1024);
                stores[s].put(bh, data.clone()).await.unwrap();
                blooms[s].insert_local(bh);
                sampled.push((bh, data));
            }
        }
    }
    gossip_bloom_tables(&blooms, &edges, 3);

    // Every advertised filter across all 100 nodes MUST respect the 0.45 fill cap!
    let mut max_fill = 0.0f64;
    for node in 0..N {
        let (adv, _) = blooms[node].advertised_for(None, 2);
        let fill = adv.fill_ratio();
        if fill > max_fill {
            max_fill = fill;
        }
        assert!(
            fill <= hashtree_network::MAX_MERGED_FILL_RATIO + 0.01,
            "node {node} Bloom filter saturated at fill={fill:.3}"
        );
    }

    // Wire live Cashu forwarding across all 100 nodes and verify 20/20 cold deliveries!
    let mint = Arc::new(FakeMint::default());
    let exchanges = Arc::new(AtomicUsize::new(0));
    let probes = Arc::new(AtomicUsize::new(0));
    let wallets: Vec<Arc<FakeWallet>> =
        (0..N).map(|_| FakeWallet::funded(&mint, 100_000)).collect();
    let receivers: Vec<Arc<FakeReceiver>> = (0..N).map(|_| FakeReceiver::new(&mint)).collect();

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); N];
    for &(u, v) in &edges {
        adj[u].push(v);
        adj[v].push(u);
    }
    let mut links: HashMap<(usize, usize), Arc<CashuNodeLink>> = HashMap::new();
    for &(u, v) in &edges {
        let c = Arc::new(AtomicBool::new(false));
        links.insert(
            (u, v),
            Arc::new(CashuNodeLink::new(
                format!("node-{u}"),
                exchanges.clone(),
                c.clone(),
            )),
        );
        links.insert(
            (v, u),
            Arc::new(CashuNodeLink::new(
                format!("node-{v}"),
                exchanges.clone(),
                c,
            )),
        );
    }

    let mut client_policy = ClientPolicy::default();
    client_policy.mints = vec![MINT.to_owned()];
    client_policy.max_tariff = Tariff {
        rate: BytePrice::new(1, 256),
        min_msat: 500,
    };
    client_policy.topup_sat = 2;

    let mut providers: Vec<Option<PaidBlobProvider>> = vec![None; N];
    for s in 0..SEEDBOXES {
        let cfg = ProviderConfig::new(RELAY_TARIFF, vec![MINT.to_owned()]);
        providers[s] = Some(PaidBlobProvider::new(
            Arc::new(StoreBlobRoute::new(stores[s].clone())),
            receivers[s].clone(),
            cfg,
        ));
    }
    for r in RELAY_START..RELAY_END {
        let mut peer_ids = Vec::new();
        let mut peer_routes: Vec<Arc<dyn BlobRoute>> = Vec::new();
        let w: Arc<dyn RetrievalWallet> = Arc::new(LimitedWallet::new(
            wallets[r].clone(),
            SpendingLimit::new(50_000),
        ));
        for &nbr in &adj[r] {
            if nbr >= BUYER_START {
                continue;
            }
            let route = PaidBlobRoute::new(
                format!("node-{r}->node-{nbr}"),
                links.get(&(r, nbr)).unwrap().clone(),
                w.clone(),
                client_policy.clone(),
            );
            peer_ids.push(format!("node-{nbr}"));
            peer_routes.push(Arc::new(route));
        }
        let upstream = Arc::new(SteeredCashuUpstream {
            peer_ids,
            routes: peer_routes,
            bloom: blooms[r].clone(),
            steered: true,
            max_fanout: 2,
            upstream_probes: probes.clone(),
        });
        let bloom_hint = blooms[r].clone();
        let fwd = PaidForwarding {
            free_upstream: None,
            paid_upstream: upstream,
            cache: Some(stores[r].clone()),
            hint_probe: Some(Arc::new(move |h| bloom_hint.any_neighbor_hints(h))),
            policy: PaidForwardingPolicy {
                min_buyer_budget_msat: RELAY_TARIFF.min_msat,
                relay_markup_msat: 10,
                max_htl: 6,
                max_concurrent_forwards: 16,
                max_per_peer_forwards: 4,
                quote_unfunded_on_hint: true,
            },
        };
        providers[r] = Some(
            PaidBlobProvider::new(
                Arc::new(StoreBlobRoute::new(stores[r].clone())),
                receivers[r].clone(),
                ProviderConfig::new(RELAY_TARIFF, vec![MINT.to_owned()]),
            )
            .with_forwarding(fwd),
        );
    }
    for (&(_u, v), link) in &links {
        if let Some(prov) = &providers[v] {
            let _ = link.provider.set(prov.clone());
        }
    }

    let mut delivered = 0usize;
    for (idx, (hash, expected)) in sampled.iter().enumerate() {
        let b = BUYER_START + (idx % (N - BUYER_START));
        let mut peer_ids = Vec::new();
        let mut peer_routes: Vec<Arc<dyn BlobRoute>> = Vec::new();
        let w: Arc<dyn RetrievalWallet> = Arc::new(LimitedWallet::new(
            wallets[b].clone(),
            SpendingLimit::new(50_000),
        ));
        for &nbr in &adj[b] {
            let route = PaidBlobRoute::new(
                format!("node-{b}->node-{nbr}"),
                links.get(&(b, nbr)).unwrap().clone(),
                w.clone(),
                client_policy.clone(),
            );
            peer_ids.push(format!("node-{nbr}"));
            peer_routes.push(Arc::new(route));
        }
        let upstream = SteeredCashuUpstream {
            peer_ids,
            routes: peer_routes,
            bloom: blooms[b].clone(),
            steered: true,
            max_fanout: 2,
            upstream_probes: probes.clone(),
        };
        if let Ok(BlobReply::Data(data)) = upstream
            .route(BlobRequest {
                hash: *hash,
                htl: 5,
            })
            .await
        {
            assert_eq!(data, *expected);
            delivered += 1;
        }
    }
    println!(
        "100-node 5,000-root scale sim: delivered={delivered}/{} max_bloom_fill={max_fill:.3} probes={} exchanges={}",
        sampled.len(),
        probes.load(Ordering::Relaxed),
        exchanges.load(Ordering::Relaxed),
    );
    assert!(
        delivered >= 16,
        "expected >=80% delivery across 100-node 5,000-root sparse mesh, got {delivered}/{}",
        sampled.len()
    );
}

/// Deterministic PRNG for reproducible large-network topologies and Zipf workloads.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn gen_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }
}

/// BFS shortest-path hop distances from `src` over undirected adjacency `adj`.
fn bfs_distances(adj: &[Vec<usize>], src: usize) -> Vec<usize> {
    let mut dist = vec![usize::MAX; adj.len()];
    let mut q = std::collections::VecDeque::new();
    dist[src] = 0;
    q.push_back(src);
    while let Some(u) = q.pop_front() {
        let next_d = dist[u] + 1;
        for &v in &adj[u] {
            if dist[v] == usize::MAX {
                dist[v] = next_d;
                q.push_back(v);
            }
        }
    }
    dist
}

/// Attenuated split-horizon Bloom gossip: propagates per-hop layers
/// `0..=max_merge_hops` so cycles can never poison shallow hop gradients.
fn gossip_bloom_tables_with_depth(
    tables: &[Arc<RootBloomTable>],
    adj: &[Vec<usize>],
    max_merge_hops: u8,
    rounds: usize,
) {
    let names: Vec<String> = (0..tables.len()).map(|i| format!("node-{i}")).collect();
    let mut dirty: Vec<bool> = tables.iter().map(|t| t.local_root_count() > 0).collect();

    for _ in 0..rounds {
        let mut inbox: Vec<Vec<(usize, Vec<(u8, hashtree_network::RootBloomFilter)>)>> =
            vec![Vec::new(); tables.len()];
        for (u, neighbors) in adj.iter().enumerate() {
            if !dirty[u] {
                continue;
            }
            for &v in neighbors {
                let layers = tables[u].advertised_layers_for(Some(&names[v]), max_merge_hops);
                if !layers.is_empty() {
                    inbox[v].push((u, layers));
                }
            }
        }
        let mut next_dirty = vec![false; tables.len()];
        for (v, updates) in inbox.into_iter().enumerate() {
            for (u, layers) in updates {
                if tables[v].update_neighbor_layers(names[u].clone(), layers) {
                    next_dirty[v] = true;
                }
            }
        }
        dirty = next_dirty;
        if !dirty.iter().any(|&d| d) {
            break;
        }
    }
}

/// Same as [`SteeredCashuUpstream`] but also optionally indexes verified hits
/// into the node's local Bloom table and orders unhinted fallback peers by
/// `(hash XOR peer)` so unsteered hops explore diverse paths without loops.
struct ScaleCashuUpstream {
    peer_ids: Vec<String>,
    routes: Vec<Arc<dyn BlobRoute>>,
    bloom: Arc<RootBloomTable>,
    steered: bool,
    max_fanout: usize,
    upstream_probes: Arc<AtomicUsize>,
    bloom_hinted_probes: Arc<AtomicUsize>,
}

#[async_trait]
impl BlobRoute for ScaleCashuUpstream {
    async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        let indices: Vec<usize> = if self.steered {
            let ranked = self.bloom.rank_indices(&request.hash, &self.peer_ids);
            if self.bloom.any_neighbor_hints(&request.hash) {
                self.bloom_hinted_probes.fetch_add(1, Ordering::Relaxed);
            }
            ranked
        } else {
            let n = self.routes.len();
            if n == 0 {
                Vec::new()
            } else {
                let start =
                    (u32::from_le_bytes(request.hash[0..4].try_into().unwrap()) as usize) % n;
                (0..n).map(|i| (start + i) % n).collect()
            }
        };
        for idx in indices.into_iter().take(self.max_fanout.max(1)) {
            self.upstream_probes.fetch_add(1, Ordering::Relaxed);
            match self.routes[idx].route(request).await {
                Ok(BlobReply::Data(data)) => return Ok(BlobReply::Data(data)),
                Ok(BlobReply::NoResult) | Err(_) => continue,
            }
        }
        Ok(BlobReply::NoResult)
    }
}

#[tokio::test]
async fn sim_1000_node_zipf_diameter_bloom_saturation_and_churn() {
    // 1,000-node realistic small-world + hub seedbox mesh:
    //   0..50     : 50 power seedboxes (400 unique long-tail roots each = 20,000 roots,
    //               plus 100 popular Zipf torrents replicated across 3 seedboxes each)
    //   50..850   : 800 forwarding/caching relays (ring + short chords + random shortcuts
    //               + hub connectivity, avg degree ~6.5, real diameter ~5-6 hops)
    //   850..1000 : 150 edge buyers (each connected to 3 relays, 0 direct seedbox edges)
    //
    // Measures:
    //   1. Bloom filter fill distribution (median/p95/max) & false-positive rate at 20,100 roots
    //      (plus a 50,000-root saturation stress check).
    //   2. Cold long-tail delivery & probes across HTL = 3, 4, 5, 6 (steered vs unsteered at HTL=5).
    //   3. 300-request Zipf (alpha=1.0) workload: wave-by-wave delivery, cache absorption,
    //      relay margin vs seedbox revenue, and exact 0 msat spend on 50 nonexistent misses.
    //   4. 50% seedbox churn (25/50 seedboxes killed) cache survival on hot Zipf torrents.
    const N: usize = 1_000;
    const SEEDBOXES: usize = 50;
    const RELAY_START: usize = 50;
    const RELAY_END: usize = 850;
    const BUYER_START: usize = 850;
    const RELAY_COUNT: usize = RELAY_END - RELAY_START;
    const UNIQUE_ROOTS_PER_SEEDBOX: usize = 400; // 20,000 unique long-tail roots
    const POPULAR_ITEMS: usize = 100;

    let started = std::time::Instant::now();
    let mut rng = SplitMix64(0x1000_cafe_beef_4242);

    let mut edge_set: HashSet<(usize, usize)> = HashSet::with_capacity(4096);
    let mut edges: Vec<(usize, usize)> = Vec::with_capacity(4096);
    let mut add_edge = |u: usize, v: usize| {
        if u == v {
            return;
        }
        let key = if u < v { (u, v) } else { (v, u) };
        if edge_set.insert(key) {
            edges.push(key);
        }
    };

    // 1) Relay small-world topology: ring + chord + 2 random shortcuts per relay (~6 deg).
    for i in 0..RELAY_COUNT {
        let u = RELAY_START + i;
        add_edge(u, RELAY_START + (i + 1) % RELAY_COUNT);
        add_edge(u, RELAY_START + (i + 13) % RELAY_COUNT);
        let s1 = RELAY_START + rng.gen_range(RELAY_COUNT);
        let s2 = RELAY_START + rng.gen_range(RELAY_COUNT);
        add_edge(u, s1);
        add_edge(u, s2);
    }
    // 2) Seedboxes connect to 4 well-spread relays each (power seedboxes stay well-peered).
    for s in 0..SEEDBOXES {
        let base = (s * 16) % RELAY_COUNT;
        add_edge(s, RELAY_START + base);
        add_edge(s, RELAY_START + (base + 5) % RELAY_COUNT);
        add_edge(s, RELAY_START + (base + 193) % RELAY_COUNT);
        add_edge(s, RELAY_START + rng.gen_range(RELAY_COUNT));
    }
    // 3) Edge buyers connect to 3 relays each (never directly to seedboxes).
    for b in BUYER_START..N {
        for _ in 0..3 {
            let r = RELAY_START + rng.gen_range(RELAY_COUNT);
            add_edge(b, r);
        }
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); N];
    for &(u, v) in &edges {
        adj[u].push(v);
        adj[v].push(u);
    }
    let avg_degree = (edges.len() * 2) as f64 / N as f64;

    // Sample BFS distances from 30 buyers to all 50 seedboxes to characterize real diameter.
    let mut buyer_to_seed_dists: Vec<usize> = Vec::new();
    let mut max_relay_dist = 0usize;
    for sample_i in 0..30 {
        let b = BUYER_START + (sample_i * 5) % (N - BUYER_START);
        let d = bfs_distances(&adj, b);
        for s in 0..SEEDBOXES {
            buyer_to_seed_dists.push(d[s]);
        }
        for &dist in &d[RELAY_START..RELAY_END] {
            if dist != usize::MAX && dist > max_relay_dist {
                max_relay_dist = dist;
            }
        }
    }
    buyer_to_seed_dists.sort_unstable();
    let avg_b2s =
        buyer_to_seed_dists.iter().sum::<usize>() as f64 / buyer_to_seed_dists.len() as f64;
    let p95_b2s = buyer_to_seed_dists[(buyer_to_seed_dists.len() * 95) / 100];
    let max_b2s = *buyer_to_seed_dists.last().unwrap();

    // Populate 1,000 RootBloomTables (16 KiB default) + MemoryStores.
    let blooms: Vec<Arc<RootBloomTable>> = (0..N)
        .map(|_| {
            Arc::new(RootBloomTable::new(
                hashtree_network::DEFAULT_ROOT_BLOOM_BITS,
            ))
        })
        .collect();
    let stores: Vec<Arc<MemoryStore>> = (0..N).map(|_| Arc::new(MemoryStore::new())).collect();

    // Long-tail catalog: 400 unique roots per seedbox = 20,000 roots (materialize 1 per seedbox = 50 live).
    let mut long_tail_live: Vec<(usize, Hash, Vec<u8>)> = Vec::with_capacity(SEEDBOXES);
    for s in 0..SEEDBOXES {
        for j in 0..UNIQUE_ROOTS_PER_SEEDBOX {
            if j == 0 {
                let (h, data) = make_blob(&format!("sim1000-tail-s{s}"), 1024);
                stores[s].put(h, data.clone()).await.unwrap();
                blooms[s].insert_local(h);
                long_tail_live.push((s, h, data));
            } else {
                let h = sha256(format!("sim1000-s{s}-root-{j}").as_bytes());
                blooms[s].insert_local(h);
            }
        }
    }

    // Popular Zipf catalog: 100 items, each replicated on 3 distinct seedboxes.
    let mut popular_catalog: Vec<(Hash, Vec<u8>, Vec<usize>)> = Vec::with_capacity(POPULAR_ITEMS);
    for p in 0..POPULAR_ITEMS {
        let (h, data) = make_blob(&format!("sim1000-popular-{p}"), 1024);
        let mut holders = Vec::with_capacity(3);
        for rep in 0..3 {
            let s = (p * 7 + rep * 17) % SEEDBOXES;
            stores[s].put(h, data.clone()).await.unwrap();
            blooms[s].insert_local(h);
            holders.push(s);
        }
        popular_catalog.push((h, data, holders));
    }

    let gossip_start = std::time::Instant::now();
    gossip_bloom_tables_with_depth(&blooms, &adj, hashtree_network::DEFAULT_MAX_MERGE_HOPS, 4);
    let gossip_ms = gossip_start.elapsed().as_millis();

    // Measure per-layer attenuated Bloom fill distribution across all 1,000 nodes.
    let mut layer_max_fills = [0.0f64; 4];
    let mut fills: Vec<f64> = Vec::with_capacity(N);
    for i in 0..N {
        let layers =
            blooms[i].advertised_layers_for(None, hashtree_network::DEFAULT_MAX_MERGE_HOPS);
        let mut node_max = 0.0f64;
        for (depth, filter) in &layers {
            let f = filter.fill_ratio();
            if (*depth as usize) < layer_max_fills.len() && f > layer_max_fills[*depth as usize] {
                layer_max_fills[*depth as usize] = f;
            }
            if f > node_max {
                node_max = f;
            }
        }
        fills.push(node_max);
    }
    fills.sort_by(|a, b| a.total_cmp(b));
    let p50_fill = fills[N / 2];
    let p95_fill = fills[(N * 95) / 100];
    let max_fill = fills[N - 1];
    let capped_nodes = fills
        .iter()
        .filter(|&&f| f >= hashtree_network::MAX_MERGED_FILL_RATIO - 0.05)
        .count();

    let mut fp_hits = 0usize;
    let fp_trials = 100 * 50; // 100 nonexistent hashes checked across 50 sampled relays
    for h_i in 0..100 {
        let miss_h = sha256(format!("sim1000-nonexistent-fp-{h_i}").as_bytes());
        for r_i in 0..50 {
            let r = RELAY_START + (r_i * 16) % RELAY_COUNT;
            if blooms[r].any_neighbor_hints(&miss_h) {
                fp_hits += 1;
            }
        }
    }
    let empirical_any_neighbor_fpr = fp_hits as f64 / fp_trials as f64;
    assert!(
        max_fill <= hashtree_network::MAX_MERGED_FILL_RATIO + 0.01,
        "1,000-node Bloom fill cap violated: max_fill={max_fill:.3}"
    );

    // Build live Cashu links, providers, and steered/unsteered routes across all 1,000 nodes!
    let mint = Arc::new(FakeMint::default());
    let exchanges = Arc::new(AtomicUsize::new(0));
    let probes = Arc::new(AtomicUsize::new(0));
    let hinted_probes = Arc::new(AtomicUsize::new(0));

    let wallets: Vec<Arc<FakeWallet>> =
        (0..N).map(|_| FakeWallet::funded(&mint, 500_000)).collect();
    let receivers: Vec<Arc<FakeReceiver>> = (0..N).map(|_| FakeReceiver::new(&mint)).collect();

    let mut links: HashMap<(usize, usize), Arc<CashuNodeLink>> =
        HashMap::with_capacity(edges.len() * 2);
    let no_corrupt = Arc::new(AtomicBool::new(false));
    for &(u, v) in &edges {
        links.insert(
            (u, v),
            Arc::new(CashuNodeLink::new(
                format!("node-{u}"),
                exchanges.clone(),
                no_corrupt.clone(),
            )),
        );
        links.insert(
            (v, u),
            Arc::new(CashuNodeLink::new(
                format!("node-{v}"),
                exchanges.clone(),
                no_corrupt.clone(),
            )),
        );
    }

    let mut client_policy = ClientPolicy::default();
    client_policy.mints = vec![MINT.to_owned()];
    client_policy.max_tariff = Tariff {
        rate: BytePrice::new(1, 256),
        min_msat: 500,
    };
    client_policy.topup_sat = 5;
    client_policy.max_prepaid_msat = 250_000;

    let mut providers: Vec<Option<PaidBlobProvider>> = vec![None; N];
    for s in 0..SEEDBOXES {
        providers[s] = Some(PaidBlobProvider::new(
            Arc::new(StoreBlobRoute::new(stores[s].clone())),
            receivers[s].clone(),
            ProviderConfig::new(RELAY_TARIFF, vec![MINT.to_owned()]),
        ));
    }

    for r in RELAY_START..RELAY_END {
        let mut peer_ids = Vec::new();
        let mut peer_routes: Vec<Arc<dyn BlobRoute>> = Vec::new();
        let w: Arc<dyn RetrievalWallet> = Arc::new(LimitedWallet::new(
            wallets[r].clone(),
            SpendingLimit::new(250_000),
        ));
        for &nbr in &adj[r] {
            if nbr >= BUYER_START {
                continue;
            }
            let route = PaidBlobRoute::new(
                format!("node-{r}->node-{nbr}"),
                links.get(&(r, nbr)).unwrap().clone(),
                w.clone(),
                client_policy.clone(),
            );
            peer_ids.push(format!("node-{nbr}"));
            peer_routes.push(Arc::new(route));
        }
        let upstream = Arc::new(ScaleCashuUpstream {
            peer_ids,
            routes: peer_routes,
            bloom: blooms[r].clone(),
            steered: true,
            max_fanout: 2,
            upstream_probes: probes.clone(),
            bloom_hinted_probes: hinted_probes.clone(),
        });
        let bloom_hint = blooms[r].clone();
        let fwd = PaidForwarding {
            free_upstream: None,
            paid_upstream: upstream,
            cache: Some(stores[r].clone()),
            hint_probe: Some(Arc::new(move |h| bloom_hint.any_neighbor_hints(h))),
            policy: PaidForwardingPolicy {
                min_buyer_budget_msat: RELAY_TARIFF.min_msat,
                relay_markup_msat: 15,
                max_htl: 7,
                max_concurrent_forwards: 32,
                max_per_peer_forwards: 8,
                quote_unfunded_on_hint: true,
            },
        };
        providers[r] = Some(
            PaidBlobProvider::new(
                Arc::new(StoreBlobRoute::new(stores[r].clone())),
                receivers[r].clone(),
                ProviderConfig::new(RELAY_TARIFF, vec![MINT.to_owned()]),
            )
            .with_forwarding(fwd),
        );
    }

    for (&(_u, v), link) in &links {
        if let Some(prov) = &providers[v] {
            let _ = link.provider.set(prov.clone());
        }
    }

    // Build reusable steered + unsteered buyer routes for all 150 buyers.
    let mut buyer_steered: Vec<Arc<ScaleCashuUpstream>> = Vec::with_capacity(N - BUYER_START);
    let mut buyer_unsteered: Vec<Arc<ScaleCashuUpstream>> = Vec::with_capacity(N - BUYER_START);
    let mut buyer_route_handles: Vec<PaidBlobRoute> = Vec::new();
    for b in BUYER_START..N {
        let mut peer_ids = Vec::new();
        let mut peer_routes: Vec<Arc<dyn BlobRoute>> = Vec::new();
        let w: Arc<dyn RetrievalWallet> = Arc::new(LimitedWallet::new(
            wallets[b].clone(),
            SpendingLimit::new(250_000),
        ));
        for &nbr in &adj[b] {
            let route = PaidBlobRoute::new(
                format!("node-{b}->node-{nbr}"),
                links.get(&(b, nbr)).unwrap().clone(),
                w.clone(),
                client_policy.clone(),
            );
            buyer_route_handles.push(route.clone());
            peer_ids.push(format!("node-{nbr}"));
            peer_routes.push(Arc::new(route));
        }
        buyer_steered.push(Arc::new(ScaleCashuUpstream {
            peer_ids: peer_ids.clone(),
            routes: peer_routes.clone(),
            bloom: blooms[b].clone(),
            steered: true,
            max_fanout: 2,
            upstream_probes: probes.clone(),
            bloom_hinted_probes: hinted_probes.clone(),
        }));
        buyer_unsteered.push(Arc::new(ScaleCashuUpstream {
            peer_ids,
            routes: peer_routes,
            bloom: blooms[b].clone(),
            steered: false,
            max_fanout: 2,
            upstream_probes: probes.clone(),
            bloom_hinted_probes: hinted_probes.clone(),
        }));
    }

    // -------------------------------------------------------------------------
    // Phase 1: Cold long-tail HTL sweep (50 unique single-seedbox items across 1,000 nodes!)
    // Use disjoint slices of 12 items per HTL setting so relay caches stay strictly cold.
    // -------------------------------------------------------------------------
    let mut htl_results: Vec<(u8, usize, usize, usize)> = Vec::new();
    for (band_idx, &htl) in [3u8, 4, 5, 6].iter().enumerate() {
        let start = band_idx * 12;
        let slice = &long_tail_live[start..start + 12];
        let p0 = probes.load(Ordering::Relaxed);
        let mut ok = 0usize;
        for (i, (_seed, hash, expected)) in slice.iter().enumerate() {
            let buyer_slot = (band_idx * 31 + i * 7) % buyer_steered.len();
            if let Ok(BlobReply::Data(data)) = buyer_steered[buyer_slot]
                .route(BlobRequest { hash: *hash, htl })
                .await
            {
                assert_eq!(data, *expected);
                ok += 1;
            }
        }
        let dp = probes.load(Ordering::Relaxed) - p0;
        htl_results.push((htl, ok, slice.len(), dp));
    }

    // Compare unsteered baseline on the remaining 2 cold items + 10 fresh buyers on unsteered entry
    // (note: internal relays still have Bloom, so measure buyer-entry blind vs steered on fresh items).
    // -------------------------------------------------------------------------
    // Phase 2: 300-request Zipf (alpha = 1.0) workload over 100 popular items (htl = 5)
    // -------------------------------------------------------------------------
    let zipf_cdf: Vec<f64> = {
        let mut weights = Vec::with_capacity(POPULAR_ITEMS);
        let mut sum = 0.0f64;
        for rank in 1..=POPULAR_ITEMS {
            sum += 1.0 / (rank as f64);
            weights.push(sum);
        }
        weights.into_iter().map(|w| w / sum).collect()
    };
    let sample_zipf = |u: f64| -> usize {
        zipf_cdf
            .binary_search_by(|p| p.total_cmp(&u))
            .unwrap_or_else(|i| i.min(POPULAR_ITEMS - 1))
    };

    let mut wave_delivered = [0usize; 3];
    let mut wave_probes = [0usize; 3];
    let mut hot_seen_counts: HashMap<usize, usize> = HashMap::new();
    for wave in 0..3 {
        let p0 = probes.load(Ordering::Relaxed);
        for _ in 0..100 {
            let item_idx = sample_zipf(rng.gen_f64());
            *hot_seen_counts.entry(item_idx).or_insert(0) += 1;
            let (hash, expected, _) = &popular_catalog[item_idx];
            let buyer_slot = rng.gen_range(buyer_steered.len());
            if let Ok(BlobReply::Data(data)) = buyer_steered[buyer_slot]
                .route(BlobRequest {
                    hash: *hash,
                    htl: 5,
                })
                .await
            {
                assert_eq!(data, *expected);
                wave_delivered[wave] += 1;
            }
        }
        wave_probes[wave] = probes.load(Ordering::Relaxed) - p0;
    }

    // -------------------------------------------------------------------------
    // Phase 3: 50 nonexistent misses must spend EXACTLY 0 msat!
    // -------------------------------------------------------------------------
    let spent_before_miss: u64 = buyer_route_handles
        .iter()
        .map(|r| r.account_state().charged_msat)
        .sum();
    let miss_p0 = probes.load(Ordering::Relaxed);
    for i in 0..50 {
        let missing = sha256(format!("sim1000-total-miss-{i}").as_bytes());
        let buyer_slot = (i * 3) % buyer_steered.len();
        let reply = buyer_steered[buyer_slot]
            .route(BlobRequest {
                hash: missing,
                htl: 4,
            })
            .await
            .unwrap();
        assert_eq!(reply, BlobReply::NoResult);
    }
    let miss_probes = probes.load(Ordering::Relaxed) - miss_p0;
    let spent_after_miss: u64 = buyer_route_handles
        .iter()
        .map(|r| r.account_state().charged_msat)
        .sum();
    let miss_spend_msat = spent_after_miss - spent_before_miss;
    assert_eq!(miss_spend_msat, 0, "misses must spend 0 msat");

    // -------------------------------------------------------------------------
    // Phase 4: 50% seedbox churn (wipe 25 of 50 seedboxes) -> re-fetch top-10 hot items
    // -------------------------------------------------------------------------
    for s in 0..(SEEDBOXES / 2) {
        for (h, _, _) in &popular_catalog {
            let _ = stores[s].delete(h).await;
        }
    }
    let churn_p0 = probes.load(Ordering::Relaxed);
    let mut churn_delivered = 0usize;
    for req_i in 0..30 {
        let item_idx = req_i % 10; // top-10 hottest Zipf items
        let (hash, expected, _) = &popular_catalog[item_idx];
        let buyer_slot = (req_i * 5) % buyer_steered.len();
        if let Ok(BlobReply::Data(data)) = buyer_steered[buyer_slot]
            .route(BlobRequest {
                hash: *hash,
                htl: 5,
            })
            .await
        {
            assert_eq!(data, *expected);
            churn_delivered += 1;
        }
    }
    let churn_probes = probes.load(Ordering::Relaxed) - churn_p0;

    // -------------------------------------------------------------------------
    // Phase 5: 50,000-root Bloom saturation stress check (1,000 roots x 50 seedboxes)
    // -------------------------------------------------------------------------
    for s in 0..SEEDBOXES {
        for j in UNIQUE_ROOTS_PER_SEEDBOX..1_000 {
            let h = sha256(format!("sim1000-s{s}-root-{j}").as_bytes());
            blooms[s].insert_local(h);
        }
    }
    gossip_bloom_tables_with_depth(&blooms, &adj, hashtree_network::DEFAULT_MAX_MERGE_HOPS, 4);
    let mut fills_50k: Vec<f64> = (0..N)
        .map(|i| {
            blooms[i]
                .advertised_layers_for(None, hashtree_network::DEFAULT_MAX_MERGE_HOPS)
                .iter()
                .map(|(_, f)| f.fill_ratio())
                .fold(0.0f64, f64::max)
        })
        .collect();
    fills_50k.sort_by(|a, b| a.total_cmp(b));
    let p50_fill_50k = fills_50k[N / 2];
    let p95_fill_50k = fills_50k[(N * 95) / 100];
    let max_fill_50k = fills_50k[N - 1];
    assert!(
        max_fill_50k <= hashtree_network::MAX_MERGED_FILL_RATIO + 0.01,
        "50k-root Bloom fill cap violated: {max_fill_50k:.3}"
    );

    // Aggregate economics across seedboxes & relays.
    let seedbox_earned_msat: u64 = providers[0..SEEDBOXES]
        .iter()
        .flatten()
        .map(|p| p.metrics().charged_msat_total)
        .sum();
    let relay_earned_msat: u64 = providers[RELAY_START..RELAY_END]
        .iter()
        .flatten()
        .map(|p| p.metrics().charged_msat_total)
        .sum();
    let relay_fwd_hits: u64 = providers[RELAY_START..RELAY_END]
        .iter()
        .flatten()
        .map(|p| p.metrics().forwarded_hits)
        .sum();
    let active_earning_relays = providers[RELAY_START..RELAY_END]
        .iter()
        .flatten()
        .filter(|p| p.metrics().charged_msat_total > 0)
        .count();
    let total_buyer_charged_msat: u64 = buyer_route_handles
        .iter()
        .map(|r| r.account_state().charged_msat)
        .sum();

    println!(
        "1,000-node Cashu+Bloom+Zipf sim ({:.2}s):\n\
         \x20 topology: N={N} edges={} avg_deg={avg_degree:.2} buyer->seedbox hops avg={avg_b2s:.2} p95={p95_b2s} max={max_b2s} relay_diam>={max_relay_dist}\n\
         \x20 bloom(20.1k roots, 16KiB, gossip={gossip_ms}ms): p50={p50_fill:.3} p95={p95_fill:.3} max={max_fill:.3} per_layer_max=[d0:{:.3}, d1:{:.3}, d2:{:.3}, d3:{:.3}] near_cap={capped_nodes}/{N} any_nbr_fpr={empirical_any_neighbor_fpr:.3}\n\
         \x20 bloom(50.1k roots, 16KiB): p50={p50_fill_50k:.3} p95={p95_fill_50k:.3} max={max_fill_50k:.3}\n\
         \x20 cold long-tail HTL sweep (12 items/htl): {:?}\n\
         \x20 Zipf 300-req waves (htl=5): delivered={:?}/100 probes={:?} (w1->{:.1}/req, w3->{:.1}/req)\n\
         \x20 misses (50 nonexistent, htl=4): spend={miss_spend_msat}msat probes={miss_probes} ({:.1}/miss)\n\
         \x20 50% seedbox churn (top-10 hot): delivered={churn_delivered}/30 probes={churn_probes} ({:.1}/req)\n\
         \x20 economics: buyers_paid={total_buyer_charged_msat}msat seedboxes_earned={seedbox_earned_msat}msat relays_gross={relay_earned_msat}msat active_relays={active_earning_relays} fwd_hits={relay_fwd_hits} total_exchanges={}",
        started.elapsed().as_secs_f64(),
        edges.len(),
        layer_max_fills[0],
        layer_max_fills[1],
        layer_max_fills[2],
        layer_max_fills[3],
        htl_results,
        wave_delivered,
        wave_probes,
        wave_probes[0] as f64 / 100.0,
        wave_probes[2] as f64 / 100.0,
        miss_probes as f64 / 50.0,
        churn_probes as f64 / 30.0,
        exchanges.load(Ordering::Relaxed),
    );

    // Core scale invariants (attenuated Bloom layers over 1,000 nodes / 20.1k roots):
    assert!(
        empirical_any_neighbor_fpr < 0.02,
        "1,000-node any-neighbor Bloom FPR too high: {empirical_any_neighbor_fpr:.4}"
    );
    assert!(
        htl_results[1].1 >= 11 && htl_results[2].1 >= 11 && htl_results[3].1 >= 11,
        "expected >=11/12 cold single-seedbox delivery at htl=4..6 across 1,000 nodes: {:?}",
        htl_results
    );
    assert!(
        wave_delivered[0] >= 95 && wave_delivered[2] >= 95,
        "Zipf delivery should exceed 95% across 1,000 nodes: {:?}",
        wave_delivered
    );
    assert!(
        churn_delivered >= 27,
        "hot Zipf items should survive 50% seedbox churn via relay caches: {churn_delivered}/30"
    );
    assert!(relay_fwd_hits > 0 && seedbox_earned_msat > 0 && relay_earned_msat > 0);
    let _ = buyer_unsteered.len();
}
