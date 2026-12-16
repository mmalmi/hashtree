use super::*;
use crate::server::HashtreeServer;
use axum::http::StatusCode;
use axum::routing::{head, post, put};
use hashtree_core::decode_tree_node_by_cid;
use hashtree_core::{sha256, DirEntry, HashTree, HashTreeConfig};
use nostr::Keys;
use tempfile::TempDir;

fn test_store() -> (TempDir, Arc<HashtreeStore>) {
    let dir = tempfile::tempdir().unwrap();
    let store = HashtreeStore::with_options(dir.path(), None, 64 * 1024 * 1024).unwrap();
    (dir, Arc::new(store))
}

async fn start_server(
    store: Arc<HashtreeStore>,
    keys: &Keys,
    max_blob_bytes: usize,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = HashtreeServer::new(store, addr.to_string())
        .with_allowed_pubkeys(HashSet::from([keys.public_key().to_hex()]))
        .with_public_writes(false)
        .with_max_upload_bytes(max_blob_bytes);
    let task = tokio::spawn(async move {
        server.run_with_listener(listener).await.unwrap();
    });
    (format!("http://{addr}"), task)
}

#[tokio::test]
#[ignore = "run explicitly for a quiet loopback transfer measurement"]
async fn measure_regular_push_wire_cost() {
    use std::net::SocketAddr;
    use std::time::Instant;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinSet;

    let (_source_dir, source) = test_store();
    let (_remote_dir, remote) = test_store();
    let tree = HashTree::new(HashTreeConfig::new(source.store_arc()).public());
    let mut entries = Vec::new();
    let mut payload_bytes = 0;
    for i in 0..32u8 {
        let len = if i < 30 { 8 * 1024 } else { 512 * 1024 };
        let data = vec![i + 1; len];
        let (file, size) = tree.put(&data).await.unwrap();
        entries.push(DirEntry::from_cid(format!("leaf-{i}"), &file).with_size(size));
        payload_bytes += len;
    }
    let root = tree.put_directory(entries).await.unwrap();
    let cids = collect_cids_for_push(&source, root.clone(), None)
        .await
        .unwrap();
    let blocks = cids.len();
    let keys = Keys::generate();
    let (url, server) = start_server(remote.clone(), &keys, 2 * 1024 * 1024).await;
    let target: SocketAddr = url.strip_prefix("http://").unwrap().parse().unwrap();
    for pass in ["new", "repeat"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let meter = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut downstream, _) = accepted.unwrap();
                        connections.spawn(async move {
                            let mut upstream = TcpStream::connect(target).await.unwrap();
                            tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await.unwrap()
                        });
                    }
                    _ = &mut stopped => break,
                }
            }
            let mut sent = 0u64;
            let mut received = 0u64;
            while let Some(connection) = connections.join_next().await {
                let (up, down) = connection.unwrap();
                sent += up;
                received += down;
            }
            (sent, received)
        });
        let client = BlossomClient::new_empty(keys.clone()).with_write_servers(vec![proxy]);
        let started = Instant::now();
        let (uploaded, existing) =
            upload_cids_with_client(source.clone(), None, client, cids.clone(), false)
                .await
                .unwrap();
        let elapsed_us = started.elapsed().as_micros();
        stop.send(()).unwrap();
        let (sent, received) = tokio::time::timeout(Duration::from_secs(10), meter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(uploaded + existing, blocks);
        assert!(sent > 0 && received > 0);
        eprintln!("regular_push pass={pass} payload_bytes={payload_bytes} blocks={blocks} uploaded={uploaded} existing={existing} request_wire_bytes={sent} response_wire_bytes={received} elapsed_us={elapsed_us}");
    }
    let remote_tree = HashTree::new(HashTreeConfig::new(remote.store_arc()).public());
    let file = remote_tree
        .resolve_path(&root, "leaf-31")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        remote_tree.get(&file, None).await.unwrap().unwrap(),
        vec![32; 512 * 1024]
    );
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn regular_push_claims_existing_leaf_and_preserves_rooted_read() {
    let (_source_dir, source) = test_store();
    let (_remote_dir, remote) = test_store();
    let tree = HashTree::new(HashTreeConfig::new(source.store_arc()).public());
    let bytes = b"previously uploaded by a different author";
    let (leaf, size) = tree.put(bytes).await.unwrap();
    let root = tree
        .put_directory(vec![DirEntry::from_cid("note", &leaf).with_size(size)])
        .await
        .unwrap();
    let cids = collect_cids_for_push(&source, root.clone(), None)
        .await
        .unwrap();
    let old_owner = [6; 32];
    remote.put_owned_blob(bytes, &old_owner).unwrap();

    let keys = Keys::generate();
    let (url, server) = start_server(remote.clone(), &keys, 1024 * 1024).await;
    let reader = BlossomClient::new_empty(Keys::generate()).with_read_servers(vec![url.clone()]);
    let client = BlossomClient::new_empty(keys).with_write_servers(vec![url]);
    let counts = upload_cids_with_client(source, None, client, cids, false)
        .await
        .unwrap();
    assert_eq!(counts, (1, 1));
    assert!(
        !remote.delete_blossom_blob(&leaf.hash, &old_owner).unwrap(),
        "the second author's signed push must protect the leaf"
    );
    let root_bytes = reader.download(&to_hex(&root.hash)).await.unwrap();
    let directory = decode_tree_node_by_cid(&root, root_bytes).unwrap().unwrap();
    let note = directory
        .links
        .iter()
        .find(|link| link.name.as_deref() == Some("note"))
        .unwrap()
        .hash;
    assert_eq!(
        reader.download(&to_hex(&note)).await.unwrap(),
        bytes.as_slice()
    );
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn forced_root_push_requires_a_completed_write() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (_source_dir, source) = test_store();
    let tree = HashTree::new(HashTreeConfig::new(source.store_arc()).public());
    let data = b"release artifact";
    let (file, size) = tree.put(data).await.unwrap();
    let root = tree
        .put_directory(vec![DirEntry::from_cid("artifact", &file).with_size(size)])
        .await
        .unwrap();
    let keys = Keys::generate();

    let mut app = axum::Router::new();
    let received = Arc::new(AtomicUsize::new(0));
    for (path, status) in [
        ("/queued/upload", StatusCode::ACCEPTED),
        ("/conflict/upload", StatusCode::CONFLICT),
    ] {
        let author = keys.public_key().to_hex();
        let received = Arc::clone(&received);
        let root_hash = root.hash;
        app = app.route(
            path,
            put(
                move |headers: axum::http::HeaderMap, body: bytes::Bytes| async move {
                    assert_eq!(sha256(&body), root_hash);
                    let auth = crate::server::blossom::verify_blossom_auth(
                        &headers,
                        "upload",
                        Some(&to_hex(&root_hash)),
                    )
                    .unwrap();
                    assert_eq!(auth.pubkey, author);
                    received.fetch_add(1, Ordering::SeqCst);
                    status
                },
            ),
        );
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stub = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BlossomClient::new_empty(keys.clone()).with_write_servers(vec![
        format!("http://{addr}/queued"),
        format!("http://{addr}/conflict"),
    ]);
    let refused =
        upload_cids_with_client(source.clone(), None, client, vec![root.clone()], true).await;
    stub.abort();
    let _ = stub.await;
    assert_eq!(received.load(Ordering::SeqCst), 2);
    assert!(refused
        .expect_err("a queued or conflicting root is unconfirmed")
        .to_string()
        .contains("failed to upload 1 blob"));

    let (_remote_dir, remote) = test_store();
    remote.put_owned_blob(data, &[4; 32]).unwrap();
    let (url, server) = start_server(remote, &keys, 1024 * 1024).await;
    let reader = BlossomClient::new_empty(Keys::generate()).with_read_servers(vec![url.clone()]);
    let client = BlossomClient::new_empty(keys).with_write_servers(vec![url]);
    let counts = upload_cids_with_client(source, None, client, vec![root.clone()], true)
        .await
        .unwrap();
    assert_eq!(counts, (1, 0));
    let body = reader.download(&to_hex(&root.hash)).await.unwrap();
    let directory = decode_tree_node_by_cid(&root, body).unwrap().unwrap();
    let artifact = directory
        .links
        .iter()
        .find(|link| link.name.as_deref() == Some("artifact"))
        .unwrap();
    assert_eq!(
        reader.download(&to_hex(&artifact.hash)).await.unwrap(),
        data.as_slice()
    );
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn regular_single_large_push_claims_existing_bytes() {
    let (_source_dir, source) = test_store();
    let (_remote_dir, remote) = test_store();
    let bytes = vec![7; 256 * 1024];
    let cid = Cid::parse(&source.put_blob(&bytes).unwrap()).unwrap();
    let old_owner = [3; 32];
    remote.put_owned_blob(&bytes, &old_owner).unwrap();

    let keys = Keys::generate();
    let (url, server) = start_server(remote.clone(), &keys, 1024 * 1024).await;
    let client = BlossomClient::new_empty(keys).with_write_servers(vec![url]);
    let counts = upload_cids_with_client(source, None, client, vec![cid.clone()], false)
        .await
        .unwrap();
    assert_eq!(counts, (0, 1));
    assert!(!remote.delete_blossom_blob(&cid.hash, &old_owner).unwrap());
    assert_eq!(remote.get_blob(&cid.hash).unwrap().unwrap(), bytes);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn regular_push_tries_another_batch_server_after_a_later_batch_fails() {
    let (_source_dir, source) = test_store();
    let (_first_dir, first) = test_store();
    let (_second_dir, second) = test_store();
    let small = vec![1; 4 * 1024 * 1024];
    let large = vec![2; 5 * 1024 * 1024];
    let small = Cid::parse(&source.put_blob(&small).unwrap()).unwrap();
    let large = Cid::parse(&source.put_blob(&large).unwrap()).unwrap();
    let keys = Keys::generate();
    let (first_url, first_server) = start_server(first.clone(), &keys, 4 * 1024 * 1024).await;
    let (second_url, second_server) = start_server(second.clone(), &keys, 5 * 1024 * 1024).await;
    let client = BlossomClient::new_empty(keys).with_write_servers(vec![first_url, second_url]);
    let counts = upload_cids_with_client(
        source,
        None,
        client,
        vec![small.clone(), large.clone()],
        false,
    )
    .await
    .expect("both ranges must reach a configured server");
    assert_eq!(counts, (2, 0));
    assert!(first.blob_exists(&small.hash).unwrap());
    assert!(second.blob_exists(&large.hash).unwrap());
    first_server.abort();
    second_server.abort();
    let _ = tokio::join!(first_server, second_server);
}

#[tokio::test]
async fn regular_push_uses_signed_plain_upload_after_batch_refusal_even_when_head_is_present() {
    let (_dir, store) = test_store();
    let bodies = [vec![13; 256 * 1024], vec![14; 32]];
    let cids = bodies
        .iter()
        .map(|body| Cid::parse(&store.put_blob(body).unwrap()).unwrap())
        .collect();
    let keys = Keys::generate();
    let author = keys.public_key().to_hex();
    let rejected = axum::Router::new()
        .route(
            "/upload/check",
            post(
                |axum::Json(req): axum::Json<serde_json::Value>| async move {
                    let count = req["hashes"].as_array().unwrap().len();
                    axum::Json(serde_json::json!({"count": count, "present": "AA=="}))
                },
            ),
        )
        .route(
            "/upload/batch-binary",
            post(|| async { StatusCode::BAD_REQUEST }),
        )
        .route(
            "/upload",
            put(|body: bytes::Bytes| async move {
                if body.len() < 256 * 1024 {
                    StatusCode::ACCEPTED
                } else {
                    StatusCode::CONFLICT
                }
            }),
        )
        .route("/:hash", head(|| async { StatusCode::OK }));
    let received = Arc::new(std::sync::Mutex::new(HashSet::new()));
    let sink = Arc::clone(&received);
    let plain = axum::Router::new()
        .route("/:hash", head(|| async { StatusCode::OK }))
        .route(
            "/upload",
            put(move |headers: axum::http::HeaderMap, body: bytes::Bytes| {
                let sink = Arc::clone(&sink);
                let author = author.clone();
                async move {
                    let hash = sha256(&body);
                    let auth = crate::server::blossom::verify_blossom_auth(
                        &headers,
                        "upload",
                        Some(&to_hex(&hash)),
                    )
                    .unwrap();
                    assert_eq!(auth.pubkey, author);
                    sink.lock().unwrap().insert(hash);
                    StatusCode::CREATED
                }
            }),
        );
    let mut urls = Vec::new();
    let mut servers = Vec::new();
    for app in [rejected, plain] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        urls.push(format!("http://{}", listener.local_addr().unwrap()));
        servers.push(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap()
        }));
    }
    let client = BlossomClient::new_empty(keys).with_write_servers(urls);
    let counts = upload_cids_with_client(store, None, client, cids, false)
        .await
        .unwrap();
    assert_eq!(counts, (2, 0));
    assert_eq!(
        *received.lock().unwrap(),
        bodies
            .iter()
            .map(|body| sha256(body))
            .collect::<HashSet<_>>()
    );
    for server in servers {
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn regular_push_fans_out_to_batch_and_plain_blossom_servers_and_reports_each() {
    let (_source_dir, source) = test_store();
    let (_batch_dir, batch_remote) = test_store();
    let bodies = [
        b"game manifest payload bytes".to_vec(),
        b"game wasm binary payload bytes".to_vec(),
    ];
    let cids: Vec<Cid> = bodies
        .iter()
        .map(|body| Cid::parse(&source.put_blob(body).unwrap()).unwrap())
        .collect();
    let keys = Keys::generate();
    let author = keys.public_key().to_hex();

    let (batch_url, batch_server) = start_server(batch_remote.clone(), &keys, 1024 * 1024).await;

    let plain_received = Arc::new(std::sync::Mutex::new(HashSet::new()));
    let plain_sink = Arc::clone(&plain_received);
    let plain_app = axum::Router::new().route(
        "/upload",
        put(move |headers: axum::http::HeaderMap, body: bytes::Bytes| {
            let sink = Arc::clone(&plain_sink);
            let author = author.clone();
            async move {
                let hash = sha256(&body);
                let auth = crate::server::blossom::verify_blossom_auth(
                    &headers,
                    "upload",
                    Some(&to_hex(&hash)),
                )
                .unwrap();
                assert_eq!(auth.pubkey, author);
                sink.lock().unwrap().insert(hash);
                StatusCode::CREATED
            }
        }),
    );
    let plain_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let plain_url = format!("http://{}", plain_listener.local_addr().unwrap());
    let plain_server = tokio::spawn(async move {
        axum::serve(plain_listener, plain_app).await.unwrap();
    });

    let client = BlossomClient::new_empty(keys)
        .with_write_servers(vec![batch_url.clone(), plain_url.clone()]);
    let (uploaded, skipped, summaries) =
        upload_cids_with_client_detailed(source, None, client, cids.clone(), false)
            .await
            .unwrap();
    assert_eq!((uploaded, skipped), (2, 0));
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].server, batch_url);
    assert_eq!(
        (
            summaries[0].uploaded,
            summaries[0].skipped,
            summaries[0].failed
        ),
        (2, 0, 0)
    );
    assert_eq!(summaries[1].server, plain_url);
    assert_eq!(
        (
            summaries[1].uploaded,
            summaries[1].skipped,
            summaries[1].failed
        ),
        (2, 0, 0)
    );
    for cid in &cids {
        assert!(batch_remote.blob_exists(&cid.hash).unwrap());
    }
    assert_eq!(
        *plain_received.lock().unwrap(),
        cids.iter().map(|c| c.hash).collect::<HashSet<_>>()
    );

    batch_server.abort();
    plain_server.abort();
    let _ = tokio::join!(batch_server, plain_server);
}

