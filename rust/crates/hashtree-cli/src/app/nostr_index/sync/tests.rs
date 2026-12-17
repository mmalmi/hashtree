use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use futures::{SinkExt, StreamExt};
use hashtree_cli::HashtreeStore;
use hashtree_core::{from_hex, Store};
use hashtree_nostr::{NostrEventStore, StoredNostrEvent, HASHTREE_ROOT_KIND};
use nostr::{Event, EventBuilder, Keys, Kind, Timestamp, ToBech32};
use serde::Deserialize;
use tempfile::TempDir;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

use super::live_buffer::{unix_now_secs, AuthorAllowlist};
use super::publisher::build_public_root_event;
use super::verifier::select_sample_events;
use super::{run_inner, run_with_store, SyncArgs, SyncState};
use crate::app::args::{Cli, Commands, NostrIndexCommands};

struct TestRelay {
    port: u16,
    events: Arc<Mutex<Vec<Event>>>,
    live_tx: broadcast::Sender<Event>,
    shutdown: broadcast::Sender<()>,
}

impl TestRelay {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test relay");
        let port = listener.local_addr().expect("relay addr").port();
        let events = Arc::new(Mutex::new(Vec::<Event>::new()));
        let (live_tx, _) = broadcast::channel::<Event>(256);
        let (shutdown, _) = broadcast::channel::<()>(1);

        let events_task = Arc::clone(&events);
        let live_tx_task = live_tx.clone();
        let mut shutdown_rx = shutdown.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    accept = listener.accept() => {
                        let Ok((stream, _)) = accept else { break; };
                        let events_conn = Arc::clone(&events_task);
                        let live_tx_conn = live_tx_task.clone();
                        let mut shutdown_conn = live_tx_task.subscribe();
                        let _ = &mut shutdown_conn;
                        tokio::spawn(async move {
                            handle_relay_conn(stream, events_conn, live_tx_conn).await;
                        });
                    }
                }
            }
        });

        Self {
            port,
            events,
            live_tx,
            shutdown,
        }
    }

    fn url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }

    fn publish_event(&self, event: Event) {
        {
            let mut guard = self.events.lock().unwrap();
            if !guard.iter().any(|existing| existing.id == event.id) {
                guard.push(event.clone());
            }
        }
        let _ = self.live_tx.send(event);
    }

    fn stored_events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }
}

impl Drop for TestRelay {
    fn drop(&mut self) {
        let _ = self.shutdown.send(());
    }
}

fn event_matches_filter(event: &Event, filter: &serde_json::Value) -> bool {
    if let Some(ids) = filter.get("ids").and_then(|v| v.as_array()) {
        let id = event.id.to_hex();
        if !ids.iter().any(|want| want.as_str() == Some(id.as_str())) {
            return false;
        }
    }
    if let Some(authors) = filter.get("authors").and_then(|v| v.as_array()) {
        let pk = event.pubkey.to_hex();
        if !authors.iter().any(|a| a.as_str() == Some(pk.as_str())) {
            return false;
        }
    }
    if let Some(kinds) = filter.get("kinds").and_then(|v| v.as_array()) {
        let k = u64::from(event.kind.as_u16());
        if !kinds.iter().any(|v| v.as_u64() == Some(k)) {
            return false;
        }
    }
    if let Some(since) = filter.get("since").and_then(|v| v.as_u64()) {
        if event.created_at.as_secs() < since {
            return false;
        }
    }
    if let Some(d_vals) = filter.get("#d").and_then(|v| v.as_array()) {
        let matched = event.tags.iter().any(|tag| {
            let s = tag.as_slice();
            s.first().map(String::as_str) == Some("d")
                && s.get(1).is_some_and(|val| {
                    d_vals
                        .iter()
                        .any(|want| want.as_str() == Some(val.as_str()))
                })
        });
        if !matched {
            return false;
        }
    }
    true
}

