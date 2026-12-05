//! Adversarial wire-level tests directly against live libtorrent TCP sockets.
//!
//! Exercises:
//! 1. Per-piece gating on an unchoked connection (purchasing Piece 0 unchokes the peer,
//!    yet native `request` for unpurchased Piece 1 is rejected with BEP 6 `reject_request`
//!    and zero bytes while Piece 0 succeeds).
//! 2. Content/hash binding (`Auth` with mismatched SHA-1 rejected without charging).
//! 3. Confidentiality of bearer secrets (`AccountId` and Cashu token never cross TCP in plaintext).
//! 4. Corrupt paid bytes from a cheating seller are rejected, never returned, and block the seller.
//! 5. Forged BEP 52 v2 Merkle proofs are rejected before paying any funds.

use std::sync::Arc;
use std::time::Duration;

use hashtree_core::{HashTree, HashTreeConfig, MemoryStore};
use hashtree_paid_retrieval::{
    bencode::{self, Value},
    test_support::{FakeMint, FakeReceiver, FakeWallet, MINT},
    BytePrice, ClientPolicy, ContentHash, ErrorCode, PaidSeller, Payment, ProviderConfig, Quote,
    Reply, Request, Tariff, METHOD_CASHU,
};
use sha1::{Digest as Sha1Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::{
    paid::{
        channel::{accept_client_hello, ClientHandshake},
        protocol::{InnerReply, InnerRequest},
    },
    Format, Metadata, NetworkOptions, PaidClientConfig, PaidSeedConfig, Seed, SellerIdentity,
    Snapshot, Torrent,
};

const TARIFF: Tariff = Tariff {
    rate: BytePrice::new(1, 1024),
    min_msat: 50,
};

fn make_bytes(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 37 + i / 97 + 3) % 256) as u8)
        .collect()
}

async fn make_single_file_meta(bytes: &[u8], format: Format, piece_len: usize) -> Metadata {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()).with_chunk_size(7777));
    let (cid, _) = tree.put(bytes).await.unwrap();
    let snap = Snapshot::new(store, cid, "data.bin", true).await.unwrap();
    Metadata::create(snap, format, piece_len).await.unwrap()
}

async fn wait_seed_port(seed: &Seed) -> u16 {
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

fn bt_handshake(info_hash: &[u8; 20], peer_id: &[u8; 20]) -> [u8; 68] {
    let mut out = [0u8; 68];
    out[0] = 19;
    out[1..20].copy_from_slice(b"BitTorrent protocol");
    out[25] = 0x10; // BEP 10 extensions
    out[27] = 0x04; // BEP 6 FAST extension
    out[28..48].copy_from_slice(info_hash);
    out[48..68].copy_from_slice(peer_id);
    out
}

async fn send_bt_msg(stream: &mut TcpStream, msg_id: u8, body: &[u8]) {
    let len = (1 + body.len()) as u32;
    stream.write_all(&len.to_be_bytes()).await.unwrap();
    stream.write_all(&[msg_id]).await.unwrap();
    stream.write_all(body).await.unwrap();
}

async fn send_ext_msg(stream: &mut TcpStream, ext_id: u8, payload: &[u8]) {
    let mut body = Vec::with_capacity(1 + payload.len());
    body.push(ext_id);
    body.extend_from_slice(payload);
    send_bt_msg(stream, 20, &body).await;
}

async fn send_request_msg(stream: &mut TcpStream, piece: u32, begin: u32, len: u32) {
    let mut body = [0u8; 12];
    body[0..4].copy_from_slice(&piece.to_be_bytes());
    body[4..8].copy_from_slice(&begin.to_be_bytes());
    body[8..12].copy_from_slice(&len.to_be_bytes());
    send_bt_msg(stream, 6, &body).await;
}

async fn read_bt_msg(stream: &mut TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
    loop {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 {
            continue; // keep-alive
        }
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).await?;
        let id = buf[0];
        return Ok((id, buf[1..].to_vec()));
    }
}

fn encode_ext_handshake(ht_pay_id: i64) -> Vec<u8> {
    let mut m = std::collections::BTreeMap::new();
    m.insert(b"ht_pay".to_vec(), Value::Int(ht_pay_id));
    let mut top = std::collections::BTreeMap::new();
    top.insert(b"m".to_vec(), Value::Dict(m));
    let mut out = Vec::new();
    bencode::encode(&Value::Dict(top), &mut out);
    out
}