#[tokio::test]
async fn regular_push_succeeds_when_secondary_server_rejects_and_reports_failure() {
    let (_source_dir, source) = test_store();
    let (_good_dir, good_remote) = test_store();
    let cid = Cid::parse(&source.put_blob(b"resilient push payload").unwrap()).unwrap();
    let keys = Keys::generate();
    let (good_url, good_server) = start_server(good_remote.clone(), &keys, 1024 * 1024).await;

    let bad_app = axum::Router::new().route("/upload", put(|| async { StatusCode::FORBIDDEN }));
    let bad_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_url = format!("http://{}", bad_listener.local_addr().unwrap());
    let bad_server = tokio::spawn(async move {
        axum::serve(bad_listener, bad_app).await.unwrap();
    });

    let client =
        BlossomClient::new_empty(keys).with_write_servers(vec![good_url.clone(), bad_url.clone()]);
    let (uploaded, skipped, summaries) =
        upload_cids_with_client_detailed(source, None, client, vec![cid.clone()], false)
            .await
            .unwrap();
    assert_eq!((uploaded, skipped), (1, 0));
    assert!(good_remote.blob_exists(&cid.hash).unwrap());
    assert_eq!(summaries[0].server, good_url);
    assert_eq!(summaries[0].failed, 0);
    assert_eq!(summaries[1].server, bad_url);
    assert_eq!(summaries[1].failed, 1);
    assert!(summaries[1].last_error.is_some());

    good_server.abort();
    bad_server.abort();
    let _ = tokio::join!(good_server, bad_server);
}

