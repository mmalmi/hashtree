#![cfg(feature = "libtorrent")]

use hashtree_bittorrent::{
    Format, Metadata, NetworkOptions, PaidClientConfig, PaidSeedConfig, Seed, SellerIdentity,
    Snapshot, Torrent,
};
use hashtree_core::{DirEntry, HashTree, HashTreeConfig, LinkType, MemoryStore};
use hashtree_paid_retrieval::{
    test_support::{FakeMint, FakeReceiver, FakeWallet, MINT},
    BytePrice, ClientPolicy, LimitedWallet, PaidSeller, ProviderConfig, SpendingLimit, Tariff,
};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const TARIFF: Tariff = Tariff {
    rate: BytePrice::new(1, 1024),
    min_msat: 50,
};

fn python() -> String {
    std::env::var("HASHTREE_BITTORRENT_PYTHON").unwrap_or_else(|_| "python3".into())
}

fn reference_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference_client.py")
}

fn payload() -> Vec<u8> {
    (0..110_013)
        .map(|i| ((i * 29 + i / 131 + 7) % 256) as u8)
        .collect()
}

struct RefClient {
    child: Child,
    log: PathBuf,
}

impl Drop for RefClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_ref_client(
    mode: &str,
    root: &Path,
    torrent: &Path,
    ready: &Path,
    extra: &str,
) -> RefClient {
    let log = ready.with_extension("log");
    let output = std::fs::File::create(&log).unwrap();
    let child = Command::new(python())
        .arg(reference_script())
        .arg(mode)
        .arg(root)
        .arg(torrent)
        .arg(ready)
        .arg(extra)
        .stdout(Stdio::from(output.try_clone().unwrap()))
        .stderr(Stdio::from(output))
        .spawn()
        .expect("install libtorrent's Python binding and set HASHTREE_BITTORRENT_PYTHON");
    RefClient { child, log }
}

async fn wait_ref_ready(client: &mut RefClient, path: &Path) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            if let Ok(bytes) = std::fs::read(path) {
                if let Ok(value) = serde_json::from_slice(&bytes) {
                    return value;
                }
            }
            if let Some(status) = client.child.try_wait().unwrap() {
                panic!(
                    "reference client exited {status}: {}",
                    std::fs::read_to_string(&client.log).unwrap()
                );
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "reference client timed out: {}",
            std::fs::read_to_string(&client.log).unwrap()
        )
    })
}

async fn wait_port(seed: &Seed) -> u16 {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let port = seed.stats().await.unwrap().port;
            if port != 0 {
                return port;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

async fn make_snapshot() -> (Snapshot, hashtree_core::Cid) {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()).with_chunk_size(7777));
    let (a, a_size) = tree.put(&vec![17; 513]).await.unwrap();
    let (b, b_size) = tree.put(&payload()).await.unwrap();
    let (empty, _) = tree.put(b"").await.unwrap();
    let nested = tree
        .put_directory(vec![DirEntry::from_cid("b.bin", &b)
            .with_size(b_size)
            .with_link_type(LinkType::File)])
        .await
        .unwrap();
    let root = tree
        .put_directory(vec![
            DirEntry::from_cid("a.bin", &a).with_size(a_size),
            DirEntry::from_cid("empty", &empty),
            DirEntry::from_cid("nested", &nested).with_link_type(LinkType::Dir),
        ])
        .await
        .unwrap();
    (Snapshot::new(store, root, "bundle", true).await.unwrap(), b)
}

/// Real loopback BitTorrent TCP proxy that inspects BEP 10 `ht_pay` frames on the wire,
/// checks that bearer secrets never appear in plaintext, and can drop a specific
/// Nth encrypted reply frame from seller -> buyer to exercise real lost-reply recovery.
struct WireProxy {
    addr: SocketAddr,
    stats: Arc<WireProxyStats>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct WireProxyStats {
    saw_ht_pay_handshake: AtomicBool,
    saw_plaintext_cashu: AtomicBool,
    encrypted_s2c_frames: AtomicUsize,
    dropped_s2c_frames: AtomicUsize,
    native_piece_messages: AtomicUsize,
    s2c_drop_seq: Mutex<Option<usize>>,
}

impl Drop for WireProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WireProxy {
    async fn start(target: SocketAddr, drop_s2c_encrypted_index: Option<usize>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stats = Arc::new(WireProxyStats {
            s2c_drop_seq: Mutex::new(drop_s2c_encrypted_index),
            ..Default::default()
        });
        let st = stats.clone();
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let st = st.clone();
                tokio::spawn(async move {
                    let Ok(server) = TcpStream::connect(target).await else {
                        return;
                    };
                    let _ = proxy_bt_connection(client, server, st).await;
                });
            }
        });
        Self { addr, stats, task }
    }
}

