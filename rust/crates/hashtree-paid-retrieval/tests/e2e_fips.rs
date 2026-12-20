//! End to end between FIPS endpoints: a client with a test wallet reads
//! through a `BlobRouter` from a provider that serves only against payment,
//! over the paid blob service and with the provider's ledger on disk.

mod common;

use std::io::ErrorKind;
use std::net::{SocketAddr, SocketAddrV4};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{FakeMint, FakeReceiver, FakeWallet, Seller, MINT, TARIFF};
use fips_core::config::{RoutingMode, TransportInstances};
use fips_core::{Config, FipsEndpoint, PeerIdentity, UdpConfig};
use hashtree_core::{Hash, MemoryStore, Store};
use hashtree_network::{BlobRouteEntry, BlobRouter, BlobRouterConfig};
use hashtree_paid_retrieval::{
    discovered_paid_providers, AccountId, ClientPolicy, FileLedgerStore, FipsPaidBlobService,
    FipsPaidConfig, FipsPaidError, FipsPaidTransport, LimitedWallet, PaidBlobRoute, Reply, Request,
    SpendingLimit, PAID_BLOB_CAPABILITY, PAID_BLOB_SERVICE_PORT,
};
use tokio::time::timeout;

const CONVERGENCE_TIMEOUT: Duration = Duration::from_secs(10);
const TWO_MIB: usize = 2 * 1024 * 1024;

async fn endpoint(rendezvous_addr: SocketAddrV4, product_scope: &str) -> Arc<FipsEndpoint> {
    keyed_endpoint(rendezvous_addr, product_scope, None).await
}

async fn keyed_endpoint(
    rendezvous_addr: SocketAddrV4,
    product_scope: &str,
    key: Option<&fips_core::identity::Identity>,
) -> Arc<FipsEndpoint> {
    let mut config = Config::new();
    config.node.discovery.nostr.enabled = false;
    config.node.discovery.lan.enabled = false;
    config.node.discovery.local.rendezvous_addr = rendezvous_addr;
    config.node.routing.mode = RoutingMode::ReplyLearned;
    config.transports.udp = TransportInstances::Single(UdpConfig {
        bind_addr: Some("127.0.0.1:0".to_string()),
        advertise_on_nostr: Some(false),
        public: Some(false),
        ..UdpConfig::default()
    });
    let builder = FipsEndpoint::builder();
    let builder = match key {
        Some(key) => builder.identity_nsec(fips_core::identity::encode_nsec(
            &key.keypair().secret_key(),
        )),
        None => builder,
    };
    Arc::new(
        builder
            .config(config)
            .discovery_scope(product_scope)
            .local_rendezvous()
            .without_system_tun()
            .bind()
            .await
            .unwrap(),
    )
}

fn rendezvous_addr() -> SocketAddrV4 {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    match socket.local_addr().unwrap() {
        SocketAddr::V4(addr) => addr,
        SocketAddr::V6(_) => unreachable!(),
    }
}