#[tokio::test]
async fn resolve_effective_write_servers_merges_own_bud03_and_respects_opt_out() {
    use futures::SinkExt;
    use nostr::{EventBuilder, Kind, Tag, TagKind};
    use tokio_tungstenite::tungstenite::Message;

    let keys = Keys::generate();
    let own_server = "http://127.0.0.1:18781";
    let event = EventBuilder::new(Kind::Custom(10063), "")
        .tags([Tag::custom(TagKind::Custom("server".into()), [own_server])])
        .sign_with_keys(&keys)
        .unwrap();
    let event_json = serde_json::to_value(&event).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_url = format!("ws://{}", listener.local_addr().unwrap());
    let relay_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let event_json = event_json.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(text) = msg else {
                        continue;
                    };
                    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    if parsed.get(0).and_then(|v| v.as_str()) == Some("REQ") {
                        if let Some(sub_id) = parsed.get(1).and_then(|v| v.as_str()) {
                            let ev_msg = serde_json::json!(["EVENT", sub_id, event_json]);
                            let _ = ws.send(Message::Text(ev_msg.to_string().into())).await;
                            let eose = serde_json::json!(["EOSE", sub_id]);
                            let _ = ws.send(Message::Text(eose.to_string().into())).await;
                        }
                    }
                }
            });
        }
    });

    let cache_dir = tempfile::tempdir().unwrap();
    let cache_path = cache_dir.path().join("blossom-list-cache.json");

    let mut config = crate::Config::default();
    config.nostr.enabled = true;
    config.nostr.relays = vec![relay_url];
    config.blossom.enabled = true;
    config.blossom.write_servers = vec!["https://upload.iris.to".to_string()];
    config.blossom.discover_own_servers = true;

    let merged = resolve_effective_write_servers_with_cache(
        &config,
        &[],
        &keys.public_key().to_hex(),
        Duration::from_secs(2),
        true,
        Some(&cache_path),
    )
    .await;
    assert_eq!(
        merged,
        vec![
            "https://upload.iris.to".to_string(),
            own_server.to_string(),
        ]
    );

    // Fresh cache serves immediately even with relays cleared (stale-while-revalidate).
    let mut offline_config = config.clone();
    offline_config.nostr.relays.clear();
    let cached = resolve_effective_write_servers_with_cache(
        &offline_config,
        &[],
        &keys.public_key().to_hex(),
        Duration::from_secs(2),
        true,
        Some(&cache_path),
    )
    .await;
    assert_eq!(
        cached,
        vec![
            "https://upload.iris.to".to_string(),
            own_server.to_string(),
        ]
    );

    // Opt-out ignores both relays and cache.
    config.blossom.discover_own_servers = false;
    let opted_out = resolve_effective_write_servers_with_cache(
        &config,
        &[],
        &keys.public_key().to_hex(),
        Duration::from_secs(2),
        true,
        Some(&cache_path),
    )
    .await;
    assert_eq!(opted_out, vec!["https://upload.iris.to".to_string()]);

    relay_task.abort();
    let _ = relay_task.await;
}