async fn proxy_bt_connection(
    mut client: TcpStream,
    mut server: TcpStream,
    stats: Arc<WireProxyStats>,
) -> std::io::Result<()> {
    // Forward initial 68-byte plaintext BitTorrent handshakes in both directions.
    // If libtorrent probes MSE/PE first (first byte != 19), close immediately so
    // it falls back to plaintext BitTorrent, proving `ht_pay` protects bearer
    // secrets even on a plaintext BitTorrent TCP stream.
    let (mut cr, mut cw) = client.split();
    let (mut sr, mut sw) = server.split();
    let mut c_hs = [0u8; 68];
    cr.read_exact(&mut c_hs[..1]).await?;
    if c_hs[0] != 19 {
        return Ok(());
    }
    cr.read_exact(&mut c_hs[1..]).await?;
    if &c_hs[1..20] != b"BitTorrent protocol" {
        return Ok(());
    }
    sw.write_all(&c_hs).await?;
    let mut s_hs = [0u8; 68];
    sr.read_exact(&mut s_hs).await?;
    cw.write_all(&s_hs).await?;

    let client_ht_pay_id = Arc::new(AtomicUsize::new(0));
    let server_ht_pay_id = Arc::new(AtomicUsize::new(0));

    let c_id_1 = client_ht_pay_id.clone();
    let s_id_1 = server_ht_pay_id.clone();
    let stats1 = stats.clone();
    let c2s = async move {
        loop {
            let mut len_buf = [0u8; 4];
            if cr.read_exact(&mut len_buf).await.is_err() {
                break;
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut body = vec![0u8; len];
            if len > 0 && cr.read_exact(&mut body).await.is_err() {
                break;
            }
            if len >= 2 && body[0] == 20 {
                if body[1] == 0 {
                    if let Some(id) = parse_ht_pay_ext_id(&body[2..]) {
                        c_id_1.store(id as usize, Ordering::SeqCst);
                        stats1.saw_ht_pay_handshake.store(true, Ordering::SeqCst);
                    }
                } else if body[1] as usize == s_id_1.load(Ordering::SeqCst) {
                    if body[2..]
                        .windows(6)
                        .any(|w| w == b"cashuA" || w == b"cashuB")
                    {
                        stats1.saw_plaintext_cashu.store(true, Ordering::SeqCst);
                    }
                }
            }
            sw.write_all(&len_buf).await?;
            if len > 0 {
                sw.write_all(&body).await?;
            }
        }
        Ok::<(), std::io::Error>(())
    };

    let c_id_2 = client_ht_pay_id.clone();
    let s_id_2 = server_ht_pay_id.clone();
    let stats2 = stats.clone();
    let s2c = async move {
        loop {
            let mut len_buf = [0u8; 4];
            if sr.read_exact(&mut len_buf).await.is_err() {
                break;
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut body = vec![0u8; len];
            if len > 0 && sr.read_exact(&mut body).await.is_err() {
                break;
            }
            if len >= 1 && body[0] == 7 {
                stats2.native_piece_messages.fetch_add(1, Ordering::SeqCst);
            }
            let mut drop_frame = false;
            if len >= 2 && body[0] == 20 {
                if body[1] == 0 {
                    if let Some(id) = parse_ht_pay_ext_id(&body[2..]) {
                        s_id_2.store(id as usize, Ordering::SeqCst);
                        stats2.saw_ht_pay_handshake.store(true, Ordering::SeqCst);
                    }
                } else if body[1] as usize == c_id_2.load(Ordering::SeqCst) && len >= 3 {
                    if body[2..]
                        .windows(6)
                        .any(|w| w == b"cashuA" || w == b"cashuB")
                    {
                        stats2.saw_plaintext_cashu.store(true, Ordering::SeqCst);
                    }
                    // Tag 0x03 is an encrypted channel frame (after 0x02 ServerHello).
                    if body[2] == 0x03 {
                        let seq = stats2.encrypted_s2c_frames.fetch_add(1, Ordering::SeqCst) + 1;
                        let mut target_drop = stats2.s2c_drop_seq.lock().unwrap();
                        if *target_drop == Some(seq) {
                            *target_drop = None;
                            drop_frame = true;
                            stats2.dropped_s2c_frames.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            }
            if !drop_frame {
                cw.write_all(&len_buf).await?;
                if len > 0 {
                    cw.write_all(&body).await?;
                }
            }
        }
        Ok::<(), std::io::Error>(())
    };

    let _ = tokio::join!(c2s, s2c);
    Ok(())
}

fn parse_ht_pay_ext_id(bencode: &[u8]) -> Option<u8> {
    use hashtree_paid_retrieval::bencode::Value;
    let (Value::Dict(dict), _) = hashtree_paid_retrieval::bencode::decode_prefix(bencode).ok()?
    else {
        return None;
    };
    let Value::Dict(m) = dict.get(&b"m"[..])? else {
        return None;
    };
    let id = m.get(&b"ht_pay"[..])?.as_int()?;
    u8::try_from(id).ok().filter(|&v| v > 0)
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_loopback_swarm_paid_v1_piece_lost_reply_retry_and_stock_free_transfer() {
    let dir = tempfile::tempdir().unwrap();
    let (snapshot, _) = make_snapshot().await;
    let meta = Metadata::create(snapshot, Format::V1, 32768).await.unwrap();
    let torrent_path = dir.path().join("bundle.torrent");
    std::fs::write(&torrent_path, meta.torrent_bytes().unwrap()).unwrap();

    let mint = Arc::new(FakeMint::default());
    let receiver = FakeReceiver::new(&mint);
    let seller = PaidSeller::new(
        receiver.clone(),
        ProviderConfig::new(TARIFF, vec![MINT.to_owned()]),
    );
    let seller_id = SellerIdentity::generate();
    let seller_pk = seller_id.public_key();

    // Mixed seeder (`paying_only = false`): serves ordinary stock clients freely without
    // payment messages, while gating `ht_pay`-capable peers per piece behind payment.
    let seed = Seed::start_paid(
        meta.clone(),
        NetworkOptions::default(),
        PaidSeedConfig::new(seller.clone(), seller_id).with_paying_only(false),
    )
    .await
    .unwrap();
    assert_eq!(seed.seller_public_key(), Some(seller_pk));
    let seed_port = wait_port(&seed).await;

    // Proxy between paid buyer and seeder drops seller encrypted frame #2 (the `Reply::Paid`
    // response to `Request::Pay`, right after frame #1 `Reply::Quote`) AFTER the seller redeemed it!
    let proxy = WireProxy::start(format!("127.0.0.1:{seed_port}").parse().unwrap(), Some(2)).await;

    let raw_wallet = FakeWallet::funded(&mint, 50);
    let limit = SpendingLimit::new(25);
    let wallet = Arc::new(LimitedWallet::new(raw_wallet.clone(), limit.clone()));
    let policy = ClientPolicy {
        max_tariff: TARIFF,
        mints: vec![MINT.to_owned()],
        topup_sat: 5,
        max_prepaid_msat: 10_000,
        request_timeout: Duration::from_millis(600),
        ..ClientPolicy::default()
    };
    let buyer_meta = Metadata::parse(&std::fs::read(&torrent_path).unwrap()).unwrap();
    let b_index = buyer_meta
        .files()
        .iter()
        .find(|f| f.path.ends_with("nested/b.bin"))
        .unwrap()
        .index;

    let buyer_torrent = Torrent::open_paid(
        buyer_meta,
        NetworkOptions {
            peers: vec![proxy.addr],
            timeout: Duration::from_secs(20),
            ..Default::default()
        },
        PaidClientConfig::new(wallet, policy).with_expected_seller(seller_pk),
    )
    .await
    .unwrap();

    // Start stock reference client concurrently against the SAME seeder in the mixed swarm!
    let stock_dir = dir.path().join("stock");
    std::fs::create_dir_all(&stock_dir).unwrap();
    let marker = stock_dir.join("complete.json");
    let mut stock = spawn_ref_client(
        "download",
        &stock_dir,
        &torrent_path,
        &marker,
        &seed_port.to_string(),
    );

    // Paid buyer reads a range inside piece 0 (triggers Quote -> Pay -> LOST Paid reply -> retry -> Allow -> native piece!).
    let got0 = buyer_torrent.read_range(b_index, 100, 4000).await.unwrap();
    assert_eq!(got0, payload()[100..4100]);

    // Verify lost `Paid` reply was actually dropped and retried with ONE wallet spend & ONE debit!
    assert!(proxy.stats.saw_ht_pay_handshake.load(Ordering::SeqCst));
    assert!(
        !proxy.stats.saw_plaintext_cashu.load(Ordering::SeqCst),
        "bearer Cashu token must NEVER cross TCP in plaintext"
    );
    assert_eq!(proxy.stats.dropped_s2c_frames.load(Ordering::SeqCst), 1);
    assert!(
        proxy.stats.native_piece_messages.load(Ordering::SeqCst) >= 2,
        "piece bytes must travel in native BitTorrent piece messages"
    );
    assert_eq!(raw_wallet.payments(), 1, "retry must not spend twice");
    assert_eq!(receiver.redemptions(), 1, "seller must redeem token once");
    assert_eq!(receiver.received(), 5);
    assert_eq!(limit.spent_sat(), 5);

    let pstats = buyer_torrent.paid_stats();
    assert_eq!(pstats.len(), 1);
    assert_eq!(pstats[0].seller_key, seller_pk);
    assert_eq!(pstats[0].stats.blobs, 1);
    assert_eq!(pstats[0].stats.bytes, 32768);
    assert_eq!(pstats[0].charged_msat, TARIFF.price_msat(32768));
    assert_eq!(pstats[0].credited_msat, 5_000);
    assert_eq!(pstats[0].loss_msat, 0);
    assert_eq!(pstats[0].blocked, None);

    // Second piece is served from the existing prepaid balance with ZERO new wallet payments.
    let got1 = buyer_torrent
        .read_range(b_index, 40_000, 2000)
        .await
        .unwrap();
    assert_eq!(got1, payload()[40_000..42_000]);
    assert_eq!(raw_wallet.payments(), 1);
    let pstats2 = buyer_torrent.paid_stats();
    assert_eq!(pstats2[0].stats.blobs, 2);
    assert_eq!(pstats2[0].charged_msat, 2 * TARIFF.price_msat(32768));
    assert_eq!(pstats2[0].loss_msat, 0);

    // Stock reference client completes its entire free download cleanly without payment messages.
    wait_ref_ready(&mut stock, &marker).await;
    assert_eq!(
        std::fs::read(stock_dir.join("bundle/a.bin")).unwrap(),
        vec![17; 513]
    );
    assert_eq!(
        std::fs::read(stock_dir.join("bundle/nested/b.bin")).unwrap(),
        payload()
    );
    assert_eq!(
        std::fs::metadata(stock_dir.join("bundle/empty"))
            .unwrap()
            .len(),
        0
    );
    // Seller ledger still only has the 1 paying buyer account (stock client was never charged).
    let accounts = seller.accounts();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].paid_msat, 5_000);
    assert_eq!(accounts[0].charged_msat, 2 * TARIFF.price_msat(32768));
}

#[tokio::test(flavor = "multi_thread")]
async fn paid_only_seeder_leaves_legacy_peer_choked_while_paid_buyer_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let (snapshot, _) = make_snapshot().await;
    let meta = Metadata::create(snapshot, Format::V1, 32768).await.unwrap();
    let torrent_path = dir.path().join("paid_only.torrent");
    std::fs::write(&torrent_path, meta.torrent_bytes().unwrap()).unwrap();

    let mint = Arc::new(FakeMint::default());
    let receiver = FakeReceiver::new(&mint);
    let seller = PaidSeller::new(
        receiver.clone(),
        ProviderConfig::new(TARIFF, vec![MINT.to_owned()]),
    );
    let seller_id = SellerIdentity::generate();
    let seller_pk = seller_id.public_key();

    // Default `paying_only = true`: legacy peers stay choked and receive zero bytes.
    let seed = Seed::start_paid(
        meta.clone(),
        NetworkOptions::default(),
        PaidSeedConfig::new(seller.clone(), seller_id),
    )
    .await
    .unwrap();
    let seed_port = wait_port(&seed).await;

    // Ordinary free reader (no `ht_pay`) tries to read -> must time out with 0 bytes downloaded.
    let free_meta = Metadata::parse(&std::fs::read(&torrent_path).unwrap()).unwrap();
    let b_index = free_meta
        .files()
        .iter()
        .find(|f| f.path.ends_with("nested/b.bin"))
        .unwrap()
        .index;
    let free_reader = Torrent::open(
        free_meta.clone(),
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{seed_port}").parse().unwrap()],
            timeout: Duration::from_secs(2),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let err = free_reader.read_range(b_index, 0, 1024).await.unwrap_err();
    assert!(matches!(err, hashtree_bittorrent::Error::Timeout), "{err}");
    assert_eq!(free_reader.stats().await.unwrap().downloaded, 0);
    drop(free_reader);

    // Paid buyer succeeds against the same `paying_only = true` seeder.
    let wallet = FakeWallet::funded(&mint, 20);
    let policy = ClientPolicy {
        max_tariff: TARIFF,
        mints: vec![MINT.to_owned()],
        topup_sat: 5,
        ..ClientPolicy::default()
    };
    let paid_reader = Torrent::open_paid(
        free_meta,
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{seed_port}").parse().unwrap()],
            timeout: Duration::from_secs(15),
            ..Default::default()
        },
        PaidClientConfig::new(wallet.clone(), policy).with_expected_seller(seller_pk),
    )
    .await
    .unwrap();
    let got = paid_reader.read_range(b_index, 0, 2048).await.unwrap();
    assert_eq!(got, payload()[..2048]);
    assert_eq!(wallet.payments(), 1);
    assert_eq!(receiver.received(), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn paid_v2_and_hybrid_verified_leaf_path_and_v2_magnet() {
    let dir = tempfile::tempdir().unwrap();
    let (snapshot, expected_b_cid) = make_snapshot().await;

    // 1. Pure BitTorrent v2 with 32 KiB pieces (2 leaf blocks per piece -> requires Merkle proof!).
    let v2_meta = Metadata::create(snapshot.clone(), Format::V2, 32768)
        .await
        .unwrap();
    assert!(!v2_meta.has_v1() && v2_meta.has_v2());
    let mint = Arc::new(FakeMint::default());
    let receiver = FakeReceiver::new(&mint);
    let seller = PaidSeller::new(
        receiver.clone(),
        ProviderConfig::new(TARIFF, vec![MINT.to_owned()]),
    );
    let seller_id = SellerIdentity::generate();
    let seller_pk = seller_id.public_key();
    let seed = Seed::start_paid(
        v2_meta.clone(),
        NetworkOptions::default(),
        PaidSeedConfig::new(seller.clone(), seller_id),
    )
    .await
    .unwrap();
    let seed_port = wait_port(&seed).await;

    let wallet = FakeWallet::funded(&mint, 100);
    let policy = ClientPolicy {
        max_tariff: TARIFF,
        mints: vec![MINT.to_owned()],
        topup_sat: 10,
        ..ClientPolicy::default()
    };
    let v2_reader = Torrent::open_paid(
        Metadata::parse(&v2_meta.torrent_bytes().unwrap()).unwrap(),
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{seed_port}").parse().unwrap()],
            timeout: Duration::from_secs(20),
            ..Default::default()
        },
        PaidClientConfig::new(wallet.clone(), policy.clone()).with_expected_seller(seller_pk),
    )
    .await
    .unwrap();

    let a_idx = v2_reader
        .metadata()
        .files()
        .iter()
        .find(|f| f.path.ends_with("a.bin"))
        .unwrap()
        .index;
    let b_idx = v2_reader
        .metadata()
        .files()
        .iter()
        .find(|f| f.path.ends_with("nested/b.bin"))
        .unwrap()
        .index;

    // Single-block file (<= 16 KiB): root IS the leaf hash directly!
    assert_eq!(
        v2_reader.read_range(a_idx, 0, 513).await.unwrap(),
        vec![17; 513]
    );
    // Multi-block range inside ONE 16 KiB leaf of a 32 KiB piece: buys ONLY 16 KiB leaf after Merkle proof!
    let slice = v2_reader.read_range(b_idx, 17_000, 1000).await.unwrap();
    assert_eq!(slice, payload()[17_000..18_000]);
    let stats_mid = v2_reader.paid_stats();
    assert_eq!(stats_mid[0].stats.blobs, 2);
    assert_eq!(stats_mid[0].stats.bytes, 513 + 16_384);
    assert_eq!(stats_mid[0].loss_msat, 0);

    // Full materialize of nested/b.bin reproduces the exact encrypted Hashtree CID!
    let out_store = Arc::new(MemoryStore::new());
    let (imported_cid, imported_size) = v2_reader
        .materialize(
            b_idx,
            HashTreeConfig::new(out_store.clone()).with_chunk_size(7777),
        )
        .await
        .unwrap();
    assert_eq!(imported_size, payload().len() as u64);
    let tree = HashTree::new(HashTreeConfig::new(out_store));
    assert_eq!(
        tree.get(&imported_cid, None).await.unwrap().unwrap(),
        payload()
    );
    assert_eq!(imported_cid.hash.len(), expected_b_cid.hash.len());

    // 2. Paid v2 MAGNET (no piece layers in magnet -> verifies leaf proof against pieces root!).
    let magnet = v2_meta.magnet().unwrap();
    let magnet_reader = Torrent::magnet_paid(
        &magnet,
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{seed_port}").parse().unwrap()],
            timeout: Duration::from_secs(20),
            ..Default::default()
        },
        PaidClientConfig::new(wallet.clone(), policy.clone()).with_expected_seller(seller_pk),
    )
    .await
    .unwrap();
    let mb_idx = magnet_reader
        .metadata()
        .files()
        .iter()
        .find(|f| f.path.ends_with("nested/b.bin"))
        .unwrap()
        .index;
    assert_eq!(
        magnet_reader
            .read_range(mb_idx, 33_000, 3000)
            .await
            .unwrap(),
        payload()[33_000..36_000]
    );
    assert_eq!(magnet_reader.paid_stats()[0].loss_msat, 0);
    drop(magnet_reader);
    drop(v2_reader);
    drop(seed);

    // 3. Pure v2 with 16 KiB pieces (piece layer == leaf layer, verified directly from .torrent).
    let v2_16k = Metadata::create(snapshot.clone(), Format::V2, 16384)
        .await
        .unwrap();
    let id16 = SellerIdentity::generate();
    let pk16 = id16.public_key();
    let seed16 = Seed::start_paid(
        v2_16k.clone(),
        NetworkOptions::default(),
        PaidSeedConfig::new(
            PaidSeller::new(
                receiver.clone(),
                ProviderConfig::new(TARIFF, vec![MINT.to_owned()]),
            ),
            id16,
        ),
    )
    .await
    .unwrap();
    let port16 = wait_port(&seed16).await;
    let reader16 = Torrent::open_paid(
        Metadata::parse(&v2_16k.torrent_bytes().unwrap()).unwrap(),
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{port16}").parse().unwrap()],
            timeout: Duration::from_secs(15),
            ..Default::default()
        },
        PaidClientConfig::new(wallet.clone(), policy.clone()).with_expected_seller(pk16),
    )
    .await
    .unwrap();
    let idx16 = reader16
        .metadata()
        .files()
        .iter()
        .find(|f| f.path.ends_with("nested/b.bin"))
        .unwrap()
        .index;
    assert_eq!(
        reader16.read_range(idx16, 15_000, 3000).await.unwrap(),
        payload()[15_000..18_000]
    );
    assert_eq!(reader16.paid_stats()[0].stats.blobs, 2);
    drop(reader16);
    drop(seed16);

    // 4. Hybrid torrent: supports BOTH default v1 whole-piece AND `prefer_v2_blocks = true`!
    let hybrid_meta = Metadata::create(snapshot, Format::Hybrid, 32768)
        .await
        .unwrap();
    assert!(hybrid_meta.has_v1() && hybrid_meta.has_v2());
    let id_h = SellerIdentity::generate();
    let pk_h = id_h.public_key();
    let seed_h = Seed::start_paid(
        hybrid_meta.clone(),
        NetworkOptions::default(),
        PaidSeedConfig::new(
            PaidSeller::new(
                receiver.clone(),
                ProviderConfig::new(TARIFF, vec![MINT.to_owned()]),
            ),
            id_h,
        ),
    )
    .await
    .unwrap();
    let port_h = wait_port(&seed_h).await;
    let parsed_h = Metadata::parse(&hybrid_meta.torrent_bytes().unwrap()).unwrap();
    let hb_idx = parsed_h
        .files()
        .iter()
        .find(|f| f.path.ends_with("nested/b.bin"))
        .unwrap()
        .index;

    let hybrid_v1_buyer = Torrent::open_paid(
        parsed_h.clone(),
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{port_h}").parse().unwrap()],
            timeout: Duration::from_secs(15),
            ..Default::default()
        },
        PaidClientConfig::new(wallet.clone(), policy.clone()).with_expected_seller(pk_h),
    )
    .await
    .unwrap();
    assert_eq!(
        hybrid_v1_buyer.read_range(hb_idx, 500, 1000).await.unwrap(),
        payload()[500..1500]
    );
    // V1 whole piece bought (32 KiB).
    assert_eq!(hybrid_v1_buyer.paid_stats()[0].stats.bytes, 32768);

    let hybrid_v2_buyer = Torrent::open_paid(
        parsed_h,
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{port_h}").parse().unwrap()],
            timeout: Duration::from_secs(15),
            ..Default::default()
        },
        PaidClientConfig::new(wallet, policy)
            .with_expected_seller(pk_h)
            .with_prefer_v2_blocks(true),
    )
    .await
    .unwrap();
    assert_eq!(
        hybrid_v2_buyer.read_range(hb_idx, 500, 1000).await.unwrap(),
        payload()[500..1500]
    );
    // V2 single verified leaf bought (16 KiB).
    assert_eq!(hybrid_v2_buyer.paid_stats()[0].stats.bytes, 16384);
    let _ = dir;
}