fn parse_ht_pay_id(bytes: &[u8]) -> Option<u8> {
    let (Value::Dict(top), _) = bencode::decode_prefix(bytes).ok()? else {
        return None;
    };
    let Value::Dict(m) = top.get(&b"m"[..])? else {
        return None;
    };
    let id = m.get(&b"ht_pay"[..])?.as_int()?;
    u8::try_from(id).ok().filter(|&v| v > 0)
}

#[tokio::test(flavor = "multi_thread")]
async fn gate_enforces_each_purchased_piece_even_after_unchoking_and_protects_bearer_secrets() {
    let data = make_bytes(131_072); // 4 pieces of 32 KiB
    let meta = make_single_file_meta(&data, Format::V1, 32768).await;
    let info_hash = meta.raw.info_hash_v1().unwrap();
    let binding = meta.raw.torrent_binding().unwrap();
    let piece0_sha1 = meta.raw.piece_hash_v1(0).unwrap();
    let piece1_sha1 = meta.raw.piece_hash_v1(1).unwrap();

    let mint = Arc::new(FakeMint::default());
    let receiver = FakeReceiver::new(&mint);
    let seller = PaidSeller::new(
        receiver.clone(),
        ProviderConfig::new(TARIFF, vec![MINT.to_owned()]),
    );
    let seller_id = SellerIdentity::generate();
    let seller_pk = seller_id.public_key();
    let seed = Seed::start_paid(
        meta,
        NetworkOptions::default(),
        PaidSeedConfig::new(seller.clone(), seller_id),
    )
    .await
    .unwrap();
    let port = wait_seed_port(&seed).await;

    // Connect a raw TCP BitTorrent peer (BEP 3 + BEP 6 FAST + BEP 10 ht_pay).
    let mut sock = TcpStream::connect(format!("127.0.0.1:{port}"))
        .await
        .unwrap();
    sock.write_all(&bt_handshake(&info_hash, b"-HTTEST-000000000001"))
        .await
        .unwrap();
    let mut peer_hs = [0u8; 68];
    sock.read_exact(&mut peer_hs).await.unwrap();
    assert_eq!(&peer_hs[28..48], &info_hash);

    // Exchange BEP 10 extended handshake.
    let local_ext_id: u8 = 23;
    send_ext_msg(&mut sock, 0, &encode_ext_handshake(i64::from(local_ext_id))).await;
    let remote_ext_id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (id, body) = read_bt_msg(&mut sock).await.unwrap();
            if id == 20 && !body.is_empty() && body[0] == 0 {
                return parse_ht_pay_id(&body[1..]).expect("seeder must advertise ht_pay");
            }
        }
    })
    .await
    .unwrap();

    // 1. Before paying: send interested + native request for Piece 0 -> must be rejected, zero piece bytes!
    send_bt_msg(&mut sock, 2, &[]).await; // interested
    send_request_msg(&mut sock, 0, 0, 16384).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (id, body) = read_bt_msg(&mut sock).await.unwrap();
            assert_ne!(id, 7, "seeder must never send unpurchased piece bytes");
            assert_ne!(id, 1, "seeder must keep unpaid peer choked");
            if id == 16 {
                // BEP 6 reject_request
                assert_eq!(u32::from_be_bytes(body[0..4].try_into().unwrap()), 0);
                assert_eq!(u32::from_be_bytes(body[4..8].try_into().unwrap()), 0);
                assert_eq!(u32::from_be_bytes(body[8..12].try_into().unwrap()), 16384);
                break;
            }
        }
    })
    .await
    .unwrap();

    // 2. Establish protected ht_pay channel bound to torrent & seller_pk.
    let (hs, client_hello) = ClientHandshake::start(binding, Some(seller_pk));
    send_ext_msg(&mut sock, remote_ext_id, &client_hello).await;
    let server_hello = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (id, body) = read_bt_msg(&mut sock).await.unwrap();
            if id == 20 && !body.is_empty() && body[0] == local_ext_id {
                return body[1..].to_vec();
            }
        }
    })
    .await
    .unwrap();
    let (verified_pk, mut ch) = hs.finish(&server_hello).unwrap();
    assert_eq!(verified_pk, seller_pk);

    let account_id = [0x5Au8; 32];
    let token = mint.issue(MINT, 5);

    // 3. Mismatched content binding (Piece 0 coordinate with Piece 1's SHA-1) rejected without charge!
    let bad_auth = InnerRequest::Auth {
        id: 1,
        piece: 0,
        offset: 0,
        len: 32768,
        payload: Request::Get {
            hash: ContentHash::Sha1(piece1_sha1),
            account: Some(account_id),
            max_msat: 500,
            htl: 0,
            payment: None,
        }
        .encode(),
    };
    let sealed_bad = ch.seal(&bad_auth.encode()).unwrap();
    assert!(
        !sealed_bad.windows(32).any(|w| w == account_id),
        "AccountId must never appear in plaintext on TCP"
    );
    send_ext_msg(&mut sock, remote_ext_id, &sealed_bad).await;
    let (bad_reply, unchoked_before_pay) =
        recv_ht_pay_reply(&mut sock, local_ext_id, &mut ch).await;
    assert!(!unchoked_before_pay, "must not unchoke on rejected Auth");
    match bad_reply {
        InnerReply::Payment { payload, .. } => match Reply::decode(&payload).unwrap() {
            Reply::Error { code, .. } => assert_eq!(code, ErrorCode::Bad),
            other => panic!("expected Error::Bad, got {other:?}"),
        },
        other => panic!("expected error reply, got {other:?}"),
    }

    // 4. Pay into account over protected channel (assert bearer secrets never appear in plaintext!).
    let pay_req = InnerRequest::Pay {
        id: 2,
        payload: Request::Pay {
            account: Some(account_id),
            payment: Payment {
                id: [7u8; 16],
                method: METHOD_CASHU.into(),
                mint: MINT.into(),
                token: token.clone(),
            },
        }
        .encode(),
    };
    let sealed_pay = ch.seal(&pay_req.encode()).unwrap();
    assert!(!sealed_pay.windows(32).any(|w| w == account_id));
    assert!(!sealed_pay.windows(6).any(|w| w == b"cashuA"));
    send_ext_msg(&mut sock, remote_ext_id, &sealed_pay).await;
    let (pay_reply, unchoked_after_pay) = recv_ht_pay_reply(&mut sock, local_ext_id, &mut ch).await;
    assert!(
        !unchoked_after_pay,
        "must not unchoke on Pay alone before Auth"
    );
    match pay_reply {
        InnerReply::Payment { payload, .. } => match Reply::decode(&payload).unwrap() {
            Reply::Paid { credited_msat, .. } => assert_eq!(credited_msat, 5_000),
            other => panic!("expected Paid, got {other:?}"),
        },
        other => panic!("expected Paid reply, got {other:?}"),
    }

    // 5. Authorize ONLY Piece 0.
    let auth0 = InnerRequest::Auth {
        id: 3,
        piece: 0,
        offset: 0,
        len: 32768,
        payload: Request::Get {
            hash: ContentHash::Sha1(piece0_sha1),
            account: Some(account_id),
            max_msat: 500,
            htl: 0,
            payment: None,
        }
        .encode(),
    };
    let sealed_auth0 = ch.seal(&auth0.encode()).unwrap();
    send_ext_msg(&mut sock, remote_ext_id, &sealed_auth0).await;
    let (allow0, mut unchoked) = recv_ht_pay_reply(&mut sock, local_ext_id, &mut ch).await;
    match allow0 {
        InnerReply::Allow {
            piece,
            offset,
            len,
            hash,
            ..
        } => {
            assert_eq!(
                (piece, offset, len, hash),
                (0, 0, 32768, ContentHash::Sha1(piece0_sha1))
            );
        }
        other => panic!("expected Allow, got {other:?}"),
    }

    // 6. Send interested -> ensure seeder UNCHOKED this peer!
    send_bt_msg(&mut sock, 2, &[]).await;
    if !unchoked {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (id, _) = read_bt_msg(&mut sock).await.unwrap();
                if id == 1 {
                    unchoked = true;
                    break; // unchoked!
                }
            }
        })
        .await
        .unwrap();
    }
    assert!(unchoked, "seeder must unchoke after authorization");

    // 7. WHILE UNCHOKED: request unpurchased Piece 1 -> MUST be rejected with BEP 6 reject_request!
    send_request_msg(&mut sock, 1, 0, 16384).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (id, body) = read_bt_msg(&mut sock).await.unwrap();
            assert_ne!(
                id, 7,
                "unpurchased Piece 1 must be gated even after unchoking!"
            );
            if id == 16 {
                assert_eq!(u32::from_be_bytes(body[0..4].try_into().unwrap()), 1);
                assert_eq!(u32::from_be_bytes(body[4..8].try_into().unwrap()), 0);
                assert_eq!(u32::from_be_bytes(body[8..12].try_into().unwrap()), 16384);
                break;
            }
        }
    })
    .await
    .unwrap();

    // 8. Request BOTH blocks of purchased Piece 0 -> seeder serves valid native `piece` bytes!
    send_request_msg(&mut sock, 0, 0, 16384).await;
    send_request_msg(&mut sock, 0, 16384, 16384).await;
    let mut piece0 = vec![0u8; 32768];
    let mut got_blocks = 0usize;
    tokio::time::timeout(Duration::from_secs(5), async {
        while got_blocks < 2 {
            let (id, body) = read_bt_msg(&mut sock).await.unwrap();
            if id == 7 {
                let p = u32::from_be_bytes(body[0..4].try_into().unwrap());
                let begin = u32::from_be_bytes(body[4..8].try_into().unwrap()) as usize;
                assert_eq!(p, 0);
                let payload = &body[8..];
                piece0[begin..begin + payload.len()].copy_from_slice(payload);
                got_blocks += 1;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(piece0, data[..32768]);
    assert_eq!(Sha1::digest(&piece0).as_slice(), &piece0_sha1);
}

async fn recv_ht_pay_reply(
    sock: &mut TcpStream,
    local_ext_id: u8,
    ch: &mut crate::paid::channel::ProtectedChannel,
) -> (InnerReply, bool) {
    let mut saw_unchoke = false;
    let reply = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (id, body) = read_bt_msg(sock).await.unwrap();
            if id == 1 {
                saw_unchoke = true;
            }
            if id == 20 && !body.is_empty() && body[0] == local_ext_id {
                let pt = ch.open(&body[1..]).unwrap();
                return InnerReply::decode(&pt).unwrap();
            }
        }
    })
    .await
    .unwrap();
    (reply, saw_unchoke)
}