#[tokio::test]
async fn regular_push_does_not_block_on_hung_secondary_blossom_server() {
    let (_source_dir, source) = test_store();
    let (_good_dir, good_remote) = test_store();
    let cid = Cid::parse(&source.put_blob(b"non-blocking push payload").unwrap()).unwrap();
    let keys = Keys::generate();
    let (good_url, good_server) = start_server(good_remote.clone(), &keys, 1024 * 1024).await;

    let hung_app = axum::Router::new()
        .route(
            "/upload/check",
            post(|| async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                StatusCode::NOT_FOUND
            }),
        )
        .route(
            "/upload",
            put(|| async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                StatusCode::CREATED
            }),
        );
    let hung_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hung_url = format!("http://{}", hung_listener.local_addr().unwrap());
    let hung_server = tokio::spawn(async move {
        axum::serve(hung_listener, hung_app).await.unwrap();
    });

    let client = BlossomClient::new_empty(keys)
        .with_write_servers(vec![hung_url.clone(), good_url.clone()]);
    let started = std::time::Instant::now();
    let (uploaded, skipped, summaries) = upload_cids_with_client_with_grace(
        source,
        None,
        client,
        vec![cid.clone()],
        false,
        Duration::from_millis(150),
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(3),
        "push must not block on hung secondary Blossom server (took {elapsed:?})"
    );
    assert_eq!((uploaded, skipped), (1, 0));
    assert!(good_remote.blob_exists(&cid.hash).unwrap());
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].server, hung_url);
    assert_eq!(summaries[0].failed, 1);
    assert!(summaries[0]
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("timed out")));
    assert_eq!(summaries[1].server, good_url);
    assert_eq!(summaries[1].failed, 0);

    good_server.abort();
    hung_server.abort();
    let _ = tokio::join!(good_server, hung_server);
}