/// Wait until `client` sees `provider` advertise the paid blob service and
/// has a session with it.
async fn discover(client: &FipsEndpoint, provider: &FipsEndpoint) -> PeerIdentity {
    let npub = provider.npub().to_owned();
    let found = timeout(CONVERGENCE_TIMEOUT, async {
        loop {
            let providers = discovered_paid_providers(client).unwrap();
            let advertised = providers.into_iter().find(|peer| peer.npub() == npub);
            let peers = client.peers().await.unwrap();
            let connected = peers.iter().any(|peer| peer.npub == npub && peer.connected);
            match advertised.filter(|_| connected) {
                Some(peer) => break peer,
                None => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    });
    found.await.expect("the paid provider was not discovered")
}

/// Start the provider on its ledger. A provider that was stopped a moment
/// ago may still be letting go of it.
async fn open_seller(
    ledger: &Path,
    mint: &Arc<FakeMint>,
    receiver: &Arc<FakeReceiver>,
    grace_msat: u64,
) -> Seller {
    let opened = timeout(CONVERGENCE_TIMEOUT, async {
        loop {
            match FileLedgerStore::open(ledger) {
                Ok(store) => break Arc::new(store),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                Err(error) => panic!("the ledger did not open: {error}"),
            }
        }
    });
    let ledger = opened.await.expect("the ledger stayed in use");
    Seller::durable(mint, receiver, ledger, |config| {
        config.grace_msat = grace_msat
    })
}

/// Bind the provider's service. The endpoint releases the port of a service
/// that was stopped a moment ago on its own time.
async fn serve(endpoint: &Arc<FipsEndpoint>, seller: &Seller) -> FipsPaidBlobService {
    let config = FipsPaidConfig::default();
    let bound = timeout(CONVERGENCE_TIMEOUT, async {
        loop {
            let provider = seller.provider.clone();
            match FipsPaidBlobService::serve_advertised(endpoint.clone(), provider, config, 100)
                .await
            {
                Ok(service) => break service,
                Err(FipsPaidError::Transport(_)) => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                Err(error) => panic!("the paid service did not bind: {error}"),
            }
        }
    });
    bound.await.expect("the service port stayed taken")
}

async fn ask(transport: &FipsPaidTransport, account: AccountId, hash: Hash) -> Reply {
    let request = Request::Get {
        hash: hash.into(),
        account: Some(account),
        max_msat: u64::MAX,
        htl: 0,
        payment: None,
    };
    Reply::decode(&transport.request(request.encode()).await.unwrap()).unwrap()
}

#[tokio::test]
async fn a_client_with_a_wallet_retrieves_blobs_from_a_paying_only_provider_over_fips() {
    let rendezvous = rendezvous_addr();
    let provider_endpoint = endpoint(rendezvous, "paid-provider").await;
    let client_endpoint = endpoint(rendezvous, "paid-client").await;

    let ledger = tempfile::tempdir().unwrap();
    let mint = Arc::new(FakeMint::default());
    let receiver = FakeReceiver::new(&mint);
    let seller = open_seller(ledger.path(), &mint, &receiver, 0).await;
    let (first, first_data) = seller.add(1, TWO_MIB).await;
    let (second, second_data) = seller.add(2, 300_000).await;
    let service = serve(&provider_endpoint, &seller).await;

    // The client finds the provider by its capability and pays through its
    // own wallet, held to a limit.
    let buyer = FipsPaidBlobService::client(client_endpoint.clone(), FipsPaidConfig::default())
        .await
        .unwrap();
    let provider_peer = discover(&client_endpoint, &provider_endpoint).await;
    let adverts = client_endpoint.local_instance_advertisements().unwrap();
    let advert = adverts
        .iter()
        .find(|advert| advert.npub == provider_endpoint.npub())
        .unwrap();
    let capability = advert.capability(PAID_BLOB_CAPABILITY).unwrap();
    assert_eq!(capability.fsp_port, Some(PAID_BLOB_SERVICE_PORT));
    // A paying-only provider does not offer the free blob service.
    assert!(advert.capability("hashtree.blob/1").is_none());

    let funded = FakeWallet::funded(&mint, 50);
    let limit = SpendingLimit::new(10);
    let wallet = Arc::new(LimitedWallet::new(funded.clone(), limit.clone()));
    let policy = ClientPolicy {
        max_tariff: TARIFF,
        mints: vec![MINT.to_owned()],
        topup_sat: 5,
        ..ClientPolicy::default()
    };
    let transport = Arc::new(buyer.transport_to(provider_peer));
    let paid = PaidBlobRoute::new("seller", transport, wallet, policy);
    let cache = Arc::new(MemoryStore::new());
    let router = BlobRouter::new(
        vec![BlobRouteEntry::new("paid:seller", Arc::new(paid.clone()))],
        Some(cache.clone()),
        BlobRouterConfig {
            request_timeout: Duration::from_secs(20),
            ..BlobRouterConfig::default()
        },
    )
    .unwrap();

    assert_eq!(
        router.get(&first, None).await.unwrap(),
        Some(first_data.clone())
    );
    assert_eq!(router.get(&second, None).await.unwrap(), Some(second_data));
    assert_eq!(router.get(&[9; 32], None).await.unwrap(), None);

    // One 5 sat top-up paid for both: 2048 msat and 1000 msat (the minimum).
    assert_eq!(funded.payments(), 1);
    assert_eq!((limit.spent_sat(), limit.remaining_sat()), (5, 5));
    assert_eq!(receiver.received(), 5);
    let account = paid.account_state();
    assert_eq!(
        (account.credited_msat, account.charged_msat),
        (5_000, 3_048)
    );
    assert_eq!((account.balance_msat, account.loss_msat()), (1_952, 0));
    assert_eq!(cache.get(&first).await.unwrap(), Some(first_data));

    // More requests at once than the provider seats one peer for: the
    // client queues them and none fails.
    let transport = buyer.transport_to(provider_peer);
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let transport = transport.clone();
        requests.spawn(async move { ask(&transport, [5; 32], [9; 32]).await });
    }
    while let Some(reply) = requests.join_next().await {
        assert!(matches!(reply.unwrap(), Reply::NoResult { .. }));
    }

    // The provider goes away without a goodbye and comes back on its ledger.
    drop(service);
    drop(seller);
    let seller = open_seller(ledger.path(), &mint, &receiver, 0).await;
    let sold = seller.provider.accounts();
    assert_eq!((sold[0].paid_msat, sold[0].charged_msat), (5_000, 3_048));
    let (third, third_data) = seller.add(3, 500_000).await;
    let service = serve(&provider_endpoint, &seller).await;

    // The prepaid balance still buys, with no new payment.
    assert_eq!(router.get(&third, None).await.unwrap(), Some(third_data));
    assert_eq!(funded.payments(), 1);
    assert_eq!(paid.account_state().balance_msat, 952);
    assert_eq!(receiver.redemptions(), 1);

    drop(router);
    drop(paid);
    buyer.shutdown().await.unwrap();
    service.shutdown().await.unwrap();
    client_endpoint.shutdown().await.unwrap();
    provider_endpoint.shutdown().await.unwrap();
}

#[tokio::test]
async fn grace_is_bound_to_the_peer_that_fips_authenticated() {
    let rendezvous = rendezvous_addr();
    let provider_endpoint = endpoint(rendezvous, "grace-provider").await;
    let first_endpoint = endpoint(rendezvous, "grace-first").await;
    let second_endpoint = endpoint(rendezvous, "grace-second").await;

    let ledger = tempfile::tempdir().unwrap();
    let mint = Arc::new(FakeMint::default());
    let receiver = FakeReceiver::new(&mint);
    let seller = open_seller(ledger.path(), &mint, &receiver, 1_500).await;
    let (hash, data) = seller.add(6, 4_096).await;
    let (other, _) = seller.add(7, 4_096).await;
    let service = serve(&provider_endpoint, &seller).await;

    let config = FipsPaidConfig::default();
    let first = FipsPaidBlobService::client(first_endpoint.clone(), config)
        .await
        .unwrap();
    let second = FipsPaidBlobService::client(second_endpoint.clone(), config)
        .await
        .unwrap();
    let first_peer = discover(&first_endpoint, &provider_endpoint).await;
    let first = first.transport_to(first_peer);
    let second_peer = discover(&second_endpoint, &provider_endpoint).await;
    let second = second.transport_to(second_peer);

    // An authenticated peer is served before it pays.
    let Reply::Data {
        balance_msat,
        data: served,
        ..
    } = ask(&first, [1; 32], hash).await
    else {
        panic!("grace covers the first blob");
    };
    assert_eq!((balance_msat, served), (-1_000, data));
    // Its debt counts, and a second account gives the same peer nothing.
    let Reply::Quote(quote) = ask(&first, [1; 32], other).await else {
        panic!("grace is exhausted");
    };
    assert_eq!((quote.balance_msat, quote.grace_msat), (-1_000, 1_500));
    let Reply::Quote(quote) = ask(&first, [2; 32], other).await else {
        panic!("one grace per peer");
    };
    assert_eq!(quote.grace_msat, 0);
    // Another peer has its own.
    assert!(matches!(
        ask(&second, [3; 32], other).await,
        Reply::Data {
            balance_msat: -1_000,
            ..
        }
    ));

    // The binding outlives a provider restart: no second grace for a peer.
    service.shutdown().await.unwrap();
    drop(seller);
    let seller = open_seller(ledger.path(), &mint, &receiver, 1_500).await;
    seller.add(7, 4_096).await;
    let service = serve(&provider_endpoint, &seller).await;
    let Reply::Quote(quote) = ask(&first, [2; 32], other).await else {
        panic!("one grace per peer, across restarts");
    };
    assert_eq!(quote.grace_msat, 0);
    let Reply::Quote(quote) = ask(&first, [1; 32], other).await else {
        panic!("the debt is still owed");
    };
    assert_eq!((quote.balance_msat, quote.grace_msat), (-1_000, 1_500));

    service.shutdown().await.unwrap();
    for endpoint in [first_endpoint, second_endpoint, provider_endpoint] {
        endpoint.shutdown().await.unwrap();
    }
}

/// Native credit shares a journal with VPN and FIPS service obligations.
/// A private transfer returns the exact bytes and clears against reciprocal
/// VPN service using only signatures of the same two identities.
#[cfg(feature = "peer-credit")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_credit_over_fips_nets_against_vpn_service() {
    use fips_core::identity::Identity;
    use hashtree_core::{sha256, BlobReply, BlobRequest, BlobRoute};
    use hashtree_paid_retrieval::credit::{CreditAccount, CreditBlobProvider, CreditBlobRoute};
    use peer_payments::{
        Account, AccountStore, Agreement, Book, Buyer, Controller, Keypair, Limits, PurchaseIntent,
        SpendingLimits,
    };
    use std::sync::Mutex;
    let dir = tempfile::tempdir().unwrap();
    let a = Identity::generate();
    let b = Identity::generate();
    let key = |peer: &Identity| {
        Keypair::from_seckey_slice(
            &secp256k1::Secp256k1::signing_only(),
            &peer.keypair().secret_key().secret_bytes(),
        )
        .unwrap()
    };
    let open = |name, me: &Identity, peer: &Identity| {
        let owner = me.pubkey().to_string();
        let book = Account::new(
            Book::new(&owner, Limits::default(), [peer.pubkey().to_string()]).unwrap(),
            Buyer::new(&owner, SpendingLimits::default()).unwrap(),
        )
        .unwrap();
        Arc::new(Mutex::new(
            AccountStore::create(dir.path().join(name), book).unwrap(),
        ))
    };
    let aj = open("a", &a, &b);
    let bj = open("b", &b, &a);
    let rendezvous = rendezvous_addr();
    let ae = keyed_endpoint(rendezvous, "private-credit", Some(&a)).await;
    let be = keyed_endpoint(rendezvous, "private-credit", Some(&b)).await;
    let source = Arc::new(MemoryStore::new());
    let bytes = vec![53; 256 * 1024];
    let hash = sha256(&bytes);
    source.put(hash, bytes.clone()).await.unwrap();
    let seller =
        CreditBlobProvider::new(source, CreditAccount::new(bj.clone(), key(&b)).unwrap(), 2)
            .unwrap();
    let provider = FipsPaidBlobService::credit(be.clone(), Some(seller), FipsPaidConfig::default())
        .await
        .unwrap();
    let client = FipsPaidBlobService::credit(ae.clone(), None, FipsPaidConfig::default())
        .await
        .unwrap();
    let peer = PeerIdentity::from_npub(&be.npub()).unwrap();
    let route = CreditBlobRoute::new(
        CreditAccount::new(aj.clone(), key(&a)).unwrap(),
        peer.pubkey().to_string(),
        Arc::new(client.transport_to(peer)),
        2,
        Arc::new(MemoryStore::new()),
    )
    .unwrap();
    assert_eq!(
        timeout(
            Duration::from_secs(15),
            route.route(BlobRequest { hash, htl: 0 })
        )
        .await
        .unwrap()
        .unwrap(),
        BlobReply::Data(bytes)
    );
    {
        let mut aj = aj.lock().unwrap();
        let mut bj = bj.lock().unwrap();
        assert_eq!(bj.book().available_claims().next().unwrap().1, 2);
        assert_eq!(aj.book().available_debts().next().unwrap().1, 2);
        let ak = key(&a);
        let bk = key(&b);
        let mut ac = Controller::new(&mut aj, &ak).unwrap();
        let mut bc = Controller::new(&mut bj, &bk).unwrap();
        let a_id = a.pubkey().to_string();
        let b_id = b.pubkey().to_string();
        let terms = Agreement {
            id: "reciprocal-vpn".into(),
            payer: b_id.clone(),
            provider: a_id.clone(),
            service: "vpn.exit.upload_bytes".into(),
            resource: "tunnel".into(),
            max_units: 1024,
            price_sat: 2,
            price_per_units: 1024,
            max_amount_sat: 2,
            created_at: 1,
            expires_at: 10,
        };
        let offer = ac.offer(terms, 2).unwrap();
        let intent = PurchaseIntent {
            provider: &a_id,
            service: "vpn.exit.upload_bytes",
            resource: "tunnel",
            units: 1024,
            max_price_sat: 2,
            price_per_units: 1024,
            max_amount_sat: 2,
            max_duration_secs: 10,
        };
        let accepted = bc.accept_offer(&offer, &intent, 2).unwrap();
        let mut allowance = ac.open(&offer, &accepted, 2).unwrap().allowance.unwrap();
        assert!(allowance.admit(1024, 2));
        let receipt = bc.receipt("reciprocal-vpn", 1024, true).unwrap();
        let ack = ac.receive_receipt(&receipt, 1024).unwrap();
        bc.acknowledge(&ack).unwrap();
        let (left, right, peer) = if a_id < b_id {
            (&mut ac, &mut bc, &b_id)
        } else {
            (&mut bc, &mut ac, &a_id)
        };
        let proposal = left.propose_netting(peer).unwrap().unwrap();
        let acceptance = right.accept_netting(&proposal).unwrap();
        left.finish_netting(&acceptance).unwrap();
        assert!(aj.book().available_claims().next().is_none());
        assert!(bj.book().available_claims().next().is_none());
    }
    client.shutdown().await.unwrap();
    provider.shutdown().await.unwrap();
    ae.shutdown().await.unwrap();
    be.shutdown().await.unwrap();
}