#[tokio::test(flavor = "multi_thread")]
async fn corrupt_paid_piece_rejected_and_blocks_cheating_seller_and_bad_v2_proof_never_pays() {
    // Subtest A: Cheating v1 seller accepts payment, authorizes, and serves corrupt bytes.
    let data = make_bytes(65_536);
    let meta = make_single_file_meta(&data, Format::V1, 32768).await;
    let info_hash = meta.raw.info_hash_v1().unwrap();
    let binding = meta.raw.torrent_binding().unwrap();
    let seller_id = SellerIdentity::generate();
    let seller_pk = seller_id.public_key();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cheat_addr = listener.local_addr().unwrap();
    let mint = Arc::new(FakeMint::default());
    let mint_srv = mint.clone();
    let seller_id_srv = seller_id.clone();

    let server_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut first = [0u8; 1];
            if sock.read_exact(&mut first).await.is_err() || first[0] != 19 {
                continue; // reject MSE/PE probe so libtorrent immediately uses plaintext
            }
            let mut rest = [0u8; 67];
            if sock.read_exact(&mut rest).await.is_err() {
                continue;
            }
            sock.write_all(&bt_handshake(&info_hash, b"-CHEAT0-000000000001"))
                .await
                .unwrap();
            send_bt_msg(&mut sock, 14, &[]).await; // BEP 6 have_all
            let local_ext: u8 = 19;
            send_ext_msg(&mut sock, 0, &encode_ext_handshake(i64::from(local_ext))).await;

            let mut remote_ext = 0u8;
            let mut channel = None;
            let mut credited = 0i64;
            let price = TARIFF.price_msat(32768);
            loop {
                let Ok(Ok((id, body))) =
                    tokio::time::timeout(Duration::from_secs(10), read_bt_msg(&mut sock)).await
                else {
                    break;
                };
                if id == 20 && !body.is_empty() && body[0] == 0 {
                    remote_ext = parse_ht_pay_id(&body[1..]).unwrap_or(0);
                } else if id == 20 && !body.is_empty() && body[0] == local_ext {
                    if channel.is_none() {
                        let (sh, ch) =
                            accept_client_hello(&seller_id_srv, binding, &body[1..]).unwrap();
                        send_ext_msg(&mut sock, remote_ext, &sh).await;
                        channel = Some(ch);
                    } else if let Some(ch) = channel.as_mut() {
                        let pt = ch.open(&body[1..]).unwrap();
                        match InnerRequest::decode(&pt).unwrap() {
                            InnerRequest::Auth {
                                id: req_id,
                                piece,
                                offset,
                                len,
                                payload,
                            } => {
                                let Request::Get { hash, .. } = Request::decode(&payload).unwrap()
                                else {
                                    panic!("expected get");
                                };
                                let reply = if credited < price as i64 {
                                    InnerReply::Payment {
                                        id: req_id,
                                        payload: Reply::Quote(Quote {
                                            hash,
                                            size: u64::from(len),
                                            price_msat: price,
                                            balance_msat: credited,
                                            grace_msat: 0,
                                            tariff: TARIFF,
                                            mints: vec![MINT.into()],
                                            methods: vec![METHOD_CASHU.into()],
                                            min_topup_sat: 1,
                                            lock: None,
                                            credit: None,
                                        })
                                        .encode(),
                                    }
                                } else {
                                    credited -= price as i64;
                                    // Unchoke and allow!
                                    send_bt_msg(&mut sock, 1, &[]).await;
                                    InnerReply::Allow {
                                        id: req_id,
                                        piece,
                                        offset,
                                        len,
                                        hash,
                                        charged_msat: price,
                                        balance_msat: credited,
                                        duplicate: false,
                                    }
                                };
                                let sealed = ch.seal(&reply.encode()).unwrap();
                                send_ext_msg(&mut sock, remote_ext, &sealed).await;
                            }
                            InnerRequest::Pay {
                                id: req_id,
                                payload,
                            } => {
                                let Request::Pay { payment, .. } =
                                    Request::decode(&payload).unwrap()
                                else {
                                    panic!("expected pay");
                                };
                                let sat = mint_srv.redeem(&payment.mint, &payment.token).unwrap();
                                credited += (sat * 1_000) as i64;
                                let reply = InnerReply::Payment {
                                    id: req_id,
                                    payload: Reply::Paid {
                                        payment: payment.id,
                                        credited_msat: sat * 1_000,
                                        balance_msat: credited,
                                    }
                                    .encode(),
                                };
                                let sealed = ch.seal(&reply.encode()).unwrap();
                                send_ext_msg(&mut sock, remote_ext, &sealed).await;
                            }
                            InnerRequest::V2Proof { .. } => {}
                        }
                    }
                } else if id == 6 && body.len() == 12 {
                    // Respond to native request with CORRUPT bytes!
                    let piece = u32::from_be_bytes(body[0..4].try_into().unwrap());
                    let begin = u32::from_be_bytes(body[4..8].try_into().unwrap());
                    let len = u32::from_be_bytes(body[8..12].try_into().unwrap()) as usize;
                    let mut resp = Vec::with_capacity(8 + len);
                    resp.extend_from_slice(&piece.to_be_bytes());
                    resp.extend_from_slice(&begin.to_be_bytes());
                    resp.extend(std::iter::repeat_n(0xEEu8, len)); // CORRUPT!
                    send_bt_msg(&mut sock, 7, &resp).await;
                }
            }
            break;
        }
    });

    let wallet = FakeWallet::funded(&mint, 20);
    let policy = ClientPolicy {
        max_tariff: TARIFF,
        mints: vec![MINT.into()],
        topup_sat: 5,
        max_loss_msat: 0, // block immediately on any unexplained charge for corrupt data
        ..ClientPolicy::default()
    };
    let buyer = Torrent::open_paid(
        Metadata::parse(&meta.torrent_bytes().unwrap()).unwrap(),
        NetworkOptions {
            peers: vec![cheat_addr],
            timeout: Duration::from_secs(10),
            ..Default::default()
        },
        PaidClientConfig::new(wallet, policy).with_expected_seller(seller_pk),
    )
    .await
    .unwrap();

    let err = buyer.read_range(0, 0, 1024).await.unwrap_err();
    assert!(
        err.to_string().contains("hash verification"),
        "expected hash verification error, got {err}"
    );
    let stats = buyer.paid_stats();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].stats.invalid_blobs, 1);
    assert_eq!(stats[0].loss_msat, TARIFF.price_msat(32768));
    assert!(
        stats[0].blocked.is_some(),
        "cheating seller must be blocked after corrupt paid piece"
    );
    drop(buyer);
    server_task.abort();

    // Subtest B: Cheating v2 seller sends forged Merkle proof -> buyer rejects BEFORE paying!
    let v2_meta = make_single_file_meta(&data, Format::V2, 32768).await;
    let v2_ih_trunc: [u8; 20] = v2_meta.raw.info_hash_v2().unwrap()[..20]
        .try_into()
        .unwrap();
    let v2_binding = v2_meta.raw.torrent_binding().unwrap();
    let v2_seller_id = SellerIdentity::generate();
    let v2_seller_pk = v2_seller_id.public_key();

    let v2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let v2_addr = v2_listener.local_addr().unwrap();
    let v2_id_srv = v2_seller_id.clone();

    let v2_server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = v2_listener.accept().await {
            let mut first = [0u8; 1];
            if sock.read_exact(&mut first).await.is_err() || first[0] != 19 {
                continue;
            }
            let mut rest = [0u8; 67];
            if sock.read_exact(&mut rest).await.is_err() {
                continue;
            }
            sock.write_all(&bt_handshake(&v2_ih_trunc, b"-BADPRF-000000000001"))
                .await
                .unwrap();
            send_bt_msg(&mut sock, 14, &[]).await; // have_all
            let local_ext: u8 = 19;
            send_ext_msg(&mut sock, 0, &encode_ext_handshake(i64::from(local_ext))).await;

            let mut remote_ext = 0u8;
            let mut channel = None;
            loop {
                let Ok(Ok((id, body))) =
                    tokio::time::timeout(Duration::from_secs(10), read_bt_msg(&mut sock)).await
                else {
                    break;
                };
                if id == 20 && !body.is_empty() && body[0] == 0 {
                    remote_ext = parse_ht_pay_id(&body[1..]).unwrap_or(0);
                } else if id == 20 && !body.is_empty() && body[0] == local_ext {
                    if channel.is_none() {
                        let (sh, ch) =
                            accept_client_hello(&v2_id_srv, v2_binding, &body[1..]).unwrap();
                        send_ext_msg(&mut sock, remote_ext, &sh).await;
                        channel = Some(ch);
                    } else if let Some(ch) = channel.as_mut() {
                        let pt = ch.open(&body[1..]).unwrap();
                        if let InnerRequest::V2Proof { id: req_id, .. } =
                            InnerRequest::decode(&pt).unwrap()
                        {
                            // Send a forged proof that will NOT hash to `pieces root`.
                            let forged = InnerReply::Proof {
                                id: req_id,
                                file_index: 0,
                                block_index: 0,
                                leaf_hash: [0xAB; 32],
                                siblings: vec![[0xCD; 32], [0xEF; 32]],
                            };
                            let sealed = ch.seal(&forged.encode()).unwrap();
                            send_ext_msg(&mut sock, remote_ext, &sealed).await;
                        }
                    }
                }
            }
            break;
        }
    });

    let wallet_v2 = FakeWallet::funded(&mint, 20);
    let policy_v2 = ClientPolicy {
        max_tariff: TARIFF,
        mints: vec![MINT.into()],
        topup_sat: 5,
        ..ClientPolicy::default()
    };
    let v2_buyer = Torrent::open_paid(
        Metadata::parse(&v2_meta.torrent_bytes().unwrap()).unwrap(),
        NetworkOptions {
            peers: vec![v2_addr],
            timeout: Duration::from_secs(10),
            ..Default::default()
        },
        PaidClientConfig::new(wallet_v2.clone(), policy_v2).with_expected_seller(v2_seller_pk),
    )
    .await
    .unwrap();
    let v2_err = v2_buyer.read_range(0, 0, 1024).await.unwrap_err();
    assert!(
        v2_err.to_string().contains("merkle proof"),
        "expected merkle proof rejection, got {v2_err}"
    );
    assert_eq!(
        wallet_v2.payments(),
        0,
        "buyer must NEVER pay after a forged v2 Merkle proof"
    );
    drop(v2_buyer);
    v2_server.abort();
}