#[tokio::test(flavor = "multi_thread")]
async fn zero_grace_pinned_seller_caps_free_first_persistence_and_lost_allow_retry() {
    let dir = tempfile::tempdir().unwrap();
    let (snapshot, _) = make_snapshot().await;
    let meta = Metadata::create(snapshot.clone(), Format::V1, 32768)
        .await
        .unwrap();
    let parsed = Metadata::parse(&meta.torrent_bytes().unwrap()).unwrap();
    let b_idx = parsed
        .files()
        .iter()
        .find(|f| f.path.ends_with("nested/b.bin"))
        .unwrap()
        .index;

    let mint = Arc::new(FakeMint::default());
    let receiver = FakeReceiver::new(&mint);

    // 1. Zero grace for strangers is strictly enforced on startup.
    let mut bad_cfg = ProviderConfig::new(TARIFF, vec![MINT.to_owned()]);
    bad_cfg.grace_msat = 1;
    let bad_seller = PaidSeller::new(receiver.clone(), bad_cfg);
    assert!(Seed::start_paid(
        meta.clone(),
        NetworkOptions::default(),
        PaidSeedConfig::new(bad_seller, SellerIdentity::generate()),
    )
    .await
    .is_err());

    let seller = PaidSeller::new(
        receiver.clone(),
        ProviderConfig::new(TARIFF, vec![MINT.to_owned()]),
    );
    let seller_id = SellerIdentity::generate();
    let seller_pk = seller_id.public_key();
    let seed = Seed::start_paid(
        meta.clone(),
        NetworkOptions::default(),
        PaidSeedConfig::new(seller.clone(), seller_id),
    )
    .await
    .unwrap();
    let seed_port = wait_port(&seed).await;

    // 2. Pinned seller key mismatch rejects before sending credentials or paying.
    let wrong_pk = SellerIdentity::generate().public_key();
    let wallet_wrong = FakeWallet::funded(&mint, 20);
    let policy = ClientPolicy {
        max_tariff: TARIFF,
        mints: vec![MINT.to_owned()],
        topup_sat: 5,
        request_timeout: Duration::from_millis(600),
        ..ClientPolicy::default()
    };
    let pinned_fail = Torrent::open_paid(
        parsed.clone(),
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{seed_port}").parse().unwrap()],
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
        PaidClientConfig::new(wallet_wrong.clone(), policy.clone()).with_expected_seller(wrong_pk),
    )
    .await
    .unwrap();
    assert!(pinned_fail.read_range(b_idx, 0, 512).await.is_err());
    assert_eq!(wallet_wrong.payments(), 0);
    drop(pinned_fail);

    // 3. `max_tariff` exceeded declines without spending.
    let cheap_policy = ClientPolicy {
        max_tariff: Tariff {
            rate: BytePrice::new(1, 1024 * 1024),
            min_msat: 1,
        },
        mints: vec![MINT.to_owned()],
        topup_sat: 5,
        ..ClientPolicy::default()
    };
    let wallet_cheap = FakeWallet::funded(&mint, 20);
    let cheap_buyer = Torrent::open_paid(
        parsed.clone(),
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{seed_port}").parse().unwrap()],
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
        PaidClientConfig::new(wallet_cheap.clone(), cheap_policy).with_expected_seller(seller_pk),
    )
    .await
    .unwrap();
    assert!(cheap_buyer.read_range(b_idx, 0, 512).await.is_err());
    assert_eq!(wallet_cheap.payments(), 0);
    assert_eq!(cheap_buyer.paid_stats()[0].stats.declined_price, 1);
    drop(cheap_buyer);

    // 4. `SpendingLimit` cap stops spending when budget is 0.
    let wallet_capped = FakeWallet::funded(&mint, 20);
    let zero_cap = Arc::new(LimitedWallet::new(
        wallet_capped.clone(),
        SpendingLimit::new(0),
    ));
    let capped_buyer = Torrent::open_paid(
        parsed.clone(),
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{seed_port}").parse().unwrap()],
            timeout: Duration::from_secs(5),
            ..Default::default()
        },
        PaidClientConfig::new(zero_cap, policy.clone()).with_expected_seller(seller_pk),
    )
    .await
    .unwrap();
    assert!(capped_buyer.read_range(b_idx, 0, 512).await.is_err());
    assert_eq!(wallet_capped.payments(), 0);
    assert_eq!(capped_buyer.paid_stats()[0].stats.declined_limit, 1);
    drop(capped_buyer);

    // 5. Free-first: when a free seeder is alongside the paid seeder, spend ZERO sats!
    let free_seed = Seed::start(meta.clone(), NetworkOptions::default())
        .await
        .unwrap();
    let free_port = wait_port(&free_seed).await;
    let wallet_free = FakeWallet::funded(&mint, 20);
    let mixed_buyer = Torrent::open_paid(
        parsed.clone(),
        NetworkOptions {
            peers: vec![
                format!("127.0.0.1:{seed_port}").parse().unwrap(),
                format!("127.0.0.1:{free_port}").parse().unwrap(),
            ],
            timeout: Duration::from_secs(15),
            ..Default::default()
        },
        PaidClientConfig::new(wallet_free.clone(), policy.clone()).with_expected_seller(seller_pk),
    )
    .await
    .unwrap();
    assert_eq!(
        mixed_buyer.read_range(b_idx, 0, 1024).await.unwrap(),
        payload()[..1024]
    );
    assert_eq!(
        wallet_free.payments(),
        0,
        "free peer must be used before paying"
    );
    drop(mixed_buyer);
    drop(free_seed);

    // 6. Lost `Allow` reply (proxy drops seller encrypted frame #3: 1=Quote, 2=Paid, 3=Allow!)
    //    -> Buyer retries `Auth`, seller serves free repeat (`duplicate: true`) with ONE debit!
    //    AND `FileAccountStore` persists prepaid balance across buyer restarts!
    let account_dir = dir.path().join("accounts");
    let proxy = WireProxy::start(format!("127.0.0.1:{seed_port}").parse().unwrap(), Some(3)).await;
    let wallet_persist = FakeWallet::funded(&mint, 50);
    let buyer1 = Torrent::open_paid(
        parsed.clone(),
        NetworkOptions {
            peers: vec![proxy.addr],
            timeout: Duration::from_secs(15),
            ..Default::default()
        },
        PaidClientConfig::new(wallet_persist.clone(), policy.clone())
            .with_expected_seller(seller_pk)
            .with_account_dir(account_dir.clone()),
    )
    .await
    .unwrap();
    assert_eq!(
        buyer1.read_range(b_idx, 100, 1000).await.unwrap(),
        payload()[100..1100]
    );
    assert_eq!(proxy.stats.dropped_s2c_frames.load(Ordering::SeqCst), 1);
    assert_eq!(wallet_persist.payments(), 1);
    let st1 = buyer1.paid_stats();
    assert_eq!(
        st1[0].charged_msat,
        TARIFF.price_msat(32768),
        "lost Allow retry must debit ONCE"
    );
    assert_eq!(st1[0].loss_msat, 0);
    drop(buyer1);
    drop(proxy);

    // Second buyer session using the same `account_dir` reuses the remaining prepaid balance!
    let buyer2 = Torrent::open_paid(
        parsed,
        NetworkOptions {
            peers: vec![format!("127.0.0.1:{seed_port}").parse().unwrap()],
            timeout: Duration::from_secs(15),
            ..Default::default()
        },
        PaidClientConfig::new(wallet_persist.clone(), policy)
            .with_expected_seller(seller_pk)
            .with_account_dir(account_dir),
    )
    .await
    .unwrap();
    assert_eq!(
        buyer2.read_range(b_idx, 40_000, 1000).await.unwrap(),
        payload()[40_000..41_000]
    );
    assert_eq!(
        wallet_persist.payments(),
        1,
        "persisted account must reuse prepaid balance across restarts"
    );
    assert_eq!(buyer2.paid_stats()[0].loss_msat, 0);
}