async fn udp_chain_endpoint(
    product_scope: &str,
    key: Option<&fips_core::identity::Identity>,
) -> (Arc<FipsEndpoint>, String) {
    let mut config = Config::new();
    config.node.discovery.nostr.enabled = false;
    config.node.discovery.lan.enabled = false;
    config.node.routing.mode = RoutingMode::ReplyLearned;
    config.transports.udp = TransportInstances::Single(UdpConfig {
        bind_addr: Some("127.0.0.1:0".to_string()),
        advertise_on_nostr: Some(false),
        public: Some(false),
        ..UdpConfig::default()
    });
    let builder = FipsEndpoint::builder();
    let builder = match key {
        Some(key) => builder.identity_nsec(fips_core::identity::encode_nsec(
            &key.keypair().secret_key(),
        )),
        None => builder,
    };
    let ep = Arc::new(
        builder
            .config(config)
            .discovery_scope(product_scope)
            .without_system_tun()
            .bind()
            .await
            .unwrap(),
    );
    let addrs = ep.bound_udp_listen_addrs().await.unwrap();
    (ep, addrs[0].to_string())
}

async fn set_chain_peers(ep: &FipsEndpoint, peers: &[(&FipsEndpoint, &str)]) {
    let cfgs: Vec<fips_core::config::PeerConfig> = peers
        .iter()
        .map(|(target, addr)| fips_core::config::PeerConfig {
            npub: target.npub().to_owned(),
            addresses: vec![fips_core::config::PeerAddress::new(
                "udp",
                (*addr).to_owned(),
            )],
            ..Default::default()
        })
        .collect();
    ep.update_peers(cfgs).await.unwrap();
}