async fn handle_relay_conn(
    stream: tokio::net::TcpStream,
    events: Arc<Mutex<Vec<Event>>>,
    live_tx: broadcast::Sender<Event>,
) {
    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let mut live_rx = live_tx.subscribe();
    let mut subs: HashMap<String, Vec<serde_json::Value>> = HashMap::new();

    loop {
        tokio::select! {
            live = live_rx.recv() => {
                if let Ok(ev) = live {
                    for (sub_id, filters) in &subs {
                        if filters.iter().any(|f| event_matches_filter(&ev, f)) {
                            let msg = serde_json::json!(["EVENT", sub_id, &ev]).to_string();
                            if ws.send(Message::Text(msg.into())).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            incoming = ws.next() => {
                let Some(Ok(msg)) = incoming else { break; };
                let Message::Text(text) = msg else { continue; };
                let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&text) else {
                    continue;
                };
                match arr.first().and_then(|v| v.as_str()) {
                    Some("EVENT") => {
                        if let Some(ev_val) = arr.get(1) {
                            if let Ok(ev) = serde_json::from_value::<Event>(ev_val.clone()) {
                                let id = ev.id.to_hex();
                                {
                                    let mut guard = events.lock().unwrap();
                                    if !guard.iter().any(|e| e.id == ev.id) {
                                        guard.push(ev.clone());
                                    }
                                }
                                let _ = live_tx.send(ev);
                                let ok = serde_json::json!(["OK", id, true, ""]).to_string();
                                if ws.send(Message::Text(ok.into())).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Some("REQ") => {
                        let Some(sub_id) = arr.get(1).and_then(|v| v.as_str()).map(ToOwned::to_owned) else {
                            continue;
                        };
                        let filters: Vec<serde_json::Value> = arr.iter().skip(2).cloned().collect();
                        let snapshot: Vec<Event> = events.lock().unwrap().clone();
                        for ev in snapshot {
                            if filters.iter().any(|f| event_matches_filter(&ev, f)) {
                                let msg = serde_json::json!(["EVENT", &sub_id, &ev]).to_string();
                                if ws.send(Message::Text(msg.into())).await.is_err() {
                                    return;
                                }
                            }
                        }
                        let eose = serde_json::json!(["EOSE", &sub_id]).to_string();
                        if ws.send(Message::Text(eose.into())).await.is_err() {
                            return;
                        }
                        subs.insert(sub_id, filters);
                    }
                    Some("CLOSE") => {
                        if let Some(sub_id) = arr.get(1).and_then(|v| v.as_str()) {
                            subs.remove(sub_id);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

struct TestServerState {
    store: Arc<HashtreeStore>,
    batch_requests: AtomicUsize,
    get_requests: AtomicUsize,
    tamper_batch: AtomicBool,
    unsupported_batch_405: AtomicBool,
}

#[derive(Deserialize)]
struct BatchDownloadReq {
    hashes: Vec<String>,
}

async fn handle_blob_batch(
    State(state): State<Arc<TestServerState>>,
    Json(req): Json<BatchDownloadReq>,
) -> impl IntoResponse {
    state.batch_requests.fetch_add(1, Ordering::Relaxed);
    if state.unsupported_batch_405.load(Ordering::Relaxed) {
        return (StatusCode::METHOD_NOT_ALLOWED, Vec::<u8>::new()).into_response();
    }
    let mut body = Vec::new();
    body.extend_from_slice(b"HTBDV1\0\0");
    body.extend_from_slice(&0u32.to_be_bytes());
    let mut count = 0u32;
    let tamper = state.tamper_batch.load(Ordering::Relaxed);
    for hash_hex in req.hashes {
        let Ok(hash) = from_hex(&hash_hex) else {
            continue;
        };
        let Ok(Some(mut data)) = state.store.store_arc().get(&hash).await else {
            continue;
        };
        if tamper && !data.is_empty() {
            data[0] ^= 0xff;
        }
        body.extend_from_slice(&hash);
        body.extend_from_slice(&(data.len() as u64).to_be_bytes());
        body.extend_from_slice(&data);
        count += 1;
    }
    body[8..12].copy_from_slice(&count.to_be_bytes());
    (
        StatusCode::OK,
        [(
            "content-type",
            "application/vnd.hashtree.blob-batch.v1+octet-stream",
        )],
        body,
    )
        .into_response()
}

async fn handle_blob_get(
    State(state): State<Arc<TestServerState>>,
    AxumPath(name): AxumPath<String>,
) -> impl IntoResponse {
    state.get_requests.fetch_add(1, Ordering::Relaxed);
    let hex = name.strip_suffix(".bin").unwrap_or(&name);
    let Ok(hash) = from_hex(hex) else {
        return (StatusCode::BAD_REQUEST, Vec::<u8>::new()).into_response();
    };
    match state.store.store_arc().get(&hash).await {
        Ok(Some(bytes)) => (StatusCode::OK, bytes).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Vec::<u8>::new()).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Vec::<u8>::new()).into_response(),
    }
}

struct TestServer {
    endpoint: String,
    state: Arc<TestServerState>,
    shutdown: broadcast::Sender<()>,
}

impl TestServer {
    async fn start(store: Arc<HashtreeStore>) -> Self {
        let state = Arc::new(TestServerState {
            store,
            batch_requests: AtomicUsize::new(0),
            get_requests: AtomicUsize::new(0),
            tamper_batch: AtomicBool::new(false),
            unsupported_batch_405: AtomicBool::new(false),
        });
        let app = Router::new()
            .route("/blob/batch", post(handle_blob_batch))
            .route("/:name", get(handle_blob_get))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let port = listener.local_addr().expect("server addr").port();
        let (shutdown, mut shutdown_rx) = broadcast::channel::<()>(1);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.recv().await;
                })
                .await;
        });
        Self {
            endpoint: format!("http://127.0.0.1:{port}"),
            state,
            shutdown,
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.shutdown.send(());
    }
}

fn base_sync_args(relays: Vec<String>) -> SyncArgs {
    SyncArgs {
        root: None,
        allow_empty_start: true,
        state_file: None,
        relays,
        authors_file: None,
        kinds: Vec::new(),
        since: Some(1),
        overlap_secs: 60,
        commit_interval_secs: 1,
        commit_max_events: 1024,
        max_buffer_events: 1024,
        index_commit_batch_size: 256,
        read_cache_mib: 16,
        index_write_buffer_mib: 4,
        nvme_blob_cache_dir: None,
        nvme_blob_cache_gib: 1,
        compact_max_depth: 0,
        min_free_bytes: 0,
        verify_endpoint: None,
        verify_sample_events: 64,
        verify_canary_ids: Vec::new(),
        tree_name: None,
        publish_relays: Vec::new(),
        min_confirmed_relays: 1,
        keys_file: None,
        skip_competing_head_check: false,
        skip_quote_hydration: false,
        hydrate_timeout_secs: 5,
        hydrate_max_targets: 256,
        prune_grace_secs: 900,
        once: true,
        once_timeout_secs: 5,
        max_commits: None,
    }
}

fn sign_note(keys: &Keys, content: &str, created_at: u64) -> Event {
    EventBuilder::new(Kind::TextNote, content)
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(keys)
        .expect("sign note")
}

#[tokio::test]
async fn sync_end_to_end_verifies_via_blob_batch_and_publishes_kind_30064_quorum() {
    let dir = TempDir::new().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let store = Arc::new(HashtreeStore::new(&data_dir).unwrap());
    let relay1 = TestRelay::start().await;
    let relay2 = TestRelay::start().await;
    let server = TestServer::start(Arc::clone(&store)).await;

    let author = Keys::generate();
    let publisher = Keys::generate();
    let keys_file = dir.path().join("publisher.keys");
    std::fs::write(
        &keys_file,
        format!(
            "{} publisher\n",
            publisher.secret_key().to_bech32().unwrap()
        ),
    )
    .unwrap();

    let now = unix_now_secs();
    let mut note_ids = Vec::new();
    for i in 0..10u64 {
        let ev = sign_note(&author, &format!("sync note {i}"), now - 100 + i);
        note_ids.push(ev.id.to_hex());
        if i % 2 == 0 {
            relay1.publish_event(ev);
        } else {
            relay2.publish_event(ev);
        }
    }
    // Also add two replaceable kind-0 events so verifier confirms superseded disposition cleanly.
    let old_profile = EventBuilder::new(Kind::Metadata, r#"{"name":"old"}"#)
        .custom_created_at(Timestamp::from(now - 50))
        .sign_with_keys(&author)
        .unwrap();
    let new_profile = EventBuilder::new(Kind::Metadata, r#"{"name":"new"}"#)
        .custom_created_at(Timestamp::from(now - 10))
        .sign_with_keys(&author)
        .unwrap();
    relay1.publish_event(old_profile.clone());
    relay2.publish_event(new_profile.clone());

    let mut args = base_sync_args(vec![relay1.url(), relay2.url()]);
    args.verify_endpoint = Some(server.endpoint.clone());
    args.verify_canary_ids = vec![note_ids[0].clone()];
    args.tree_name = Some("nostr-event-index".into());
    args.publish_relays = vec![relay1.url(), relay2.url()];
    args.min_confirmed_relays = 2;
    args.keys_file = Some(keys_file);

    let summary = run_with_store(data_dir.clone(), Arc::clone(&store), true, args)
        .await
        .expect("sync should succeed");
    assert_eq!(summary.commits, 1);
    assert_eq!(summary.events_indexed, 12);
    let root_text = summary.root.as_deref().expect("root committed");
    let verify = summary.last_verify.as_ref().expect("verify report");
    assert!(
        verify.batch_requests >= 1,
        "expected POST /blob/batch usage, got {:?}",
        verify
    );
    assert!(server.state.batch_requests.load(Ordering::Relaxed) >= 1);

    let published = summary.last_published.as_ref().expect("published head");
    assert_eq!(published.confirmed_relays.len(), 2);
    assert_eq!(published.root, root_text);

    // Verify kind-30064 root event stored on BOTH relays with exact tags.
    for relay in [&relay1, &relay2] {
        let roots: Vec<Event> = relay
            .stored_events()
            .into_iter()
            .filter(|ev| {
                ev.kind.as_u16() == HASHTREE_ROOT_KIND as u16 && ev.pubkey == publisher.public_key()
            })
            .collect();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].id.to_hex(), published.event_id);
        assert!(roots[0]
            .tags
            .iter()
            .any(|t| t.as_slice() == ["d", "nostr-event-index"]));
        assert!(roots[0]
            .tags
            .iter()
            .any(|t| t.as_slice() == ["l", "hashtree"]));
        assert!(roots[0]
            .tags
            .iter()
            .any(|t| t.as_slice().first().map(String::as_str) == Some("hash")));
    }

    // Verify indexed contents directly from local store.
    let event_store = NostrEventStore::new(store.store_arc());
    let root_cid = crate::app::nostr_index::parse_root_text(root_text).unwrap();
    for id in &note_ids {
        assert!(event_store
            .get_by_id(Some(&root_cid), id)
            .await
            .unwrap()
            .is_some());
    }
    assert!(event_store
        .get_by_id(Some(&root_cid), &new_profile.id.to_hex())
        .await
        .unwrap()
        .is_some());
    assert!(event_store
        .get_by_id(Some(&root_cid), &old_profile.id.to_hex())
        .await
        .unwrap()
        .is_none());

    // Verify durable files written cleanly.
    let latest_txt = std::fs::read_to_string(data_dir.join("nostr-index/latest-root.txt")).unwrap();
    assert_eq!(latest_txt.trim(), root_text);
    let saved: SyncState = serde_json::from_slice(
        &std::fs::read(data_dir.join("nostr-index/sync-state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved.root.as_deref(), Some(root_text));
    assert_eq!(saved.commits, 1);
}

#[tokio::test]
async fn sync_resumes_and_streams_live_events_monotonically() {
    let dir = TempDir::new().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let relay = TestRelay::start().await;
    let author = Keys::generate();
    let publisher = Keys::generate();
    let keys_file = dir.path().join("publisher.keys");
    std::fs::write(&keys_file, publisher.secret_key().to_bech32().unwrap()).unwrap();

    let now = unix_now_secs();
    let ev1 = sign_note(&author, "batch one", now - 30);
    relay.publish_event(ev1.clone());

    let mut pass1 = base_sync_args(vec![relay.url()]);
    pass1.tree_name = Some("live-tree".into());
    pass1.keys_file = Some(keys_file.clone());
    let s1 = run_inner(data_dir.clone(), pass1).await.expect("pass 1");
    let pub1 = s1.last_published.expect("pub1");

    // Pass 2: continuous mode with max_commits=1, receiving a live event AFTER subscription opens.
    let mut pass2 = base_sync_args(vec![relay.url()]);
    pass2.allow_empty_start = false;
    pass2.once = false;
    pass2.max_commits = Some(1);
    pass2.commit_interval_secs = 1;
    pass2.tree_name = Some("live-tree".into());
    pass2.keys_file = Some(keys_file);

    let ev2 = sign_note(&author, "live streamed event", now - 5);
    let ev2_id = ev2.id.to_hex();
    let relay_ref = &relay;
    let live_push = async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        relay_ref.publish_event(ev2);
    };
    let (s2_res, _) = tokio::join!(run_inner(data_dir.clone(), pass2), live_push);
    let s2 = s2_res.expect("pass 2 live sync");
    assert_eq!(s2.commits, 2);
    let pub2 = s2.last_published.expect("pub2");
    assert!(
        pub2.created_at > pub1.created_at,
        "expected strictly monotonic created_at"
    );
    assert_ne!(pub2.event_id, pub1.event_id);

    let store = HashtreeStore::new(&data_dir).unwrap();
    let event_store = NostrEventStore::new(store.store_arc());
    let root2 = crate::app::nostr_index::parse_root_text(s2.root.as_deref().unwrap()).unwrap();
    assert!(event_store
        .get_by_id(Some(&root2), &ev1.id.to_hex())
        .await
        .unwrap()
        .is_some());
    assert!(event_store
        .get_by_id(Some(&root2), &ev2_id)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn sync_author_allowlist_and_durable_filter_enforce_policy() {
    let dir = TempDir::new().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let relay = TestRelay::start().await;

    let allowed_plain = Keys::generate();
    let allowed_tsv = Keys::generate();
    let outsider = Keys::generate();
    let authors_file = dir.path().join("authors.txt");
    std::fs::write(
        &authors_file,
        format!(
            "# comment line\n{}\n{}\t2\n",
            allowed_plain.public_key().to_hex(),
            allowed_tsv.public_key().to_hex()
        ),
    )
    .unwrap();
    let parsed = AuthorAllowlist::load(&authors_file).unwrap();
    assert_eq!(parsed.ordered_hex.len(), 2);
    assert_eq!(
        parsed.distance_hex(&allowed_plain.public_key().to_hex()),
        None
    );
    assert_eq!(
        parsed.distance_hex(&allowed_tsv.public_key().to_hex()),
        Some(2)
    );

    let mut limiter = super::live_buffer::LiveAuthorRateLimiter::new();
    let root_pk = [1u8; 32];
    let hop4_pk = [4u8; 32];
    let base_ts = 1_800_000_000u64;
    // Root (hop 0) is unlimited.
    for _ in 0..100 {
        assert!(limiter.allow(root_pk, Some(0), 1, base_ts));
    }
    // Hop 4 regular events cap at 25 / 24h.
    for _ in 0..25 {
        assert!(limiter.allow(hop4_pk, Some(4), 1, base_ts));
    }
    assert!(!limiter.allow(hop4_pk, Some(4), 1, base_ts + 10));
    // Replaceable metadata (kind 0) and deletions (kind 5) use their own hourly bucket.
    assert!(limiter.allow(hop4_pk, Some(4), 0, base_ts + 10));
    assert!(limiter.allow(hop4_pk, Some(4), 5, base_ts + 10));
    // After 24h window rolls past, hop 4 author can post again.
    assert!(limiter.allow(hop4_pk, Some(4), 1, base_ts + 2 * 86_400));

    let now = unix_now_secs();
    let ok1 = sign_note(&allowed_plain, "ok plain", now - 20);
    let ok2 = sign_note(&allowed_tsv, "ok tsv", now - 15);
    let dropped_author = sign_note(&outsider, "outsider", now - 10);
    let dropped_ephemeral = EventBuilder::new(Kind::Custom(20_001), "ephemeral")
        .custom_created_at(Timestamp::from(now - 5))
        .sign_with_keys(&allowed_plain)
        .unwrap();

    for ev in [&ok1, &ok2, &dropped_author, &dropped_ephemeral] {
        relay.publish_event(ev.clone());
    }

    let mut args = base_sync_args(vec![relay.url()]);
    args.authors_file = Some(authors_file);
    let summary = run_inner(data_dir.clone(), args)
        .await
        .expect("allowlist sync");
    assert_eq!(summary.events_indexed, 2);

    let store = HashtreeStore::new(&data_dir).unwrap();
    let event_store = NostrEventStore::new(store.store_arc());
    let root = crate::app::nostr_index::parse_root_text(summary.root.as_deref().unwrap()).unwrap();
    assert!(event_store
        .get_by_id(Some(&root), &ok1.id.to_hex())
        .await
        .unwrap()
        .is_some());
    assert!(event_store
        .get_by_id(Some(&root), &ok2.id.to_hex())
        .await
        .unwrap()
        .is_some());
    assert!(event_store
        .get_by_id(Some(&root), &dropped_author.id.to_hex())
        .await
        .unwrap()
        .is_none());
    assert!(event_store
        .get_by_id(Some(&root), &dropped_ephemeral.id.to_hex())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn sync_verifier_rejects_tampered_batch_and_falls_back_on_405() {
    let dir = TempDir::new().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let store = Arc::new(HashtreeStore::new(&data_dir).unwrap());
    let relay = TestRelay::start().await;
    let server = TestServer::start(Arc::clone(&store)).await;
    let author = Keys::generate();
    let publisher = Keys::generate();
    let keys_file = dir.path().join("publisher.keys");
    std::fs::write(&keys_file, publisher.secret_key().to_bech32().unwrap()).unwrap();

    let now = unix_now_secs();
    for i in 0..4u64 {
        relay.publish_event(sign_note(
            &author,
            &format!("verify note {i}"),
            now - 40 + i,
        ));
    }

    // 1. Tampered batch payload MUST fail verification and MUST NOT sign/publish any root.
    server.state.tamper_batch.store(true, Ordering::Relaxed);
    let mut bad_args = base_sync_args(vec![relay.url()]);
    bad_args.verify_endpoint = Some(server.endpoint.clone());
    bad_args.tree_name = Some("tamper-test".into());
    bad_args.keys_file = Some(keys_file.clone());
    let err = run_with_store(data_dir.clone(), Arc::clone(&store), true, bad_args)
        .await
        .expect_err("tamper must fail");
    let err_chain = format!("{err:#}");
    assert!(
        err_chain.contains("hash mismatch"),
        "expected hash mismatch on tampered batch, got: {err_chain}"
    );
    assert!(
        server.state.batch_requests.load(Ordering::Relaxed) >= 1,
        "expected tampered POST /blob/batch to be hit"
    );
    let published_roots: Vec<_> = relay
        .stored_events()
        .into_iter()
        .filter(|ev| ev.kind.as_u16() == HASHTREE_ROOT_KIND as u16)
        .collect();
    assert!(
        published_roots.is_empty(),
        "tampered verification must never publish a root"
    );

    // 2. Plain Blossom 405 on /blob/batch MUST fall back cleanly to single GET and succeed!
    server.state.tamper_batch.store(false, Ordering::Relaxed);
    server
        .state
        .unsupported_batch_405
        .store(true, Ordering::Relaxed);
    server.state.batch_requests.store(0, Ordering::Relaxed);
    server.state.get_requests.store(0, Ordering::Relaxed);

    let mut fallback_args = base_sync_args(vec![relay.url()]);
    fallback_args.verify_endpoint = Some(server.endpoint.clone());
    fallback_args.tree_name = Some("fallback-test".into());
    fallback_args.keys_file = Some(keys_file);
    let summary = run_with_store(data_dir, store, true, fallback_args)
        .await
        .expect("405 fallback should succeed");
    assert!(summary.last_published.is_some());
    assert!(server.state.get_requests.load(Ordering::Relaxed) > 0);
}

#[tokio::test]
async fn sync_publisher_refuses_to_overwrite_competing_head() {
    let dir = TempDir::new().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let relay = TestRelay::start().await;

    let author = Keys::generate();
    let publisher = Keys::generate();
    let keys_file = dir.path().join("publisher.keys");
    std::fs::write(&keys_file, publisher.secret_key().to_bech32().unwrap()).unwrap();

    let now = unix_now_secs();
    relay.publish_event(sign_note(&author, "first note", now - 30));

    let mut pass1 = base_sync_args(vec![relay.url()]);
    pass1.tree_name = Some("guarded-tree".into());
    pass1.keys_file = Some(keys_file.clone());
    let s1 = run_inner(data_dir.clone(), pass1).await.expect("pass 1");
    let pub1 = s1.last_published.expect("pub1");

    // Inject a competing signed head from the same publisher key with a newer timestamp.
    let competing_cid = hashtree_core::Cid::public([0x42u8; 32]);
    let competing = build_public_root_event(
        &publisher,
        "guarded-tree",
        &competing_cid,
        pub1.created_at + 10,
    )
    .unwrap();
    relay.publish_event(competing.clone());

    relay.publish_event(sign_note(&author, "second note", now - 10));
    let mut pass2 = base_sync_args(vec![relay.url()]);
    pass2.allow_empty_start = false;
    pass2.tree_name = Some("guarded-tree".into());
    pass2.keys_file = Some(keys_file);

    let err = run_inner(data_dir, pass2)
        .await
        .expect_err("competing head must refuse publication");
    assert!(
        format!("{err:#}").contains("competing signed head"),
        "expected competing head refusal, got: {err:#}"
    );
}

#[test]
fn select_sample_events_preserves_boundaries_and_determinism() {
    let make_event = |i: usize| StoredNostrEvent {
        id: format!("{i:064x}"),
        pubkey: "a".repeat(64),
        created_at: 100 + i as u64,
        kind: 1,
        tags: Vec::new(),
        content: format!("ev {i}"),
        sig: "b".repeat(128),
    };
    let small: Vec<_> = (0..10).map(make_event).collect();
    assert_eq!(select_sample_events(&small, "root-a", 64).len(), 10);

    let large: Vec<_> = (0..500).map(make_event).collect();
    let s1 = select_sample_events(&large, "root-a", 32);
    let s2 = select_sample_events(&large, "root-a", 32);
    let s3 = select_sample_events(&large, "root-b", 32);
    assert_eq!(s1.len(), 32);
    assert_eq!(s1.first().unwrap().id, large.first().unwrap().id);
    assert_eq!(s1.last().unwrap().id, large.last().unwrap().id);
    assert_eq!(
        s1.iter().map(|e| &e.id).collect::<Vec<_>>(),
        s2.iter().map(|e| &e.id).collect::<Vec<_>>()
    );
    assert_ne!(
        s1.iter().map(|e| &e.id).collect::<Vec<_>>(),
        s3.iter().map(|e| &e.id).collect::<Vec<_>>()
    );
}

#[test]
fn cli_parses_nostr_index_sync_command() {
    let cli = Cli::try_parse_from([
        "htree",
        "nostr-index",
        "sync",
        "--relay",
        "wss://relay.example",
        "--verify-endpoint",
        "https://cdn.example",
        "--verify-sample-events",
        "64",
        "--tree-name",
        "nostr-event-index",
        "--publish-relay",
        "wss://pub1.example",
        "--publish-relay",
        "wss://pub2.example",
        "--min-confirmed-relays",
        "2",
        "--commit-interval-secs",
        "10",
        "--once",
    ])
    .expect("parse nostr-index sync CLI");

    let Commands::NostrIndex { command } = cli.command else {
        panic!("expected nostr-index command");
    };
    let NostrIndexCommands::Sync { options } = *command.0 else {
        panic!("expected nostr-index sync subcommand");
    };
    assert_eq!(options.relays, vec!["wss://relay.example"]);
    assert_eq!(
        options.verify_endpoint.as_deref(),
        Some("https://cdn.example")
    );
    assert_eq!(options.verify_sample_events, 64);
    assert_eq!(options.tree_name.as_deref(), Some("nostr-event-index"));
    assert_eq!(options.min_confirmed_relays, 2);
    assert!(options.once);
    assert!(!options.skip_quote_hydration);
    assert_eq!(options.hydrate_timeout_secs, 5);
    assert_eq!(options.hydrate_max_targets, 256);
}

#[tokio::test]
async fn sync_hydrates_quoted_post_and_profile_outside_allowlist_and_respects_skip_flag() {
    let dir = TempDir::new().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let relay = TestRelay::start().await;

    let in_graph = Keys::generate();
    let outsider = Keys::generate();
    let depth2_outsider = Keys::generate();
    let authors_file = dir.path().join("authors.txt");
    std::fs::write(
        &authors_file,
        format!("{}\n", in_graph.public_key().to_hex()),
    )
    .unwrap();

    let now = unix_now_secs();
    let depth2_note = sign_note(&depth2_outsider, "depth 2 note", now - 5_000);
    let quoted_note = EventBuilder::new(Kind::TextNote, "old quoted note from outside graph")
        .tags([nostr::Tag::parse(["q", &depth2_note.id.to_hex()]).unwrap()])
        .custom_created_at(Timestamp::from(now - 4_000))
        .sign_with_keys(&outsider)
        .unwrap();
    let outsider_profile = EventBuilder::new(Kind::Metadata, r#"{"name":"quoted-author"}"#)
        .custom_created_at(Timestamp::from(now - 4_500))
        .sign_with_keys(&outsider)
        .unwrap();
    let primary_note = EventBuilder::new(Kind::TextNote, "look at this quote")
        .tags([nostr::Tag::parse(["q", &quoted_note.id.to_hex()]).unwrap()])
        .custom_created_at(Timestamp::from(now - 10))
        .sign_with_keys(&in_graph)
        .unwrap();

    for ev in [&depth2_note, &quoted_note, &outsider_profile, &primary_note] {
        relay.publish_event(ev.clone());
    }

    // Default: quote hydration enabled.
    let mut args = base_sync_args(vec![relay.url()]);
    args.authors_file = Some(authors_file.clone());
    args.since = Some(now - 60);
    let summary = run_inner(data_dir.clone(), args)
        .await
        .expect("sync with quote hydration");
    assert_eq!(summary.events_hydrated, 2);
    assert_eq!(summary.events_indexed, 3);
    assert_eq!(summary.last_event_created_at, now - 10);

    let store = HashtreeStore::new(&data_dir).unwrap();
    let event_store = NostrEventStore::new(store.store_arc());
    let root = crate::app::nostr_index::parse_root_text(summary.root.as_deref().unwrap()).unwrap();
    assert!(event_store
        .get_by_id(Some(&root), &primary_note.id.to_hex())
        .await
        .unwrap()
        .is_some());
    assert!(event_store
        .get_by_id(Some(&root), &quoted_note.id.to_hex())
        .await
        .unwrap()
        .is_some());
    assert!(event_store
        .get_replaceable(Some(&root), &outsider.public_key().to_hex(), 0)
        .await
        .unwrap()
        .is_some());
    assert!(
        event_store
            .get_by_id(Some(&root), &depth2_note.id.to_hex())
            .await
            .unwrap()
            .is_none(),
        "depth-2 quote must not be hydrated"
    );

    // With --skip-quote-hydration: only the allowlisted primary note is indexed.
    let data_dir_skip = dir.path().join("data-skip");
    std::fs::create_dir_all(&data_dir_skip).unwrap();
    let mut skip_args = base_sync_args(vec![relay.url()]);
    skip_args.authors_file = Some(authors_file);
    skip_args.since = Some(now - 60);
    skip_args.skip_quote_hydration = true;
    let skip_summary = run_inner(data_dir_skip.clone(), skip_args)
        .await
        .expect("sync with skip_quote_hydration");
    assert_eq!(skip_summary.events_hydrated, 0);
    assert_eq!(skip_summary.events_indexed, 1);
    let store_skip = HashtreeStore::new(&data_dir_skip).unwrap();
    let es_skip = NostrEventStore::new(store_skip.store_arc());
    let root_skip =
        crate::app::nostr_index::parse_root_text(skip_summary.root.as_deref().unwrap()).unwrap();
    assert!(es_skip
        .get_by_id(Some(&root_skip), &quoted_note.id.to_hex())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn publish_root_pointer_adopts_partial_and_confirmed_self_publish_matching_cid() {
    let relay1 = TestRelay::start().await;
    let relay2 = TestRelay::start().await;
    let publisher = Keys::generate();
    let tree_name = "nostr-event-index";

    let key1 = hashtree_core::ObjectKey::from_bytes(&[0x12u8; 32]).unwrap();
    let key2 = hashtree_core::ObjectKey::from_bytes(&[0x22u8; 32]).unwrap();
    let prev_cid = hashtree_core::Cid {
        hash: [0x11u8; 32],
        key: Some(key1),
    };
    let next_cid = hashtree_core::Cid {
        hash: [0x21u8; 32],
        key: Some(key2),
    };
    let prev_ts = unix_now_secs().saturating_sub(30);
    let prev_ev = build_public_root_event(&publisher, tree_name, &prev_cid, prev_ts).unwrap();
    let partial_ev =
        build_public_root_event(&publisher, tree_name, &next_cid, prev_ts + 10).unwrap();

    // Case 1: relay1 received the partial self-publish for `next_cid`, while relay2 still has `prev_ev`.
    relay1.publish_event(partial_ev.clone());
    relay2.publish_event(prev_ev.clone());

    let prev_head = super::publisher::PublishedHead {
        event_id: prev_ev.id.to_hex(),
        root: "nhash1prev".into(),
        created_at: prev_ts,
        confirmed_relays: vec![relay1.url(), relay2.url()],
        signed_event: Some(prev_ev.clone()),
    };
    let cfg = super::publisher::PublishConfig {
        tree_name: tree_name.into(),
        relays: vec![relay1.url(), relay2.url()],
        min_confirmed_relays: 2,
        check_competing_head: true,
    };

    let adopted = super::publisher::publish_root_pointer(
        &publisher,
        &cfg,
        &next_cid,
        "nhash1next",
        Some(&prev_head),
    )
    .await
    .expect("partial self-publish for matching CID must be adopted and completed");
    assert_eq!(adopted.event_id, partial_ev.id.to_hex());
    assert_eq!(adopted.created_at, prev_ts + 10);
    assert_eq!(adopted.confirmed_relays.len(), 2);

    // Case 2: Both relays already have `partial_ev`, while local outbox still points to `prev_head`
    // (e.g. previous confirmation readback timed out after both relays stored the event).
    let adopted_both = super::publisher::publish_root_pointer(
        &publisher,
        &cfg,
        &next_cid,
        "nhash1next",
        Some(&prev_head),
    )
    .await
    .expect("already-quorum-confirmed self-publish must be adopted without duplicate event");
    assert_eq!(adopted_both.event_id, partial_ev.id.to_hex());
    assert_eq!(adopted_both.confirmed_relays.len(), 2);
}

#[tokio::test]
async fn publish_root_pointer_refuses_mismatched_key_or_mixed_competing_head() {
    let relay1 = TestRelay::start().await;
    let relay2 = TestRelay::start().await;
    let publisher = Keys::generate();
    let tree_name = "nostr-event-index";

    let key1 = hashtree_core::ObjectKey::from_bytes(&[0x12u8; 32]).unwrap();
    let key2 = hashtree_core::ObjectKey::from_bytes(&[0x22u8; 32]).unwrap();
    let key_wrong = hashtree_core::ObjectKey::from_bytes(&[0x99u8; 32]).unwrap();
    let prev_cid = hashtree_core::Cid {
        hash: [0x11u8; 32],
        key: Some(key1),
    };
    let next_cid = hashtree_core::Cid {
        hash: [0x21u8; 32],
        key: Some(key2),
    };
    let wrong_key_cid = hashtree_core::Cid {
        hash: [0x21u8; 32],
        key: Some(key_wrong),
    };
    let prev_ts = unix_now_secs().saturating_sub(30);
    let prev_ev = build_public_root_event(&publisher, tree_name, &prev_cid, prev_ts).unwrap();
    let matching_ev =
        build_public_root_event(&publisher, tree_name, &next_cid, prev_ts + 10).unwrap();
    let competing_ev =
        build_public_root_event(&publisher, tree_name, &wrong_key_cid, prev_ts + 10).unwrap();

    // Relay 1 has matching CID, but relay 2 has same hash with a different encryption key.
    relay1.publish_event(matching_ev);
    relay2.publish_event(competing_ev);

    let prev_head = super::publisher::PublishedHead {
        event_id: prev_ev.id.to_hex(),
        root: "nhash1prev".into(),
        created_at: prev_ts,
        confirmed_relays: vec![relay1.url(), relay2.url()],
        signed_event: Some(prev_ev),
    };
    let cfg = super::publisher::PublishConfig {
        tree_name: tree_name.into(),
        relays: vec![relay1.url(), relay2.url()],
        min_confirmed_relays: 2,
        check_competing_head: true,
    };

    let err = super::publisher::publish_root_pointer(
        &publisher,
        &cfg,
        &next_cid,
        "nhash1next",
        Some(&prev_head),
    )
    .await
    .expect_err("mismatched key must still be rejected as a competing head");
    assert!(
        format!("{err:#}").contains("competing signed head"),
        "expected competing signed head error, got: {err:#}"
    );
}

#[tokio::test]
async fn publish_root_pointer_retries_transient_connection_reset_on_relay() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::copy_bidirectional;
    use tokio::net::{TcpListener, TcpStream};

    let backing_relay = TestRelay::start().await;
    let backing_addr = backing_relay.url().trim_start_matches("ws://").to_owned();

    // Front proxy that drops the first connection immediately (simulating ECONNRESET),
    // then proxies subsequent connections transparently to `backing_relay`.
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("ws://{}", proxy.local_addr().unwrap());
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_bg = Arc::clone(&attempts);
    let proxy_task = tokio::spawn(async move {
        while let Ok((mut client, _)) = proxy.accept().await {
            let n = attempts_bg.fetch_add(1, Ordering::SeqCst);
            if n == 0 || n == 2 {
                // Drop connection #0 (during head query) and #2 (during EVENT publish).
                drop(client);
                continue;
            }
            let addr = backing_addr.clone();
            tokio::spawn(async move {
                if let Ok(mut upstream) = TcpStream::connect(&addr).await {
                    let _ = copy_bidirectional(&mut client, &mut upstream).await;
                }
            });
        }
    });

    let publisher = Keys::generate();
    let cid = hashtree_core::Cid::public([0x77u8; 32]);
    let cfg = super::publisher::PublishConfig {
        tree_name: "retry-tree".into(),
        relays: vec![proxy_url],
        min_confirmed_relays: 1,
        check_competing_head: true,
    };

    let head = super::publisher::publish_root_pointer(&publisher, &cfg, &cid, "nhash1retry", None)
        .await
        .expect("transient connection drops must be retried cleanly");
    assert_eq!(head.confirmed_relays.len(), 1);
    assert!(
        attempts.load(Ordering::SeqCst) >= 4,
        "expected dropped connections to trigger retries, got {} attempts",
        attempts.load(Ordering::SeqCst)
    );
    proxy_task.abort();
}

#[tokio::test]
async fn sync_verifier_retries_transient_http_502_and_truncated_body() {
    use hashtree_core::{sha256, Store};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let payload = b"verified-blob-payload".to_vec();
    let hash = sha256(&payload);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let payload_bg = payload.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let n = hits_bg.fetch_add(1, Ordering::SeqCst);
            let body = payload_bg.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                match n {
                    0 => {
                        let _ = sock
                            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    1 => {
                        // Truncated body (advertises 100 bytes, closes after 5 bytes).
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort")
                            .await;
                    }
                    _ => {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(&body).await;
                    }
                }
            });
        }
    });

    let verify_store = super::verifier::HttpVerifyStore::new(&endpoint).unwrap();
    let got = verify_store
        .get(&hash)
        .await
        .expect("transient 502 and truncated body must be retried cleanly");
    assert_eq!(got.as_deref(), Some(payload.as_slice()));
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    server.abort();
}