async fn wait_peer_connected(from: &FipsEndpoint, target: &FipsEndpoint) -> PeerIdentity {
    let target_npub = target.npub().to_owned();
    timeout(CONVERGENCE_TIMEOUT, async {
        loop {
            let peers = from.peers().await.unwrap();
            if peers.iter().any(|p| p.npub == target_npub && p.connected) {
                break PeerIdentity::from_npub(&target_npub).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("peer did not connect")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_node_cashu_multihop_over_fips_forwards_caches_and_survives_origin_stop() {
    use hashtree_core::{BlobReply, BlobRequest, BlobRoute, StoreBlobRoute};
    use hashtree_paid_retrieval::{
        PaidBlobProvider, PaidForwarding, PaidForwardingPolicy, ProviderConfig,
    };

    let scope = format!("cashu-multihop-{}", std::process::id());
    let (ep_a, addr_a) = udp_chain_endpoint(&scope, None).await;
    let (ep_b, addr_b) = udp_chain_endpoint(&scope, None).await;
    let (ep_c, addr_c) = udp_chain_endpoint(&scope, None).await;
    set_chain_peers(&ep_a, &[(&ep_b, &addr_b)]).await;
    set_chain_peers(&ep_b, &[(&ep_a, &addr_a), (&ep_c, &addr_c)]).await;
    set_chain_peers(&ep_c, &[(&ep_b, &addr_b)]).await;

    let mint = Arc::new(FakeMint::default());
    let store_b = Arc::new(MemoryStore::new());
    let store_c = Arc::new(MemoryStore::new());
    let payload = b"live-fips-three-node-cashu-multihop-blob".to_vec();
    let hash = hashtree_core::sha256(&payload);
    store_c.put(hash, payload.clone()).await.unwrap();

    // Node C: origin seedbox serving local store only.
    let c_sales = Arc::new(std::sync::Mutex::new(Vec::<(Hash, u64, u64)>::new()));
    let c_sales_hook = Arc::clone(&c_sales);
    let prov_c = PaidBlobProvider::new(
        Arc::new(StoreBlobRoute::new(store_c.clone())),
        FakeReceiver::new(&mint),
        ProviderConfig::new(TARIFF, vec![MINT.to_owned()]),
    )
    .with_on_sale(Arc::new(move |h, bytes, msat| {
        c_sales_hook.lock().unwrap().push((*h, bytes, msat));
    }));
    let svc_c = FipsPaidBlobService::serve(ep_c.clone(), prov_c.clone(), FipsPaidConfig::default())
        .await
        .unwrap();
    let peer_c = wait_peer_connected(&ep_b, &ep_c).await;

    // Node B: relay with Cashu wallet to buy from C, forwarding local misses (`htl > 0`) and caching.
    let wallet_b = Arc::new(LimitedWallet::new(
        FakeWallet::funded(&mint, 100),
        SpendingLimit::new(100),
    ));
    let mut policy = ClientPolicy::default();
    policy.mints = vec![MINT.to_owned()];
    policy.max_tariff = TARIFF;
    policy.topup_sat = 2;

    // We need B's service bound so B can open a transport to C AND serve A on the same service.
    let mut cfg_b = ProviderConfig::new(TARIFF, vec![MINT.to_owned()]);
    cfg_b.grace_msat = 0;

    // Bind B client-first or use a separate forwarder route via B's service factory:
    // Use an Arc<OnceLock<PaidBlobRoute>> so B's PaidBlobProvider forwards over B's own FipsPaidBlobService!
    let bc_route_slot: Arc<std::sync::OnceLock<Arc<PaidBlobRoute>>> =
        Arc::new(std::sync::OnceLock::new());
    struct DeferredRoute(Arc<std::sync::OnceLock<Arc<PaidBlobRoute>>>);
    #[async_trait::async_trait]
    impl BlobRoute for DeferredRoute {
        async fn route(
            &self,
            request: BlobRequest,
        ) -> Result<BlobReply, hashtree_core::StoreError> {
            let route = self
                .0
                .get()
                .ok_or_else(|| hashtree_core::StoreError::Other("unwired".into()))?;
            route.route(request).await
        }
    }

    let fwd_b = PaidForwarding {
        free_upstream: None,
        paid_upstream: Arc::new(DeferredRoute(bc_route_slot.clone())),
        cache: Some(store_b.clone()),
        hint_probe: None,
        policy: PaidForwardingPolicy {
            min_buyer_budget_msat: TARIFF.min_msat,
            relay_markup_msat: 0,
            max_htl: 4,
            max_concurrent_forwards: 8,
            max_per_peer_forwards: 4,
            quote_unfunded_on_hint: true,
        },
    };
    let b_cached = Arc::new(std::sync::Mutex::new(Vec::<Hash>::new()));
    let b_cached_hook = Arc::clone(&b_cached);
    let b_sales = Arc::new(std::sync::Mutex::new(Vec::<(Hash, u64, u64)>::new()));
    let b_sales_hook = Arc::clone(&b_sales);
    let prov_b = PaidBlobProvider::new(
        Arc::new(StoreBlobRoute::new(store_b.clone())),
        FakeReceiver::new(&mint),
        cfg_b,
    )
    .with_forwarding(fwd_b)
    .with_on_sale(Arc::new(move |h, bytes, msat| {
        b_sales_hook.lock().unwrap().push((*h, bytes, msat));
    }))
    .with_on_cached_forward(Arc::new(move |h| {
        b_cached_hook.lock().unwrap().push(*h);
    }));
    let svc_b = FipsPaidBlobService::serve(ep_b.clone(), prov_b.clone(), FipsPaidConfig::default())
        .await
        .unwrap();
    let route_bc = Arc::new(PaidBlobRoute::new(
        "b->c",
        Arc::new(svc_b.transport_to(peer_c)),
        wallet_b,
        policy.clone(),
    ));
    let _ = bc_route_slot.set(route_bc);

    // Node A: buyer connected ONLY to B over real FIPS UDP+TCP.
    let peer_b = wait_peer_connected(&ep_a, &ep_b).await;
    let svc_a = FipsPaidBlobService::client(ep_a.clone(), FipsPaidConfig::default())
        .await
        .unwrap();
    let wallet_a = Arc::new(LimitedWallet::new(
        FakeWallet::funded(&mint, 100),
        SpendingLimit::new(100),
    ));
    let route_ab = PaidBlobRoute::new(
        "a->b",
        Arc::new(svc_a.transport_to(peer_b)),
        wallet_a,
        policy,
    );

    // 1. HTL=0 cannot forward past B -> NoResult, zero spend.
    assert_eq!(
        timeout(
            Duration::from_secs(15),
            route_ab.route(BlobRequest { hash, htl: 0 })
        )
        .await
        .unwrap()
        .unwrap(),
        BlobReply::NoResult
    );
    assert_eq!(route_ab.account_state().charged_msat, 0);

    // 2. HTL=2 traverses A -> B -> C over real FIPS! B pays C, caches locally, charges A!
    assert_eq!(
        timeout(
            Duration::from_secs(15),
            route_ab.route(BlobRequest { hash, htl: 2 })
        )
        .await
        .unwrap()
        .unwrap(),
        BlobReply::Data(payload.clone())
    );
    assert_eq!(store_b.get(&hash).await.unwrap(), Some(payload.clone()));
    assert_eq!(prov_b.metrics().forwarded_hits, 1);
    assert_eq!(prov_c.metrics().served_blobs, 1);
    assert!(prov_b.metrics().charged_msat_total > 0);
    assert!(prov_c.metrics().charged_msat_total > 0);
    assert_eq!(*b_cached.lock().unwrap(), vec![hash]);
    assert_eq!(b_sales.lock().unwrap().len(), 1);
    assert_eq!(b_sales.lock().unwrap()[0].0, hash);
    assert_eq!(c_sales.lock().unwrap().len(), 1);
    assert_eq!(c_sales.lock().unwrap()[0].0, hash);

    // 3. Shut down origin seedbox C! B must STILL serve the cached blob at HTL=0!
    svc_c.shutdown().await.unwrap();
    ep_c.shutdown().await.unwrap();
    assert_eq!(
        timeout(
            Duration::from_secs(15),
            route_ab.route(BlobRequest { hash, htl: 0 })
        )
        .await
        .unwrap()
        .unwrap(),
        BlobReply::Data(payload)
    );

    svc_a.shutdown().await.unwrap();
    svc_b.shutdown().await.unwrap();
    ep_a.shutdown().await.unwrap();
    ep_b.shutdown().await.unwrap();
}

#[cfg(feature = "peer-credit")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_node_peer_credit_multihop_over_fips_quotes_forwards_and_caches() {
    use hashtree_core::{BlobReply, BlobRequest, BlobRoute};
    use hashtree_paid_retrieval::credit::{
        CreditAccount, CreditBlobProvider, CreditBlobRoute, CreditForwarding, CreditJournal,
        CreditKey,
    };
    use peer_payments::{Account, Book, Buyer, Limits, SpendingLimits};
    use std::sync::Mutex;

    let scope = format!("credit-multihop-{}", std::process::id());
    let dir = tempfile::tempdir().unwrap();
    let id_a = fips_core::identity::Identity::generate();
    let id_b = fips_core::identity::Identity::generate();
    let id_c = fips_core::identity::Identity::generate();
    let (ep_a, addr_a) = udp_chain_endpoint(&scope, Some(&id_a)).await;
    let (ep_b, addr_b) = udp_chain_endpoint(&scope, Some(&id_b)).await;
    let (ep_c, addr_c) = udp_chain_endpoint(&scope, Some(&id_c)).await;
    set_chain_peers(&ep_a, &[(&ep_b, &addr_b)]).await;
    set_chain_peers(&ep_b, &[(&ep_a, &addr_a), (&ep_c, &addr_c)]).await;
    set_chain_peers(&ep_c, &[(&ep_b, &addr_b)]).await;

    let to_key = |id: &fips_core::identity::Identity| {
        CreditKey::from_seckey_slice(
            &secp256k1::Secp256k1::signing_only(),
            &id.keypair().secret_bytes(),
        )
        .unwrap()
    };
    let make_acc = |name: &str, id: &fips_core::identity::Identity, peers: Vec<String>| {
        let owner = id.pubkey().to_string();
        let book = Account::new(
            Book::new(&owner, Limits::default(), peers).unwrap(),
            Buyer::new(&owner, SpendingLimits::default()).unwrap(),
        )
        .unwrap();
        let j = Arc::new(Mutex::new(
            CreditJournal::create(dir.path().join(name), book).unwrap(),
        ));
        CreditAccount::new(j, to_key(id)).unwrap()
    };

    let acc_a = make_acc("a.sqlite", &id_a, vec![id_b.pubkey().to_string()]);
    let acc_b = make_acc(
        "b.sqlite",
        &id_b,
        vec![id_a.pubkey().to_string(), id_c.pubkey().to_string()],
    );
    let acc_c = make_acc("c.sqlite", &id_c, vec![id_b.pubkey().to_string()]);

    let store_a = Arc::new(MemoryStore::new());
    let store_b = Arc::new(MemoryStore::new());
    let store_c = Arc::new(MemoryStore::new());
    let payload = b"live-fips-three-node-credit-multihop".to_vec();
    let hash = hashtree_core::sha256(&payload);
    store_c.put(hash, payload.clone()).await.unwrap();

    // Node C serves locally at 1 sat.
    let c_credit_sales = Arc::new(std::sync::Mutex::new(Vec::<(Hash, u64)>::new()));
    let c_credit_sales_hook = Arc::clone(&c_credit_sales);
    let prov_c = CreditBlobProvider::new(store_c.clone(), acc_c.clone(), 1)
        .unwrap()
        .with_on_sale(Arc::new(move |h, msat| {
            c_credit_sales_hook.lock().unwrap().push((*h, msat));
        }));
    let svc_c = FipsPaidBlobService::credit(
        ep_c.clone(),
        Some(prov_c.clone()),
        FipsPaidConfig::default(),
    )
    .await
    .unwrap();

    let peer_c = wait_peer_connected(&ep_b, &ep_c).await;

    // Bind B's credit service, wiring B -> C forwarding with 1 sat margin (total = 2 sat).
    let bc_slot: Arc<std::sync::OnceLock<Arc<CreditBlobRoute>>> =
        Arc::new(std::sync::OnceLock::new());
    struct DeferredCredit(Arc<std::sync::OnceLock<Arc<CreditBlobRoute>>>);
    #[async_trait::async_trait]
    impl hashtree_paid_retrieval::credit::CreditForwardRoute for DeferredCredit {
        async fn quote_upstream(
            &self,
            hash: Hash,
            htl: u8,
            max_sat: u64,
        ) -> Result<Option<u64>, hashtree_core::StoreError> {
            self.0
                .get()
                .ok_or_else(|| hashtree_core::StoreError::Other("unwired".into()))?
                .quote_upstream(hash, htl, max_sat)
                .await
        }
        async fn fetch_upstream(
            &self,
            hash: Hash,
            htl: u8,
            max_sat: u64,
        ) -> Result<BlobReply, hashtree_core::StoreError> {
            self.0
                .get()
                .ok_or_else(|| hashtree_core::StoreError::Other("unwired".into()))?
                .fetch_upstream(hash, htl, max_sat)
                .await
        }
    }
    let mut fwd_b = CreditForwarding::new(vec![Arc::new(DeferredCredit(bc_slot.clone()))]);
    fwd_b.margin_sat = 1;
    let b_credit_cached = Arc::new(std::sync::Mutex::new(Vec::<Hash>::new()));
    let b_credit_cached_hook = Arc::clone(&b_credit_cached);
    let b_credit_sales = Arc::new(std::sync::Mutex::new(Vec::<(Hash, u64)>::new()));
    let b_credit_sales_hook = Arc::clone(&b_credit_sales);
    let prov_b = CreditBlobProvider::new(store_b.clone(), acc_b.clone(), 1)
        .unwrap()
        .with_forwarding(fwd_b)
        .with_on_sale(Arc::new(move |h, msat| {
            b_credit_sales_hook.lock().unwrap().push((*h, msat));
        }))
        .with_on_cached_forward(Arc::new(move |h| {
            b_credit_cached_hook.lock().unwrap().push(*h);
        }));
    let svc_b = FipsPaidBlobService::credit(
        ep_b.clone(),
        Some(prov_b.clone()),
        FipsPaidConfig::default(),
    )
    .await
    .unwrap();
    let route_bc = Arc::new(
        CreditBlobRoute::new(
            acc_b.clone(),
            peer_c.pubkey().to_string(),
            Arc::new(svc_b.transport_to(peer_c)),
            4,
            store_b.clone(),
        )
        .unwrap(),
    );
    let _ = bc_slot.set(route_bc);

    let peer_b = wait_peer_connected(&ep_a, &ep_b).await;
    let svc_a = FipsPaidBlobService::credit(ep_a.clone(), None, FipsPaidConfig::default())
        .await
        .unwrap();
    let route_ab = CreditBlobRoute::new(
        acc_a.clone(),
        peer_b.pubkey().to_string(),
        Arc::new(svc_a.transport_to(peer_b)),
        4,
        store_a.clone(),
    )
    .unwrap();

    // Missing hash costs 0 sat across A, B, C.
    let missing = hashtree_core::sha256(b"fips-credit-missing");
    assert_eq!(
        timeout(
            Duration::from_secs(15),
            route_ab.route(BlobRequest {
                hash: missing,
                htl: 2
            })
        )
        .await
        .unwrap()
        .unwrap(),
        BlobReply::NoResult
    );
    assert_eq!(acc_a.balance_sat().unwrap(), (0, 0));
    assert_eq!(acc_b.balance_sat().unwrap(), (0, 0));
    assert_eq!(acc_c.balance_sat().unwrap(), (0, 0));

    // Real multihop fetch A -> B -> C over FIPS TCP port 39021!
    assert_eq!(
        timeout(
            Duration::from_secs(15),
            route_ab.route(BlobRequest { hash, htl: 2 })
        )
        .await
        .unwrap()
        .unwrap(),
        BlobReply::Data(payload.clone())
    );
    assert_eq!(store_b.get(&hash).await.unwrap(), Some(payload));
    // Exact double-entry accounting: A owes B 2 sat, B claims 2 sat & owes C 1 sat, C claims 1 sat!
    assert_eq!(acc_a.balance_sat().unwrap(), (0, 2));
    assert_eq!(acc_b.balance_sat().unwrap(), (2, 1));
    assert_eq!(acc_c.balance_sat().unwrap(), (1, 0));
    assert_eq!(prov_b.metrics().forwarded_hits, 1);
    assert_eq!(*b_credit_cached.lock().unwrap(), vec![hash]);
    assert_eq!(*b_credit_sales.lock().unwrap(), vec![(hash, 2_000)]);
    assert_eq!(*c_credit_sales.lock().unwrap(), vec![(hash, 1_000)]);

    svc_a.shutdown().await.unwrap();
    svc_b.shutdown().await.unwrap();
    svc_c.shutdown().await.unwrap();
    ep_a.shutdown().await.unwrap();
    ep_b.shutdown().await.unwrap();
    ep_c.shutdown().await.unwrap();
}
