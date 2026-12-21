use super::*;
use crate::nostr_relay::{NostrRelay, NostrRelayConfig};
use crate::root_events::PeerRootEvent;
use crate::socialgraph;
use crate::storage::HashtreeStore;
use axum::{
    body::{to_bytes, Body},
    extract::{Path as AxumPath, State as AxumState},
    response::IntoResponse,
    routing::{get, post},
    Router,
};
use futures::{SinkExt, StreamExt};
use hashtree_core::{DirEntry, MemoryStore, Store, StoreBlobRoute};
use hashtree_network::{BlobRouteEntry, BlobRouter, BlobRouterConfig};
use http_body_util::BodyExt;
use nostr::{
    nips::nip19::ToBech32, Alphabet, ClientMessage as NostrClientMessage, EventBuilder,
    JsonUtil as NostrJsonUtil, Keys, Kind, RelayMessage as NostrRelayMessage, SingleLetterTag, Tag,
    TagKind, Timestamp,
};
use sha2::Digest;
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::time::timeout;
use tokio_tungstenite::{accept_async, tungstenite::Message as TungsteniteMessage};
use tower::ServiceExt;

mod cache_read;
mod cid_range_stream;
mod daemon_status_access;

macro_rules! event_builder {
    ($kind:expr, $content:expr $(,)?) => {
        EventBuilder::new($kind, $content)
    };
    ($kind:expr, $content:expr, $tags:expr $(,)?) => {
        EventBuilder::new($kind, $content).tags($tags)
    };
}

#[derive(Clone)]
struct UpstreamBlobTestState {
    store: Arc<HashtreeStore>,
    requested_ids: Arc<std::sync::Mutex<Vec<String>>>,
}

#[derive(Clone)]
struct UpstreamBlobBatchTestState {
    store: Arc<HashtreeStore>,
    requested_ids: Arc<std::sync::Mutex<Vec<String>>>,
    batch_requests: Arc<std::sync::atomic::AtomicUsize>,
    batch_requested_hashes: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
}

#[derive(Clone)]
struct DelayedUpstreamBlobTestState {
    store: Arc<HashtreeStore>,
    requested_ids: Arc<std::sync::Mutex<Vec<String>>>,
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
    max_in_flight: Arc<std::sync::atomic::AtomicUsize>,
}

struct InFlightRequest {
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for InFlightRequest {
    fn drop(&mut self) {
        self.in_flight
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

async fn serve_blob_for_test(
    AxumState(store): AxumState<Arc<HashtreeStore>>,
    AxumPath(id): AxumPath<String>,
) -> Response<Body> {
    let id = id.strip_suffix(".bin").unwrap_or(&id).to_string();
    let Ok(hash) = from_hex(&id) else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::from("invalid hash"))
            .unwrap();
    };

    match store.get_blob(&hash) {
        Ok(Some(data)) => Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(data))
            .unwrap(),
        Ok(None) => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("missing"))
            .unwrap(),
        Err(err) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from(err.to_string()))
            .unwrap(),
    }
}

async fn serve_delayed_blob_with_request_log_for_test(
    AxumState(state): AxumState<DelayedUpstreamBlobTestState>,
    AxumPath(id): AxumPath<String>,
) -> Response<Body> {
    let active = state
        .in_flight
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        + 1;
    let _guard = InFlightRequest {
        in_flight: state.in_flight.clone(),
    };

    let mut observed = state
        .max_in_flight
        .load(std::sync::atomic::Ordering::SeqCst);
    while active > observed {
        match state.max_in_flight.compare_exchange(
            observed,
            active,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        ) {
            Ok(_) => break,
            Err(next) => observed = next,
        }
    }

    state.requested_ids.lock().unwrap().push(id.clone());
    tokio::time::sleep(Duration::from_millis(75)).await;

    let id = id.strip_suffix(".bin").unwrap_or(&id).to_string();
    let Ok(hash) = from_hex(&id) else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::from("invalid hash"))
            .unwrap();
    };

    match state.store.get_blob(&hash) {
        Ok(Some(data)) => Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(data))
            .unwrap(),
        Ok(None) => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("missing"))
            .unwrap(),
        Err(err) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from(err.to_string()))
            .unwrap(),
    }
}

async fn serve_blob_with_request_log_for_test(
    AxumState(state): AxumState<UpstreamBlobTestState>,
    AxumPath(id): AxumPath<String>,
) -> Response<Body> {
    state.requested_ids.lock().unwrap().push(id.clone());
    let id = id.strip_suffix(".bin").unwrap_or(&id).to_string();
    let Ok(hash) = from_hex(&id) else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::from("invalid hash"))
            .unwrap();
    };

    match state.store.get_blob(&hash) {
        Ok(Some(data)) => Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(data))
            .unwrap(),
        Ok(None) => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("missing"))
            .unwrap(),
        Err(err) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from(err.to_string()))
            .unwrap(),
    }
}

async fn serve_error_with_request_log_for_test(
    AxumState(requested_ids): AxumState<Arc<std::sync::Mutex<Vec<String>>>>,
    AxumPath(id): AxumPath<String>,
) -> Response<Body> {
    requested_ids.lock().unwrap().push(id);
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .body(Body::from("upstream error"))
        .unwrap()
}

async fn serve_blob_with_batch_state_for_test(
    AxumState(state): AxumState<UpstreamBlobBatchTestState>,
    AxumPath(id): AxumPath<String>,
) -> Response<Body> {
    state.requested_ids.lock().unwrap().push(id.clone());
    let id = id.strip_suffix(".bin").unwrap_or(&id).to_string();
    let Ok(hash) = from_hex(&id) else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::from("invalid hash"))
            .unwrap();
    };

    match state.store.get_blob(&hash) {
        Ok(Some(data)) => Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(data))
            .unwrap(),
        Ok(None) => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("missing"))
            .unwrap(),
        Err(err) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from(err.to_string()))
            .unwrap(),
    }
}

async fn serve_blob_batch_with_request_log_for_test(
    AxumState(state): AxumState<UpstreamBlobBatchTestState>,
    Json(request): Json<BlobBatchDownloadRequest>,
) -> Response<Body> {
    state
        .batch_requests
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    state
        .batch_requested_hashes
        .lock()
        .unwrap()
        .push(request.hashes.clone());

    download_blob_batch(
        AxumState(test_app_state(state.store.clone(), Vec::new())),
        Json(request),
    )
    .await
    .into_response()
}

fn test_app_state(store: Arc<HashtreeStore>, upstream_blossom: Vec<String>) -> AppState {
    AppState {
        store,
        buckets: None,
        social_plaintext_bucket: None,
        lease_offer: None,
        lease_receiver: None,
        auth: None,
        daemon_started_at: 1_700_000_000,
        peer_mode: crate::config::ServerMode::Normal,
        hash_get_enabled: true,
        fips_endpoint: None,
        fips_blob_resolver: None,
        fips_peer_budget: None,
        paid_retrieval: None,
        torrent_seeder: None,
        node_api_access: Default::default(),
        ui_static_dir: None,
        paid_reads: None,
        fetch_from_fips_peers: true,
        ws_relay: Arc::new(crate::server::auth::WsRelayState::new()),
        max_upload_bytes: 5 * 1024 * 1024,
        public_writes: true,
        public_plaintext_reads: true,
        require_random_untrusted_ingest: false,
        optimistic_blossom_uploads: false,
        optimistic_upload_queue_bytes: 256 * 1024 * 1024,
        optimistic_upload_queue: Arc::new(tokio::sync::Semaphore::new(256 * 1024 * 1024)),
        allowed_pubkeys: Arc::new(HashSet::new()),
        upstream_blossom: Arc::new(upstream_blossom),
        upstream_http_client: crate::server::new_upstream_http_client(),
        upstream_blossom_miss_cache: Arc::new(std::sync::Mutex::new(
            crate::server::new_lookup_cache(),
        )),
        upstream_blossom_fetch_metrics: Arc::new(
            crate::server::auth::UpstreamBlossomFetchMetrics::default(),
        ),
        blossom_upload_replicas: Arc::new(Vec::new()),
        blossom_upload_replica_queue_bytes: 256 * 1024 * 1024,
        blossom_upload_replica_queue: Arc::new(tokio::sync::Semaphore::new(256 * 1024 * 1024)),
        blossom_upload_replica_keys: None,
        blossom_upload_replica_scheduler: Arc::new(
            crate::server::blossom::BlossomUploadReplicaScheduler::new(),
        ),
        social_graph: None,
        social_graph_store: None,
        social_graph_root: None,
        socialgraph_snapshot_public: false,
        nostr_relay: None,
        nostr_provider: None,
        nostr_event_transport: None,
        nostr_relay_urls: Arc::new(Vec::new()),
        public_root_read_relays: Default::default(),
        tree_root_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        inflight_blob_fetches: Default::default(),
        inflight_blob_reads: Default::default(),
        blob_cache: Arc::new(crate::blob_cache::BlobCache::for_tests()),
        directory_listing_cache: Arc::new(std::sync::Mutex::new(crate::server::new_lookup_cache())),
        resolved_path_cache: Arc::new(std::sync::Mutex::new(crate::server::new_lookup_cache())),
        thumbnail_path_cache: Arc::new(std::sync::Mutex::new(crate::server::new_lookup_cache())),
        cid_size_cache: Arc::new(std::sync::Mutex::new(crate::server::new_lookup_cache())),
    }
}

async fn wait_for_cached_tree_root_hash(state: &AppState, cache_key: &str, expected_hash: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(cached) = get_cached_tree_root(state, cache_key) {
            if to_hex(&cached.cid.hash) == expected_hash {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for cached root {cache_key} to refresh to {expected_hash}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(feature = "lmdb")]
#[tokio::test]
async fn storage_stats_reports_quota_and_preserves_inventory_fields() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let open_store =
        || HashtreeStore::new_with_backend(temp.path(), hashtree_config::StorageBackend::Lmdb, 100);
    open_store()?.put_blob(b"unindexed")?;
    let member = hashtree_lmdb::LmdbBlobStore::with_map_size_and_external_blob_options(
        temp.path().join("blobs"),
        16 * 1024 * 1024,
        None,
    )?;
    member.put_sync(hashtree_core::sha256(b"direct"), b"direct")?;
    drop(member);
    let store = open_store()?;
    let response = storage_stats(AxumState(test_app_state(Arc::new(store), vec![])))
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 4096).await?;
    let stats: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(stats["total_dags"], 1);
    assert_eq!(stats["pinned_dags"], 0);
    assert_eq!(stats["total_bytes"], 9);
    assert_eq!(stats["quota_used_bytes"], 15);
    assert_eq!(stats["quota_limit_bytes"], 100);
    Ok(())
}

#[tokio::test]
async fn native_store_endpoint_round_trips_raw_blob() {
    let temp = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), vec![]);
    let body = Bytes::from_static(b"tiny");
    let hash = hashtree_core::sha256(&body);
    let hash_hex = to_hex(&hash);

    let put = iris_store_put(
        AxumState(state.clone()),
        AxumPath(hash_hex.clone()),
        body.clone(),
    )
    .await
    .into_response();
    assert_eq!(put.status(), StatusCode::CREATED);

    let head = iris_store_head(AxumState(state.clone()), AxumPath(hash_hex.clone()))
        .await
        .into_response();
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers()["content-length"], body.len().to_string());

    let get = iris_store_get(AxumState(state.clone()), AxumPath(hash_hex.clone()))
        .await
        .into_response();
    assert_eq!(get.status(), StatusCode::OK);
    let bytes = to_bytes(get.into_body(), usize::MAX).await.unwrap();
    assert_eq!(bytes, body);

    let delete = iris_store_delete(AxumState(state.clone()), AxumPath(hash_hex.clone()))
        .await
        .into_response();
    assert_eq!(delete.status(), StatusCode::OK);
    assert_eq!(store.get_blob(&hash).unwrap(), None);

    let missing = iris_store_get(AxumState(state), AxumPath(hash_hex))
        .await
        .into_response();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn native_store_endpoint_rejects_hash_mismatch() {
    let temp = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp.path().join("store")).unwrap());
    let state = test_app_state(store, vec![]);
    let wrong_hash = to_hex(&[1u8; 32]);

    let response = iris_store_put(
        AxumState(state),
        AxumPath(wrong_hash),
        Bytes::from_static(b"tiny"),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn blob_batch_download_serves_present_hashes_in_binary_frame() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), vec![]);

    let first = b"batch-first".to_vec();
    let second = b"batch-second".to_vec();
    let first_hash = hashtree_core::sha256(&first);
    let second_hash = hashtree_core::sha256(&second);
    store.put_blob(&first).unwrap();
    store.put_blob(&second).unwrap();

    let missing_hash = [9u8; 32];
    let response = download_blob_batch(
        AxumState(state),
        Json(BlobBatchDownloadRequest {
            hashes: vec![
                to_hex(&first_hash),
                to_hex(&missing_hash),
                to_hex(&second_hash),
            ],
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/vnd.hashtree.blob-batch.v1+octet-stream")
    );

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let entries = decode_blob_batch_download_response(&body).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].hash, first_hash);
    assert_eq!(entries[0].data, first);
    assert_eq!(entries[1].hash, second_hash);
    assert_eq!(entries[1].data, second);
}

fn allow_plaintext_read_author(state: &mut AppState, keys: &Keys) -> String {
    let npub = keys.public_key().to_bech32().unwrap();
    Arc::make_mut(&mut state.allowed_pubkeys).insert(keys.public_key().to_hex());
    npub
}

async fn test_nostr_relay(dir: &TempDir, allowed_pubkey: String) -> Arc<NostrRelay> {
    let graph_store =
        socialgraph::open_social_graph_store_with_mapsize(dir.path(), Some(128 * 1024 * 1024))
            .unwrap();
    let backend: Arc<dyn socialgraph::SocialGraphBackend> = graph_store.clone();
    let mut allowed = HashSet::new();
    allowed.insert(allowed_pubkey.clone());
    let access = Arc::new(socialgraph::SocialGraphAccessControl::new(
        Arc::clone(&backend),
        0,
        allowed,
    ));

    Arc::new(
        NostrRelay::new(
            backend,
            dir.path().join("relay"),
            HashSet::from([allowed_pubkey]),
            Some(access),
            NostrRelayConfig {
                spambox_db_max_bytes: 0,
                ..Default::default()
            },
        )
        .unwrap(),
    )
}

async fn spawn_mock_upstream_relay(events: Vec<nostr::Event>, match_filters: bool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind relay");
    let addr = listener.local_addr().expect("relay addr");
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept relay");
        let ws = accept_async(stream).await.expect("accept websocket");
        let (mut write, mut read) = ws.split();

        while let Some(Ok(message)) = read.next().await {
            let TungsteniteMessage::Text(text) = message else {
                continue;
            };
            let Ok(parsed) = NostrClientMessage::from_json(text.as_bytes()) else {
                continue;
            };
            if let NostrClientMessage::Req {
                subscription_id,
                filters,
            } = parsed
            {
                let subscription_id = subscription_id.into_owned();
                let filters = filters
                    .into_iter()
                    .map(|filter| filter.into_owned())
                    .collect::<Vec<_>>();
                for event in events.iter().filter(|event| {
                    !match_filters
                        || filters
                            .iter()
                            .any(|filter| filter.match_event(event, Default::default()))
                }) {
                    let _ = write
                        .send(TungsteniteMessage::Text(
                            NostrRelayMessage::event(subscription_id.clone(), event.clone())
                                .as_json(),
                        ))
                        .await;
                }
                let _ = write
                    .send(TungsteniteMessage::Text(
                        NostrRelayMessage::eose(subscription_id).as_json(),
                    ))
                    .await;
            }
        }
    });
    format!("ws://{}", addr)
}

#[tokio::test]
async fn test_query_upstream_blossom_no_servers() {
    let servers: Vec<String> = vec![];
    let result = query_upstream_blossom(
        crate::server::new_upstream_http_client(),
        &servers,
        "abc123",
    )
    .await;
    assert!(result.is_none());
}

#[tokio::test]
async fn daemon_status_exposes_fips_relay_and_queue_metadata() {
    let temp = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp.path()).unwrap());
    let mut state = test_app_state(store, vec![]);
    state.nostr_relay_urls = Arc::new(vec![
        "wss://relay.damus.io".to_string(),
        "wss://nos.lol".to_string(),
    ]);
    state.ws_relay.note_upstream_relay_send(512);
    state.ws_relay.note_upstream_relay_receive(1024);
    crate::server::status_metrics::record_http_status_for_test(StatusCode::SWITCHING_PROTOCOLS);
    crate::server::status_metrics::record_http_status_for_test(StatusCode::OK);
    crate::server::status_metrics::record_http_status_for_test(StatusCode::NOT_FOUND);
    crate::server::status_metrics::record_http_status_for_test(StatusCode::SERVICE_UNAVAILABLE);
    let optimistic_upload_queue_bytes = state.optimistic_upload_queue_bytes as u64;
    let blossom_upload_replica_queue_bytes = state.blossom_upload_replica_queue_bytes as u64;

    let response = daemon_status(
        AxumState(state),
        HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 21417))),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["relay"]["enabled"], true);
    assert_eq!(json["relay"]["bytes_sent"], 512);
    assert_eq!(json["relay"]["bytes_received"], 1024);
    assert_eq!(json["upstream"]["nostr_relays"], 2);
    assert_eq!(json["upstream"]["blossom_fetch"]["lookup_attempts"], 0);
    assert_eq!(json["upstream"]["blossom_fetch"]["hits"], 0);
    assert_eq!(json["upstream"]["blossom_fetch"]["explicit_misses"], 0);
    assert_eq!(json["upstream"]["blossom_fetch"]["indeterminate_misses"], 0);
    assert_eq!(json["upstream"]["blossom_fetch"]["miss_cache_hits"], 0);
    assert_eq!(json["mode"], "normal");
    assert_eq!(json["capabilities"]["hash_get"], true);
    assert_eq!(json["daemon_started_at"], 1_700_000_000u64);
    assert!(json["uptime_seconds"].as_u64().unwrap() > 0);
    assert!(json["queues"]["blob_reads"]["limit"].as_u64().unwrap() > 0);
    assert!(json["queues"]["blob_writes"]["limit"].as_u64().unwrap() > 0);
    assert!(
        json["queues"]["blob_writes"]["queue_timeout_ms"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(
        json["queues"]["optimistic_uploads"]["max_bytes"],
        optimistic_upload_queue_bytes
    );
    assert_eq!(
        json["queues"]["upload_replication"]["max_bytes"],
        blossom_upload_replica_queue_bytes
    );
    assert!(
        json["queues"]["upload_replication"]["coalesce_queue_capacity_jobs"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        json["queues"]["upload_replication"]["coalesce_max_blobs"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        json["queues"]["upload_replication"]["upload_concurrency"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(json["queues"]["upload_replication"]["accepted_batches"]
        .as_u64()
        .is_some());
    assert!(json["queues"]["upload_replication"]["failed_batches"]
        .as_u64()
        .is_some());
    assert!(
        json["http"]["status_classes"]["recent"]["1xx"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert!(
        json["http"]["status_classes"]["recent"]["2xx"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert!(
        json["http"]["status_classes"]["recent"]["4xx"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert!(
        json["http"]["status_classes"]["recent"]["5xx"]
            .as_u64()
            .unwrap()
            >= 1
    );
}

#[tokio::test]
async fn daemon_status_reads_native_fips_endpoint_without_legacy_transport() {
    let temp = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp.path()).unwrap());
    let mut options = hashtree_fips_transport::FipsEndpointOptions::new(
        Keys::generate().secret_key().to_bech32().unwrap(),
    );
    options.discovery_scope = format!("status-test-{}", uuid::Uuid::new_v4());
    options.enable_udp = true;
    options.udp_bind_addr = Some("127.0.0.1:0".to_string());
    options.enable_webrtc = false;
    options.enable_local_rendezvous = false;
    options.enable_lan_discovery = false;
    options.relays.clear();
    let endpoint = hashtree_fips_transport::bind_fips_endpoint(options)
        .await
        .unwrap();
    let mut state = test_app_state(store, vec![]);
    state.fips_endpoint = Some(endpoint.native_endpoint.clone());

    let response = daemon_status(
        AxumState(state),
        HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 21417))),
    )
    .await
    .into_response();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["fips"]["enabled"], true);
    assert_eq!(json["fips"]["total_peers"], 0);
    assert_eq!(json["fips"]["connected_peers"], 0);
    assert_eq!(json["fips"]["peers"], serde_json::json!([]));
    assert_eq!(json["fips"]["peer_statuses"], serde_json::json!([]));
    assert_eq!(json["capabilities"]["fips"], true);
    endpoint.native_endpoint.shutdown().await.unwrap();
}

#[tokio::test]
async fn daemon_status_reports_truthful_native_fips_connection_state() {
    async fn endpoint(
        keys: &Keys,
        scope: &str,
    ) -> (hashtree_fips_transport::BoundFipsEndpoint, String) {
        let mut options = hashtree_fips_transport::FipsEndpointOptions::new(
            keys.secret_key().to_bech32().unwrap(),
        );
        options.discovery_scope = scope.to_string();
        options.enable_udp = true;
        options.udp_bind_addr = Some("127.0.0.1:0".to_string());
        options.enable_webrtc = false;
        options.enable_local_rendezvous = false;
        options.enable_lan_discovery = false;
        options.share_local_candidates = false;
        options.relays.clear();
        let endpoint = hashtree_fips_transport::bind_fips_endpoint(options)
            .await
            .unwrap();
        let addrs = endpoint
            .native_endpoint
            .bound_udp_listen_addrs()
            .await
            .unwrap();
        let [addr] = addrs.as_slice() else {
            panic!("expected exactly one bound UDP listener, got {addrs:?}");
        };
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
        (endpoint, addr.to_string())
    }

    let temp = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp.path()).unwrap());
    let scope = format!("status-connected-test-{}", uuid::Uuid::new_v4());
    let (left, left_addr) = endpoint(&Keys::generate(), &scope).await;
    let (right, right_addr) = endpoint(&Keys::generate(), &scope).await;
    hashtree_fips_transport::set_fips_peer_configs(
        left.native_endpoint.as_ref(),
        vec![hashtree_fips_transport::FipsPeerConfig {
            npub: right.local_peer_id.clone(),
            udp_addresses: vec![right_addr.clone()],
        }],
    )
    .await
    .unwrap();
    hashtree_fips_transport::set_fips_peer_configs(
        right.native_endpoint.as_ref(),
        vec![hashtree_fips_transport::FipsPeerConfig {
            npub: left.local_peer_id.clone(),
            udp_addresses: vec![left_addr],
        }],
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            if left
                .native_endpoint
                .peers()
                .await
                .unwrap()
                .iter()
                .any(|peer| peer.npub == right.local_peer_id && peer.connected)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("native FIPS endpoints did not connect");

    let mut state = test_app_state(store, vec![]);
    state.fips_endpoint = Some(left.native_endpoint.clone());
    let response = daemon_status(
        AxumState(state),
        HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 21417))),
    )
    .await
    .into_response();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["fips"]["total_peers"], 1);
    assert_eq!(json["fips"]["connected_peers"], 1);
    assert_eq!(json["fips"]["peers"][0], right.local_peer_id);
    assert_eq!(
        json["fips"]["peer_statuses"][0]["npub"],
        right.local_peer_id
    );
    assert_eq!(json["fips"]["peer_statuses"][0]["connected"], true);
    assert_eq!(json["fips"]["peer_statuses"][0]["transport_type"], "udp");
    assert_eq!(
        json["fips"]["peer_statuses"][0]["transport_addr"],
        right_addr
    );
    for counter in ["bytes_sent", "bytes_recv", "packets_sent", "packets_recv"] {
        assert!(json["fips"]["peer_statuses"][0][counter].as_u64().is_some());
    }

    left.native_endpoint.shutdown().await.unwrap();
    right.native_endpoint.shutdown().await.unwrap();
}

#[tokio::test]
async fn daemon_status_reports_assist_mode_and_disabled_hash_get() {
    let temp = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp.path()).unwrap());
    let mut state = test_app_state(store, vec![]);
    state.peer_mode = crate::config::ServerMode::Assist;
    state.hash_get_enabled = false;

    let response = daemon_status(
        AxumState(state),
        HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 21417))),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["mode"], "assist");
    assert_eq!(json["capabilities"]["hash_get"], false);
}

#[tokio::test]
async fn first_available_fetch_prefers_fast_success() {
    let result = first_available_fetch(vec![
        async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(Some("slow"))
        }
        .boxed(),
        async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Ok(Some("fast"))
        }
        .boxed(),
    ])
    .await
    .unwrap();

    assert_eq!(result, Some("fast"));
}

#[tokio::test]
async fn first_available_fetch_skips_empty_results() {
    let result = first_available_fetch(vec![
        async { Ok(None::<&'static str>) }.boxed(),
        async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Ok(Some("available"))
        }
        .boxed(),
    ])
    .await
    .unwrap();

    assert_eq!(result, Some("available"));
}

#[tokio::test]
async fn first_available_fetch_preserves_failure_when_no_route_hits() {
    let result = first_available_fetch(vec![
        async { Ok(None::<&'static str>) }.boxed(),
        async { Err::<Option<&'static str>, _>("route failed".to_string()) }.boxed(),
    ])
    .await;

    assert_eq!(result.unwrap_err(), "route failed");
}

#[tokio::test]
async fn await_fetch_task_returns_result() {
    let result = await_fetch_task("test", "abc123", async { Ok(Some(7usize)) })
        .await
        .unwrap();
    assert_eq!(result, Some(7));
}

#[tokio::test]
async fn await_fetch_task_recovers_from_panic() {
    let result: Result<Option<usize>, String> = await_fetch_task("test", "abc123", async move {
        panic!("boom");
    })
    .await;

    assert!(result.is_err());
}

async fn blob_resolver_with_source(
    local: Arc<crate::storage::StorageRouter>,
    source: Arc<MemoryStore>,
) -> Arc<crate::fips_transport::DaemonBlobResolver> {
    Arc::new(
        BlobRouter::new(
            vec![
                BlobRouteEntry::new(
                    "configured-store",
                    Arc::new(StoreBlobRoute::new(local.clone())),
                ),
                BlobRouteEntry::new("source", Arc::new(StoreBlobRoute::new(source))),
            ],
            Some(local),
            BlobRouterConfig {
                request_timeout: Duration::from_millis(100),
                ..Default::default()
            },
        )
        .expect("test blob router"),
    )
}

/// A paid provider that has the blob and counts how often it is asked.
struct CountingPaidRoute {
    source: StoreBlobRoute<MemoryStore>,
    asked: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl hashtree_core::BlobRoute for CountingPaidRoute {
    async fn route(
        &self,
        request: hashtree_core::BlobRequest,
    ) -> Result<hashtree_core::BlobReply, hashtree_core::StoreError> {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.source.route(request).await
    }
}

#[tokio::test]
async fn an_http_read_buys_only_where_allowed_and_only_after_the_free_sources() {
    let data = b"sold by a paid provider and by nobody else".to_vec();
    let hash = sha256(&data);
    let other = b"also sold only by the paid provider here".to_vec();
    let other_hash = sha256(&other);
    let paid_store = Arc::new(MemoryStore::new());
    paid_store.put(hash, data.clone()).await.unwrap();
    paid_store.put(other_hash, other.clone()).await.unwrap();
    let paid = Arc::new(CountingPaidRoute {
        source: StoreBlobRoute::new(paid_store),
        asked: Default::default(),
    });
    let asked = || paid.asked.load(std::sync::atomic::Ordering::SeqCst);
    let temp_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let free_source = Arc::new(MemoryStore::new());
    let resolver = Arc::new(
        BlobRouter::new(
            vec![
                BlobRouteEntry::new(
                    "configured-store",
                    Arc::new(StoreBlobRoute::new(local_store.store_arc())),
                ),
                BlobRouteEntry::new("free", Arc::new(StoreBlobRoute::new(free_source.clone()))),
            ],
            Some(local_store.store_arc()),
            BlobRouterConfig::default(),
        )
        .unwrap(),
    );
    let paid_router = Arc::new(
        BlobRouter::new(
            vec![BlobRouteEntry::paid("paid:archive", paid.clone())],
            None,
            BlobRouterConfig::default(),
        )
        .unwrap(),
    );
    let mut state = test_app_state(local_store.clone(), Vec::new());
    state.fips_blob_resolver = Some(resolver.clone());

    // Not allowed to pay: a miss, and the provider is not even asked.
    assert!(!fetch_and_cache_blob(&state, &hash).await.unwrap());
    assert_eq!(asked(), 0);

    // A free source has another blob: the provider is not asked for it.
    let free_data = b"free from another route of the router".to_vec();
    let free_hash = sha256(&free_data);
    free_source.put(free_hash, free_data).await.unwrap();
    state.paid_reads = Some(paid_router);
    assert!(fetch_and_cache_blob(&state, &free_hash).await.unwrap());
    assert_eq!(asked(), 0);

    // Every free source answered that it has none: bought once and cached.
    assert!(fetch_and_cache_blob(&state, &hash).await.unwrap());
    assert_eq!(asked(), 1);
    assert_eq!(local_store.get_blob(&hash).unwrap(), Some(data));

    // A free source that fails has finished without data too: the read
    // falls through to the paid provider.
    let corrupt = Arc::new(MemoryStore::new());
    corrupt
        .put(other_hash, b"not the blob".to_vec())
        .await
        .unwrap();
    let missing = sha256(b"nobody has this one");
    corrupt
        .put(missing, b"not that one either".to_vec())
        .await
        .unwrap();
    let mut routes = resolver.routes().await;
    routes.push(BlobRouteEntry::new(
        "corrupt",
        Arc::new(StoreBlobRoute::new(corrupt)),
    ));
    resolver.set_routes(routes).await.unwrap();
    assert!(fetch_and_cache_blob(&state, &other_hash).await.unwrap());
    assert_eq!(asked(), 2);
    assert_eq!(local_store.get_blob(&other_hash).unwrap(), Some(other));

    // When the paid provider has nothing either, the free source's failure
    // is what the read reports, not a miss.
    let error = fetch_and_cache_blob(&state, &missing).await.unwrap_err();
    assert!(error.contains("wrong hash"), "{error}");
    assert_eq!(asked(), 3);
}

#[tokio::test]
async fn fetch_and_cache_blob_uses_canonical_fips_resolver() {
    let source_store = Arc::new(MemoryStore::new());
    let data = b"hashtree daemon over fips".to_vec();
    let digest = sha2::Sha256::digest(&data);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&digest);
    source_store.put(hash, data.clone()).await.unwrap();

    let temp_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let resolver = blob_resolver_with_source(local_store.store_arc(), source_store).await;

    let mut state = test_app_state(local_store.clone(), Vec::new());
    state.fips_blob_resolver = Some(resolver);

    assert!(fetch_and_cache_blob(&state, &hash).await.unwrap());
    assert_eq!(local_store.get_blob(&hash).unwrap(), Some(data));
}

#[tokio::test]
async fn canonical_fips_no_result_and_failure_remain_distinct() {
    let missing = sha256(b"missing from this bounded search");
    let temp_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let empty_resolver =
        blob_resolver_with_source(local_store.store_arc(), Arc::new(MemoryStore::new())).await;
    let mut state = test_app_state(local_store.clone(), Vec::new());
    state.fips_blob_resolver = Some(empty_resolver);
    assert!(!fetch_and_cache_blob(&state, &missing).await.unwrap());

    let corrupt_source = Arc::new(MemoryStore::new());
    corrupt_source
        .put(missing, b"wrong content".to_vec())
        .await
        .unwrap();
    state.fips_blob_resolver =
        Some(blob_resolver_with_source(local_store.store_arc(), corrupt_source).await);
    assert!(fetch_and_cache_blob(&state, &missing).await.is_err());
    let corrupt_source = Arc::new(MemoryStore::new());
    corrupt_source
        .put(missing, b"still wrong".to_vec())
        .await
        .unwrap();
    state.fips_blob_resolver =
        Some(blob_resolver_with_source(local_store.store_arc(), corrupt_source).await);

    let response = serve_content_or_blob(
        State(state),
        Path(format!("{}.bin", hex::encode(missing))),
        Query(HashMap::new()),
        axum::http::Method::GET,
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43124))),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn serve_content_or_blob_fetches_through_canonical_fips_resolver() {
    let source_store = Arc::new(MemoryStore::new());
    let data = b"raw hashtree/fips route fetch".to_vec();
    let digest = sha2::Sha256::digest(&data);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&digest);
    let hash_hex = hex::encode(hash);
    source_store.put(hash, data.clone()).await.unwrap();

    let temp_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let resolver = blob_resolver_with_source(local_store.store_arc(), source_store).await;

    let mut state = test_app_state(local_store.clone(), Vec::new());
    state.fips_blob_resolver = Some(resolver);

    let response = serve_content_or_blob(
        State(state),
        Path(format!("{hash_hex}.bin")),
        Query(HashMap::new()),
        axum::http::Method::GET,
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), data.as_slice());
    assert_eq!(local_store.get_blob(&hash).unwrap(), Some(data));
}

#[tokio::test]
async fn test_query_upstream_blossom_invalid_server() {
    let servers = vec!["http://localhost:99999".to_string()];
    let result = query_upstream_blossom(
        crate::server::new_upstream_http_client(),
        &servers,
        "abc123",
    )
    .await;
    assert!(result.is_none());
}

#[tokio::test]
async fn test_query_upstream_blossom_hash_format() {
    // Test with valid SHA256 hash format but non-existent server
    let servers = vec!["http://localhost:99999".to_string()];
    let hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let result =
        query_upstream_blossom(crate::server::new_upstream_http_client(), &servers, hash).await;
    assert!(result.is_none());
}

#[tokio::test]
async fn test_query_upstream_blossom_uses_bin_suffix() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let requested_ids = Arc::new(std::sync::Mutex::new(Vec::new()));

    let data = b"hello blossom";
    store.put_blob(data).unwrap();
    let hash_hex = hex::encode(sha2::Sha256::digest(data));

    let upstream_router = Router::new()
        .route("/:id", get(serve_blob_with_request_log_for_test))
        .with_state(UpstreamBlobTestState {
            store: store.clone(),
            requested_ids: requested_ids.clone(),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_server =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });

    let result = query_upstream_blossom(
        crate::server::new_upstream_http_client(),
        &[format!("http://{}", upstream_addr)],
        &hash_hex,
    )
    .await
    .expect("fetch blob");
    assert_eq!(result.0, data);
    assert_eq!(result.1, format!("http://{}", upstream_addr));
    assert_eq!(
        requested_ids.lock().unwrap().as_slice(),
        &[format!("{}.bin", hash_hex)]
    );

    upstream_server.abort();
}

#[tokio::test]
async fn query_upstream_blossom_uses_first_server_that_responds() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let requested_ids = Arc::new(std::sync::Mutex::new(Vec::new()));

    let data = b"parallel blossom";
    store.put_blob(data).unwrap();
    let hash_hex = hex::encode(sha2::Sha256::digest(data));

    let slow_router = Router::new().route(
        "/:id",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(11)).await;
            StatusCode::GATEWAY_TIMEOUT
        }),
    );
    let slow_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_addr = slow_listener.local_addr().unwrap();
    let slow_server =
        tokio::spawn(async move { axum::serve(slow_listener, slow_router).await.unwrap() });

    let fast_router = Router::new()
        .route("/:id", get(serve_blob_with_request_log_for_test))
        .with_state(UpstreamBlobTestState {
            store: store.clone(),
            requested_ids: requested_ids.clone(),
        });
    let fast_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fast_addr = fast_listener.local_addr().unwrap();
    let fast_server =
        tokio::spawn(async move { axum::serve(fast_listener, fast_router).await.unwrap() });

    let result = timeout(
        Duration::from_secs(3),
        query_upstream_blossom(
            crate::server::new_upstream_http_client(),
            &[
                format!("http://{}", slow_addr),
                format!("http://{}", fast_addr),
            ],
            &hash_hex,
        ),
    )
    .await
    .expect("parallel upstream query completed")
    .expect("fetch blob");

    assert_eq!(result.0, data);
    assert_eq!(result.1, format!("http://{}", fast_addr));
    assert_eq!(
        requested_ids.lock().unwrap().as_slice(),
        &[format!("{}.bin", hash_hex)]
    );

    slow_server.abort();
    fast_server.abort();
}

#[tokio::test]
async fn ensure_blob_available_coalesces_concurrent_upstream_fetches() {
    let source_dir = TempDir::new().unwrap();
    let source_store = Arc::new(HashtreeStore::new(source_dir.path().join("source-db")).unwrap());
    let requested_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
    let data = b"shared-upstream-blob";
    source_store.put_blob(data).unwrap();
    let hash = from_hex(&hex::encode(sha2::Sha256::digest(data))).unwrap();

    let upstream_router = Router::new()
        .route("/:id", get(serve_blob_with_request_log_for_test))
        .with_state(UpstreamBlobTestState {
            store: source_store.clone(),
            requested_ids: requested_ids.clone(),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_server =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });

    let local_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(local_dir.path().join("local-db")).unwrap());
    let state = test_app_state(
        local_store.clone(),
        vec![format!("http://{}", upstream_addr)],
    );

    let (first, second, third) = tokio::join!(
        ensure_blob_available(&state, &hash),
        ensure_blob_available(&state, &hash),
        ensure_blob_available(&state, &hash),
    );

    assert!(first.unwrap());
    assert!(second.unwrap());
    assert!(third.unwrap());
    assert_eq!(
        requested_ids.lock().unwrap().as_slice(),
        &[format!("{}.bin", hex::encode(hash))]
    );
    assert!(local_store.get_blob(&hash).unwrap().is_some());
    let fetch_metrics = state.upstream_blossom_fetch_metrics.snapshot();
    assert_eq!(fetch_metrics.lookup_attempts, 1);
    assert_eq!(fetch_metrics.hits, 1);
    assert_eq!(fetch_metrics.hit_bytes, data.len() as u64);
    assert_eq!(fetch_metrics.explicit_misses, 0);
    assert_eq!(fetch_metrics.indeterminate_misses, 0);
    assert_eq!(fetch_metrics.miss_cache_hits, 0);

    upstream_server.abort();
}

#[tokio::test]
async fn ensure_blob_available_caches_sequential_explicit_upstream_misses() {
    let source_dir = TempDir::new().unwrap();
    let source_store = Arc::new(HashtreeStore::new(source_dir.path().join("source-db")).unwrap());
    let requested_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
    let missing_hash = sha256(b"not in upstream");

    let upstream_router = Router::new()
        .route("/:id", get(serve_blob_with_request_log_for_test))
        .with_state(UpstreamBlobTestState {
            store: source_store.clone(),
            requested_ids: requested_ids.clone(),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_server =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });

    let local_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(local_dir.path().join("local-db")).unwrap());
    let state = test_app_state(local_store, vec![format!("http://{}", upstream_addr)]);

    assert!(!ensure_blob_available(&state, &missing_hash).await.unwrap());
    assert!(!ensure_blob_available(&state, &missing_hash).await.unwrap());
    assert_eq!(
        requested_ids.lock().unwrap().as_slice(),
        &[format!("{}.bin", hex::encode(missing_hash))]
    );
    let fetch_metrics = state.upstream_blossom_fetch_metrics.snapshot();
    assert_eq!(fetch_metrics.lookup_attempts, 1);
    assert_eq!(fetch_metrics.hits, 0);
    assert_eq!(fetch_metrics.hit_bytes, 0);
    assert_eq!(fetch_metrics.explicit_misses, 1);
    assert_eq!(fetch_metrics.indeterminate_misses, 0);
    assert_eq!(fetch_metrics.miss_cache_hits, 1);

    upstream_server.abort();
}

#[tokio::test]
async fn ensure_blob_available_retries_indeterminate_upstream_misses() {
    let requested_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
    let missing_hash = sha256(b"upstream errored before answering");

    let upstream_router = Router::new()
        .route("/:id", get(serve_error_with_request_log_for_test))
        .with_state(requested_ids.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_server =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });

    let local_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(local_dir.path().join("local-db")).unwrap());
    let state = test_app_state(local_store, vec![format!("http://{}", upstream_addr)]);

    assert!(ensure_blob_available(&state, &missing_hash).await.is_err());
    assert!(ensure_blob_available(&state, &missing_hash).await.is_err());
    assert_eq!(
        requested_ids.lock().unwrap().as_slice(),
        &[
            format!("{}.bin", hex::encode(missing_hash)),
            format!("{}.bin", hex::encode(missing_hash)),
        ]
    );
    let fetch_metrics = state.upstream_blossom_fetch_metrics.snapshot();
    assert_eq!(fetch_metrics.lookup_attempts, 2);
    assert_eq!(fetch_metrics.hits, 0);
    assert_eq!(fetch_metrics.hit_bytes, 0);
    assert_eq!(fetch_metrics.explicit_misses, 0);
    assert_eq!(fetch_metrics.indeterminate_misses, 2);
    assert_eq!(fetch_metrics.miss_cache_hits, 0);

    upstream_server.abort();
}

#[tokio::test]
async fn fetch_missing_chunk_coalesces_concurrent_upstream_fetches() {
    let source_dir = TempDir::new().unwrap();
    let source_store = Arc::new(HashtreeStore::new(source_dir.path().join("source-db")).unwrap());
    let requested_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
    let data = b"shared-missing-child-chunk";
    source_store.put_blob(data).unwrap();
    let hash_hex = hex::encode(sha2::Sha256::digest(data));

    let upstream_router = Router::new()
        .route("/:id", get(serve_blob_with_request_log_for_test))
        .with_state(UpstreamBlobTestState {
            store: source_store.clone(),
            requested_ids: requested_ids.clone(),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_server =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });

    let local_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(local_dir.path().join("local-db")).unwrap());
    let state = test_app_state(
        local_store.clone(),
        vec![format!("http://{}", upstream_addr)],
    );

    let (first, second, third) = tokio::join!(
        async {
            let mut seen = HashSet::new();
            fetch_missing_chunk(&state, &mut seen, &hash_hex).await
        },
        async {
            let mut seen = HashSet::new();
            fetch_missing_chunk(&state, &mut seen, &hash_hex).await
        },
        async {
            let mut seen = HashSet::new();
            fetch_missing_chunk(&state, &mut seen, &hash_hex).await
        },
    );

    assert!(first.unwrap());
    assert!(second.unwrap());
    assert!(third.unwrap());
    assert_eq!(
        requested_ids.lock().unwrap().as_slice(),
        &[format!("{}.bin", hash_hex)]
    );
    assert!(local_store
        .get_blob(&from_hex(&hash_hex).unwrap())
        .unwrap()
        .is_some());

    upstream_server.abort();
}

#[tokio::test]
async fn get_cid_with_fetch_prefetches_missing_file_chunks_concurrently() {
    let source_dir = TempDir::new().unwrap();
    let source_store = Arc::new(HashtreeStore::new(source_dir.path().join("source-db")).unwrap());
    let source_tree =
        HashTree::new(HashTreeConfig::new(source_store.store_arc()).with_chunk_size(64 * 1024));
    let data: Vec<u8> = (0..(512 * 1024 + 17)).map(|i| (i % 251) as u8).collect();
    let (cid, _) = source_tree.put(&data).await.unwrap();

    let requested_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
    let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let max_in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let upstream_router = Router::new()
        .route("/:id", get(serve_delayed_blob_with_request_log_for_test))
        .with_state(DelayedUpstreamBlobTestState {
            store: source_store.clone(),
            requested_ids: requested_ids.clone(),
            in_flight: in_flight.clone(),
            max_in_flight: max_in_flight.clone(),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_server =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });

    let local_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(local_dir.path().join("local-db")).unwrap());
    let encrypted_file_node = source_store
        .get_blob(&cid.hash)
        .unwrap()
        .expect("source file node");
    local_store.put_blob(&encrypted_file_node).unwrap();

    let state = test_app_state(
        local_store.clone(),
        vec![format!("http://{}", upstream_addr)],
    );
    let local_tree =
        HashTree::new(HashTreeConfig::new(Arc::new(PooledReadStore::new(state.clone()))).public());

    let fetched = get_cid_with_fetch(&state, &local_tree, &cid)
        .await
        .unwrap()
        .expect("fetched file");

    assert_eq!(fetched, data);
    assert!(
        requested_ids.lock().unwrap().len() > 1,
        "expected multiple missing leaf chunks to be fetched"
    );
    assert!(
        max_in_flight.load(std::sync::atomic::Ordering::SeqCst) > 1,
        "missing file chunks should be fetched concurrently"
    );

    upstream_server.abort();
}

#[tokio::test]
async fn get_cid_with_fetch_uses_upstream_blob_batch_for_missing_file_chunks() {
    let source_dir = TempDir::new().unwrap();
    let source_store = Arc::new(HashtreeStore::new(source_dir.path().join("source-db")).unwrap());
    let source_tree =
        HashTree::new(HashTreeConfig::new(source_store.store_arc()).with_chunk_size(64 * 1024));
    let data: Vec<u8> = (0..(512 * 1024 + 17)).map(|i| (i % 251) as u8).collect();
    let (cid, _) = source_tree.put(&data).await.unwrap();

    let requested_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
    let batch_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let batch_requested_hashes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let upstream_router = Router::new()
        .route(
            "/blob/batch",
            post(serve_blob_batch_with_request_log_for_test),
        )
        .route("/:id", get(serve_blob_with_batch_state_for_test))
        .with_state(UpstreamBlobBatchTestState {
            store: source_store.clone(),
            requested_ids: requested_ids.clone(),
            batch_requests: batch_requests.clone(),
            batch_requested_hashes: batch_requested_hashes.clone(),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_server =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });

    let local_dir = TempDir::new().unwrap();
    let local_store = Arc::new(
        HashtreeStore::new_with_backend(
            local_dir.path().join("local-db"),
            hashtree_config::StorageBackend::Fs,
            1,
        )
        .unwrap(),
    );
    let encrypted_file_node = source_store
        .get_blob(&cid.hash)
        .unwrap()
        .expect("source file node");
    local_store.put_blob(&encrypted_file_node).unwrap();

    let state = test_app_state(
        local_store.clone(),
        vec![format!("http://{}", upstream_addr)],
    );
    let local_tree =
        HashTree::new(HashTreeConfig::new(Arc::new(PooledReadStore::new(state.clone()))).public());

    let fetched = get_cid_with_fetch(&state, &local_tree, &cid)
        .await
        .unwrap()
        .expect("fetched file");

    assert_eq!(fetched, data);
    assert!(
        batch_requests.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "expected read-through to use the blob batch endpoint"
    );
    assert!(
        requested_ids.lock().unwrap().is_empty(),
        "batch-capable upstream should not need per-blob GET fallback"
    );
    assert!(
        batch_requested_hashes
            .lock()
            .unwrap()
            .iter()
            .any(|hashes| hashes.len() > 1),
        "expected at least one multi-blob batch request"
    );

    upstream_server.abort();
}

#[tokio::test]
async fn resolve_thumbnail_path_prefers_root_thumbnail() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()));
    let state = test_app_state(store.clone(), Vec::new());

    let (thumb_cid, _size) = tree.put(b"thumb").await.unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("thumbnail.jpg", &thumb_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();

    let resolved = resolve_thumbnail_path(&state, &tree, &root_cid, "thumbnail")
        .await
        .unwrap();
    assert_eq!(resolved.as_deref(), Some("thumbnail.jpg"));
}

#[tokio::test]
async fn resolve_thumbnail_path_accepts_generic_image_names() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()));
    let state = test_app_state(store.clone(), Vec::new());

    let (thumb_cid, _size) = tree.put(b"thumb").await.unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("cover.jpeg", &thumb_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();

    let resolved = resolve_thumbnail_path(&state, &tree, &root_cid, "thumbnail")
        .await
        .unwrap();
    assert_eq!(resolved.as_deref(), Some("cover.jpeg"));
}

#[tokio::test]
async fn resolve_thumbnail_path_falls_back_to_subdir() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()));
    let state = test_app_state(store.clone(), Vec::new());

    let (thumb_cid, _size) = tree.put(b"thumb").await.unwrap();
    let subdir_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("thumbnail.png", &thumb_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();

    let (meta_cid, _size) = tree.put(b"{}").await.unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("clip", &subdir_cid).with_link_type(LinkType::Dir),
            DirEntry::from_cid("meta.json", &meta_cid).with_link_type(LinkType::File),
        ])
        .await
        .unwrap();

    let resolved = resolve_thumbnail_path(&state, &tree, &root_cid, "thumbnail")
        .await
        .unwrap();
    assert_eq!(resolved.as_deref(), Some("clip/thumbnail.png"));
}

#[tokio::test]
async fn resolve_thumbnail_path_fetches_missing_subdir_from_upstream() {
    let source_dir = TempDir::new().unwrap();
    let source_store = Arc::new(HashtreeStore::new(source_dir.path().join("source-db")).unwrap());
    let source_tree = HashTree::new(HashTreeConfig::new(source_store.store_arc()).public());

    let (thumb_cid, _size) = source_tree.put(b"thumb").await.unwrap();
    let subdir_cid = source_tree
        .put_directory(vec![
            DirEntry::from_cid("thumbnail.jpg", &thumb_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();
    let root_cid = source_tree
        .put_directory(vec![
            DirEntry::from_cid("clip", &subdir_cid).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();

    let upstream_router = Router::new()
        .route("/:id", get(serve_blob_for_test))
        .with_state(source_store.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_server =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });

    let local_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(local_dir.path().join("local-db")).unwrap());
    let state = test_app_state(
        local_store.clone(),
        vec![format!("http://{}", upstream_addr)],
    );
    let local_tree = HashTree::new(HashTreeConfig::new(local_store.store_arc()));

    let resolved = resolve_thumbnail_path(&state, &local_tree, &root_cid, "thumbnail")
        .await
        .unwrap();
    assert_eq!(resolved.as_deref(), Some("clip/thumbnail.jpg"));

    upstream_server.abort();
}

#[tokio::test]
async fn resolve_directory_target_prefers_root_index() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()));
    let state = test_app_state(store.clone(), Vec::new());

    let (index_cid, _size) = tree.put(b"<html>ok</html>").await.unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("index.html", &index_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();

    let target = resolve_directory_target(&state, &tree, &root_cid, None)
        .await
        .expect("resolve")
        .expect("target");

    match target {
        DirectoryTarget::File { cid, path } => {
            assert_eq!(cid, index_cid);
            assert_eq!(path, "index.html");
        }
        DirectoryTarget::DirectoryListing { .. } => panic!("expected file target"),
    }
}

#[tokio::test]
async fn resolve_directory_target_prefers_subdir_index() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()));
    let state = test_app_state(store.clone(), Vec::new());

    let (index_cid, _size) = tree.put(b"<html>nested</html>").await.unwrap();
    let subdir_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("index.html", &index_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("video", &subdir_cid).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();

    let target = resolve_directory_target(&state, &tree, &root_cid, Some("video".to_string()))
        .await
        .expect("resolve")
        .expect("target");

    match target {
        DirectoryTarget::File { cid, path } => {
            assert_eq!(cid, index_cid);
            assert_eq!(path, "video/index.html");
        }
        DirectoryTarget::DirectoryListing { .. } => panic!("expected file target"),
    }
}

#[tokio::test]
async fn resolve_directory_target_lists_directory_without_index() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()));
    let state = test_app_state(store.clone(), Vec::new());

    let (file_cid, _size) = tree.put(b"asset").await.unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("asset.txt", &file_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();

    let target = resolve_directory_target(&state, &tree, &root_cid, None)
        .await
        .expect("resolve")
        .expect("target");

    match target {
        DirectoryTarget::DirectoryListing { cid } => assert_eq!(cid, root_cid),
        DirectoryTarget::File { .. } => panic!("expected directory listing"),
    }
}

#[test]
fn content_type_for_path_uses_extension() {
    assert_eq!(content_type_for_path(Some("dir/video.mp4")), "video/mp4");
    assert_eq!(content_type_for_path(Some("image.jpeg")), "image/jpeg");
    assert_eq!(content_type_for_path(None), "application/octet-stream");
}

#[tokio::test]
async fn htree_nhash_path_rejects_logical_asset_serving() {
    let source_dir = TempDir::new().unwrap();
    let source_store = Arc::new(HashtreeStore::new(source_dir.path().join("source-db")).unwrap());

    let site_dir = source_dir.path().join("site");
    let assets_dir = site_dir.join("assets");
    std::fs::create_dir_all(&assets_dir).unwrap();

    let index_html = r#"
<!doctype html>
<html>
  <head><script type="module" src="./assets/main.js"></script></head>
  <body>ok</body>
</html>
"#;
    let main_js = "export const big = '".to_string() + &"x".repeat(2_500_000) + "';\n";

    std::fs::write(site_dir.join("index.html"), index_html).unwrap();
    std::fs::write(assets_dir.join("main.js"), &main_js).unwrap();

    let root_hash = source_store
        .upload_dir_with_options(&site_dir, true)
        .expect("upload site");
    let root_hash_bytes = from_hex(&root_hash).expect("hex root hash");
    let nhash = hashtree_core::nhash_encode(&root_hash_bytes).expect("encode nhash");
    let route_nhash = nhash.strip_prefix("nhash1").expect("nhash prefix");

    let upstream_router = Router::new()
        .route("/:id", get(serve_blob_for_test))
        .with_state(source_store.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let _server = tokio::spawn(async move {
        axum::serve(listener, upstream_router).await.unwrap();
    });

    let target_dir = TempDir::new().unwrap();
    let target_store = Arc::new(HashtreeStore::new(target_dir.path().join("target-db")).unwrap());
    let state = test_app_state(target_store, vec![format!("http://{}", upstream_addr)]);

    let response = htree_nhash_path(
        State(state),
        Path((route_nhash.to_string(), "assets/main.js".to_string())),
        Query(HashMap::new()),
        axum::http::Method::GET,
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), b"Logical file paths are client-side");
}

#[tokio::test]
async fn htree_nhash_path_rejects_thumbnail_alias_serving() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());

    let thumb_bytes = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46];
    let (thumb_cid, _) = tree.put(&thumb_bytes).await.unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("thumbnail.jpg", &thumb_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();

    let nhash = hashtree_core::nhash_encode(&root_cid.hash).expect("encode nhash");
    let route_nhash = nhash.strip_prefix("nhash1").expect("nhash prefix");

    let response = htree_nhash_path(
        State(test_app_state(store, Vec::new())),
        Path((route_nhash.to_string(), "thumbnail".to_string())),
        Query(HashMap::new()),
        axum::http::Method::GET,
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), b"Logical file paths are client-side");
}

#[tokio::test]
async fn htree_nhash_serves_raw_root_blob_not_logical_index() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());

    let (index_cid, _) = tree
        .put(b"<!doctype html><title>raw please</title>")
        .await
        .unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("index.html", &index_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();
    let raw_root = store
        .get_blob(&root_cid.hash)
        .unwrap()
        .expect("directory root blob exists");
    let nhash = hashtree_core::nhash_encode(&root_cid.hash).expect("encode nhash");
    let route_nhash = nhash.strip_prefix("nhash1").expect("nhash prefix");

    let response = htree_nhash(
        State(test_app_state(store, Vec::new())),
        Path(route_nhash.to_string()),
        Query(HashMap::new()),
        axum::http::Method::GET,
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), raw_root.as_slice());
    assert_ne!(body.as_ref(), b"<!doctype html><title>raw please</title>");
}

#[tokio::test]
async fn htree_nhash_rejects_embedded_decryption_key() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let hash = [0x42; 32];
    let key = [0x99; 32];
    let nhash = hashtree_core::nhash_encode_full(&hashtree_core::NHashData {
        hash,
        decrypt_key: Some(key.into()),
    })
    .expect("encode keyed nhash");
    let route_nhash = nhash.strip_prefix("nhash1").expect("nhash prefix");

    let response = htree_nhash(
        State(test_app_state(store, Vec::new())),
        Path(route_nhash.to_string()),
        Query(HashMap::new()),
        axum::http::Method::GET,
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn htree_nhash_rejects_query_decryption_key() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let payload = b"actual-secret-payload";
    let hash_hex = store.put_blob(payload).unwrap();
    let hash = from_hex(&hash_hex).unwrap();
    let nhash = hashtree_core::nhash_encode(&hash).expect("encode nhash");
    let route_nhash = nhash.strip_prefix("nhash1").expect("nhash prefix");

    let response = htree_nhash(
        State(test_app_state(store, Vec::new())),
        Path(route_nhash.to_string()),
        Query(HashMap::from([("k".to_string(), "aa".repeat(32))])),
        axum::http::Method::GET,
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(!body.windows(payload.len()).any(|window| window == payload));
}

#[test]
fn parse_byte_range_supports_suffix_requests() {
    match parse_byte_range("bytes=-500", 1000) {
        Some(ParsedByteRange::Satisfiable {
            start,
            end_inclusive,
        }) => {
            assert_eq!(start, 500);
            assert_eq!(end_inclusive, 999);
        }
        _ => panic!("expected satisfiable suffix range"),
    }
}

#[test]
fn parse_byte_range_clamps_large_suffix_requests() {
    match parse_byte_range("bytes=-5000", 1000) {
        Some(ParsedByteRange::Satisfiable {
            start,
            end_inclusive,
        }) => {
            assert_eq!(start, 0);
            assert_eq!(end_inclusive, 999);
        }
        _ => panic!("expected satisfiable suffix range"),
    }
}

#[tokio::test]
async fn serve_cid_with_range_honors_suffix_ranges() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let data = b"0123456789";
    let (cid, _) = tree.put(data).await.unwrap();

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(header::RANGE, header::HeaderValue::from_static("bytes=-4"));

    let response = serve_cid_with_range(
        &state,
        CidRangeRequest {
            cid: &cid,
            headers,
            filename_hint: Some("clip.mp4"),
            options: TreeServeOptions {
                is_immutable: false,
                is_localhost: false,
                allow_decryption_keys: false,
                head_only: false,
            },
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some("bytes 6-9/10")
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), b"6789");
}

#[tokio::test]
async fn serve_cid_with_range_streams_large_explicit_ranges() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let data: Vec<u8> = (0..(5 * 1024 * 1024 + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    let (cid, _) = tree.put(&data).await.unwrap();

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        header::RANGE,
        header::HeaderValue::from_str(&format!("bytes=0-{}", data.len() - 1)).unwrap(),
    );

    let response = serve_cid_with_range(
        &state,
        CidRangeRequest {
            cid: &cid,
            headers,
            filename_hint: Some("clip.mp4"),
            options: TreeServeOptions {
                is_immutable: true,
                is_localhost: false,
                allow_decryption_keys: false,
                head_only: false,
            },
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);

    let mut body = response.into_body();
    let first_frame = timeout(Duration::from_secs(1), body.frame())
        .await
        .expect("first body frame should arrive quickly")
        .expect("body should yield a frame")
        .expect("body frame should be ok");
    let first_chunk = first_frame
        .into_data()
        .expect("first frame should contain bytes");
    assert_eq!(first_chunk.len(), CID_RANGE_STREAM_CHUNK_SIZE as usize);
}

#[tokio::test]
async fn serve_cid_with_range_head_returns_metadata_without_body() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let data: Vec<u8> = (0..(5 * 1024 * 1024 + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    let (cid, _) = tree.put(&data).await.unwrap();

    let response = serve_cid_with_range(
        &state,
        CidRangeRequest {
            cid: &cid,
            headers: axum::http::HeaderMap::new(),
            filename_hint: Some("release.tar.gz"),
            options: TreeServeOptions {
                is_immutable: true,
                is_localhost: false,
                allow_decryption_keys: false,
                head_only: true,
            },
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let expected_len = data.len().to_string();
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(expected_len.as_str())
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn serve_cid_with_range_streams_large_full_gets() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let data: Vec<u8> = (0..(5 * 1024 * 1024 + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    let (cid, _) = tree.put(&data).await.unwrap();

    let response = serve_cid_with_range(
        &state,
        CidRangeRequest {
            cid: &cid,
            headers: axum::http::HeaderMap::new(),
            filename_hint: Some("release.tar.gz"),
            options: TreeServeOptions {
                is_immutable: true,
                is_localhost: false,
                allow_decryption_keys: false,
                head_only: false,
            },
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let expected_len = data.len().to_string();
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(expected_len.as_str())
    );

    let mut body = response.into_body();
    let first_frame = timeout(Duration::from_secs(1), body.frame())
        .await
        .expect("first body frame should arrive quickly")
        .expect("body should yield a frame")
        .expect("body frame should be ok");
    let first_chunk = first_frame
        .into_data()
        .expect("first frame should contain bytes");
    assert!(!first_chunk.is_empty());
    assert!(
        first_chunk.len() < data.len(),
        "full GET should stream chunks instead of one huge frame"
    );
    assert_eq!(first_chunk.as_ref(), &data[..first_chunk.len()]);
}

#[tokio::test]
async fn serve_cid_with_range_streams_keyed_full_gets() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()));
    let data: Vec<u8> = (0..(5 * 1024 * 1024 + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    let (cid, _) = tree.put(&data).await.unwrap();
    assert!(cid.key.is_some(), "test must cover keyed/encrypted CIDs");

    let response = serve_cid_with_range(
        &state,
        CidRangeRequest {
            cid: &cid,
            headers: axum::http::HeaderMap::new(),
            filename_hint: Some("release.tar.gz"),
            options: TreeServeOptions {
                is_immutable: true,
                is_localhost: false,
                allow_decryption_keys: false,
                head_only: false,
            },
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(!body.windows(data.len()).any(|window| window == data));
}

#[tokio::test]
async fn serve_cid_with_range_rejects_keyed_ranges() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()));
    let data: Vec<u8> = (0..(5 * 1024 * 1024 + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    let (cid, _) = tree.put(&data).await.unwrap();
    assert!(cid.key.is_some(), "test must cover keyed/encrypted CIDs");

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        header::RANGE,
        header::HeaderValue::from_static("bytes=1024-4095"),
    );

    let response = serve_cid_with_range(
        &state,
        CidRangeRequest {
            cid: &cid,
            headers,
            filename_hint: Some("release.tar.gz"),
            options: TreeServeOptions {
                is_immutable: true,
                is_localhost: false,
                allow_decryption_keys: false,
                head_only: false,
            },
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(!body.windows(3072).any(|window| window == &data[1024..4096]));
}

fn copy_blob_between_stores(
    source_store: &Arc<HashtreeStore>,
    target_store: &Arc<HashtreeStore>,
    hash: &[u8; 32],
) {
    let data = source_store
        .get_blob(hash)
        .unwrap()
        .unwrap_or_else(|| panic!("missing blob {}", to_hex(hash)));
    target_store.put_blob(&data).unwrap();
}

#[tokio::test]
async fn htree_npub_path_range_fetches_missing_nested_file_from_upstream() {
    let source_dir = TempDir::new().unwrap();
    let source_store = Arc::new(HashtreeStore::new(source_dir.path().join("source-db")).unwrap());
    let source_tree = HashTree::new(HashTreeConfig::new(source_store.store_arc()).public());

    let video_data: Vec<u8> = (0..(3 * 1024 * 1024 + 137))
        .map(|i| (i % 251) as u8)
        .collect();
    let (video_cid, _) = source_tree.put(&video_data).await.unwrap();
    let child_dir_cid = source_tree
        .put_directory(vec![
            DirEntry::from_cid("video.mp4", &video_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();
    let root_cid = source_tree
        .put_directory(vec![DirEntry::from_cid(
            "video_1767136282070",
            &child_dir_cid,
        )
        .with_link_type(LinkType::Dir)])
        .await
        .unwrap();

    let upstream_router = Router::new()
        .route("/:id", get(serve_blob_for_test))
        .with_state(source_store.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_server =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });

    let local_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(local_dir.path().join("local-db")).unwrap());

    // Simulate a warm playlist lookup: directory nodes are local, the media file is not.
    copy_blob_between_stores(&source_store, &local_store, &root_cid.hash);
    copy_blob_between_stores(&source_store, &local_store, &child_dir_cid.hash);

    let keys = Keys::generate();
    let mut state = test_app_state(
        local_store.clone(),
        vec![format!("http://{}", upstream_addr)],
    );
    let npub = allow_plaintext_read_author(&mut state, &keys);
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, "videos/Music", None),
        root_cid.clone(),
        "cache",
        None,
    );

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        header::RANGE,
        header::HeaderValue::from_static("bytes=0-1023"),
    );

    let response = htree_npub_impl(
        &state,
        MutableTreeRequest {
            npub,
            treename: "videos/Music".to_string(),
            path: Some("video_1767136282070/video.mp4".to_string()),
            params: HashMap::new(),
            headers,
            is_localhost: true,
            head_only: false,
        },
    )
    .await;

    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), &video_data[..1024]);

    upstream_server.abort();
}

#[tokio::test]
async fn htree_npub_path_range_fetches_missing_nested_file_chunks_from_upstream() {
    let source_dir = TempDir::new().unwrap();
    let source_store = Arc::new(HashtreeStore::new(source_dir.path().join("source-db")).unwrap());
    let source_tree = HashTree::new(HashTreeConfig::new(source_store.store_arc()).public());

    let video_data: Vec<u8> = (0..(5 * 1024 * 1024 + 17))
        .map(|i| 255 - (i % 251) as u8)
        .collect();
    let (video_cid, _) = source_tree.put(&video_data).await.unwrap();
    let child_dir_cid = source_tree
        .put_directory(vec![
            DirEntry::from_cid("video.mp4", &video_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();
    let root_cid = source_tree
        .put_directory(vec![DirEntry::from_cid(
            "video_1767136255334",
            &child_dir_cid,
        )
        .with_link_type(LinkType::Dir)])
        .await
        .unwrap();

    let upstream_router = Router::new()
        .route("/:id", get(serve_blob_for_test))
        .with_state(source_store.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_server =
        tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });

    let local_dir = TempDir::new().unwrap();
    let local_store = Arc::new(HashtreeStore::new(local_dir.path().join("local-db")).unwrap());

    // Simulate a warmer cache: the file tree is local, but its chunks are not.
    copy_blob_between_stores(&source_store, &local_store, &root_cid.hash);
    copy_blob_between_stores(&source_store, &local_store, &child_dir_cid.hash);
    copy_blob_between_stores(&source_store, &local_store, &video_cid.hash);

    let keys = Keys::generate();
    let mut state = test_app_state(
        local_store.clone(),
        vec![format!("http://{}", upstream_addr)],
    );
    let npub = allow_plaintext_read_author(&mut state, &keys);
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, "videos/Music", None),
        root_cid.clone(),
        "cache",
        None,
    );

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        header::RANGE,
        header::HeaderValue::from_static("bytes=0-1023"),
    );

    let response = htree_npub_impl(
        &state,
        MutableTreeRequest {
            npub,
            treename: "videos/Music".to_string(),
            path: Some("video_1767136255334/video.mp4".to_string()),
            params: HashMap::new(),
            headers,
            is_localhost: true,
            head_only: false,
        },
    )
    .await;

    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), &video_data[..1024]);

    upstream_server.abort();
}

#[tokio::test]
async fn htree_npub_path_uses_original_uri_for_encoded_tree_names() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());

    let asset_bytes = b"nostr-vpn-macos-zip".to_vec();
    let (asset_cid, _) = tree.put(&asset_bytes).await.unwrap();
    let assets_dir = tree
        .put_directory(vec![DirEntry::from_cid(
            "nostr-vpn-v0.3.0-macos-arm64.zip",
            &asset_cid,
        )
        .with_link_type(LinkType::File)])
        .await
        .unwrap();
    let version_dir = tree
        .put_directory(vec![
            DirEntry::from_cid("assets", &assets_dir).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("v0.3.0", &version_dir).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();

    let keys = Keys::generate();
    let mut state = test_app_state(store, Vec::new());
    state.public_plaintext_reads = false;
    let npub = allow_plaintext_read_author(&mut state, &keys);
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, "releases/nostr-vpn", None),
        root_cid.clone(),
        "cache",
        None,
    );

    let response = htree_npub_path(
        State(state),
        OriginalUri(
            format!(
                "/htree/{npub}/releases%2Fnostr-vpn/v0.3.0/assets/nostr-vpn-v0.3.0-macos-arm64.zip"
            )
            .parse()
            .unwrap(),
        ),
        Path((
            npub.strip_prefix("npub1").unwrap_or(&npub).to_string(),
            "releases%2Fnostr-vpn".to_string(),
            "v0.3.0/assets/nostr-vpn-v0.3.0-macos-arm64.zip".to_string(),
        )),
        Query(HashMap::new()),
        axum::http::Method::GET,
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), asset_bytes.as_slice());
}

#[tokio::test]
async fn bare_npub_route_serves_encoded_tree_name_suffix_paths() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());

    let install_bytes = b"#!/bin/sh\necho install\n".to_vec();
    let (install_cid, _) = tree.put(&install_bytes).await.unwrap();
    let latest_dir = tree
        .put_directory(vec![
            DirEntry::from_cid("install.sh", &install_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("latest", &latest_dir).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();

    let keys = Keys::generate();
    let mut state = test_app_state(store, Vec::new());
    state.public_plaintext_reads = false;
    let npub = allow_plaintext_read_author(&mut state, &keys);
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, "releases/hashtree", None),
        root_cid,
        "cache",
        None,
    );

    let app = Router::new()
        .route("/npub1:rest", get(serve_npub))
        .route("/npub1:rest/*path", get(serve_npub))
        .with_state(state);

    let mut request = axum::http::Request::builder()
        .uri(format!("/{npub}/releases%2Fhashtree/latest/install.sh"))
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            43123,
        ))));

    let response = app.oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), install_bytes.as_slice());
}

#[tokio::test]
async fn bare_npub_route_serves_encrypted_cached_release_tree_for_allowed_author() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()));

    let install_bytes = b"#!/bin/sh\necho encrypted install\n".to_vec();
    let (install_cid, _) = tree.put(&install_bytes).await.unwrap();
    assert!(
        install_cid.key.is_some(),
        "test must cover encrypted file CIDs"
    );
    let latest_dir = tree
        .put_directory(vec![
            DirEntry::from_cid("install.sh", &install_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();
    assert!(
        latest_dir.key.is_some(),
        "test must cover encrypted directory CIDs"
    );
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("latest", &latest_dir).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();
    assert!(
        root_cid.key.is_some(),
        "test must cover encrypted root CIDs"
    );

    let keys = Keys::generate();
    let mut state = test_app_state(store, Vec::new());
    state.public_plaintext_reads = false;
    let npub = allow_plaintext_read_author(&mut state, &keys);
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, "releases/hashtree", None),
        root_cid,
        "cache",
        None,
    );

    let app = Router::new()
        .route("/npub1:rest", get(serve_npub))
        .route("/npub1:rest/*path", get(serve_npub))
        .with_state(state);

    let mut request = axum::http::Request::builder()
        .uri(format!("/{npub}/releases%2Fhashtree/latest/install.sh"))
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            43123,
        ))));

    let response = app.oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), install_bytes.as_slice());
}

#[tokio::test]
async fn htree_npub_rejects_unapproved_plaintext_reads_when_public_reads_disabled() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());

    let secret_bytes = b"private-ish plaintext".to_vec();
    let (secret_cid, _) = tree.put(&secret_bytes).await.unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("secret.txt", &secret_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();

    let keys = Keys::generate();
    let npub = keys.public_key().to_bech32().unwrap();
    let mut state = test_app_state(store, Vec::new());
    state.public_plaintext_reads = false;
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, "shared", None),
        root_cid,
        "cache",
        None,
    );

    let response = htree_npub_impl(
        &state,
        MutableTreeRequest {
            npub,
            treename: "shared".to_string(),
            path: Some("secret.txt".to_string()),
            params: HashMap::new(),
            headers: axum::http::HeaderMap::new(),
            is_localhost: true,
            head_only: false,
        },
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(!body
        .windows(secret_bytes.len())
        .any(|window| window == secret_bytes));
}

#[tokio::test]
async fn htree_npub_rejects_query_decryption_key_even_when_author_allowed() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());

    let secret_bytes = b"allowed plaintext should still not accept k".to_vec();
    let (secret_cid, _) = tree.put(&secret_bytes).await.unwrap();
    let root_cid = tree
        .put_directory(vec![
            DirEntry::from_cid("secret.txt", &secret_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();

    let keys = Keys::generate();
    let mut state = test_app_state(store, Vec::new());
    state.public_plaintext_reads = false;
    let npub = allow_plaintext_read_author(&mut state, &keys);
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, "shared", None),
        root_cid,
        "cache",
        None,
    );

    let response = htree_npub_impl(
        &state,
        MutableTreeRequest {
            npub,
            treename: "shared".to_string(),
            path: Some("secret.txt".to_string()),
            params: HashMap::from([("k".to_string(), "aa".repeat(32))]),
            headers: axum::http::HeaderMap::new(),
            is_localhost: true,
            head_only: false,
        },
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(!body
        .windows(secret_bytes.len())
        .any(|window| window == secret_bytes));
}

#[tokio::test]
async fn resolve_and_serve_rejects_unapproved_plaintext_reads_when_public_reads_disabled() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());

    let secret_bytes = b"cached plaintext via n route".to_vec();
    let (secret_cid, _) = tree.put(&secret_bytes).await.unwrap();

    let keys = Keys::generate();
    let npub = keys.public_key().to_bech32().unwrap();
    let mut state = test_app_state(store, Vec::new());
    state.public_plaintext_reads = false;
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, "shared", None),
        secret_cid,
        "cache",
        None,
    );

    let response = resolve_and_serve(
        State(state),
        OriginalUri(format!("/n/{npub}/shared").parse().unwrap()),
        Path((npub, "shared".to_string())),
        Query(HashMap::new()),
        axum::http::HeaderMap::new(),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(!body
        .windows(secret_bytes.len())
        .any(|window| window == secret_bytes));
}

#[tokio::test]
async fn resolve_and_serve_rejects_query_decryption_key_even_when_author_allowed() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());

    let secret_bytes = b"n route allowed plaintext should not accept k".to_vec();
    let (secret_cid, _) = tree.put(&secret_bytes).await.unwrap();

    let keys = Keys::generate();
    let mut state = test_app_state(store, Vec::new());
    state.public_plaintext_reads = false;
    let npub = allow_plaintext_read_author(&mut state, &keys);
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, "shared", None),
        secret_cid,
        "cache",
        None,
    );

    let response = resolve_and_serve(
        State(state),
        OriginalUri(
            format!("/n/{npub}/shared?k={}", "aa".repeat(32))
                .parse()
                .unwrap(),
        ),
        Path((npub, "shared".to_string())),
        Query(HashMap::from([("k".to_string(), "aa".repeat(32))])),
        axum::http::HeaderMap::new(),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(!body
        .windows(secret_bytes.len())
        .any(|window| window == secret_bytes));
}

#[tokio::test]
async fn serve_content_internal_honors_suffix_ranges() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let data = b"abcdefghij";
    let (cid, _) = tree.put(data).await.unwrap();

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(header::RANGE, header::HeaderValue::from_static("bytes=-3"));

    let response = serve_content_internal(&state, &cid.hash, headers, true, false).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some("bytes 7-9/10")
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), b"hij");
}

#[tokio::test]
async fn serve_content_or_blob_honors_raw_blob_ranges() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let data = b"raw-blob-range";
    let hash_hex = store.put_blob(data).unwrap();

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(header::RANGE, header::HeaderValue::from_static("bytes=4-7"));

    let response = serve_content_or_blob(
        State(state),
        Path(format!("{hash_hex}.bin")),
        Query(HashMap::new()),
        axum::http::Method::GET,
        headers,
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some("bytes 4-7/14")
    );
    assert_eq!(
        response
            .headers()
            .get(header::ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), b"blob");
}

#[tokio::test]
async fn serve_content_or_blob_does_not_assemble_file_roots() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let data: Vec<u8> = (0..(5 * 1024 * 1024 + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    let (cid, _) = tree.put(&data).await.unwrap();
    let raw_root = store
        .get_blob(&cid.hash)
        .unwrap()
        .expect("file root blob exists");
    assert_ne!(raw_root, data, "test must use a chunked logical file root");

    let response = serve_content_or_blob(
        State(state),
        Path(to_hex(&cid.hash)),
        Query(HashMap::new()),
        axum::http::Method::GET,
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), raw_root.as_slice());
    assert_ne!(body.as_ref(), data.as_slice());
}

#[tokio::test]
async fn serve_content_or_blob_redirects_extensionless_cdn_hash_to_bin() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let hash_hex = store.put_blob(b"cdn-cacheable-blob").unwrap();

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "x-forwarded-host",
        header::HeaderValue::from_static("cdn.iris.to"),
    );

    let response = serve_content_or_blob(
        State(state),
        Path(hash_hex.clone()),
        Query(HashMap::new()),
        axum::http::Method::GET,
        headers,
        axum::extract::ConnectInfo(SocketAddr::from(([203, 0, 113, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some(format!("/{hash_hex}.bin").as_str())
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some(IMMUTABLE_CACHE_CONTROL)
    );
}

#[tokio::test]
async fn serve_content_or_blob_keeps_extensionless_upload_hash_compatible() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let data = b"upload-blossom-compatible";
    let hash_hex = store.put_blob(data).unwrap();

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "x-forwarded-host",
        header::HeaderValue::from_static("upload.iris.to"),
    );

    let response = serve_content_or_blob(
        State(state),
        Path(hash_hex),
        Query(HashMap::new()),
        axum::http::Method::GET,
        headers,
        axum::extract::ConnectInfo(SocketAddr::from(([203, 0, 113, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), data);
}

#[tokio::test]
async fn hot_blob_cache_serves_repeated_raw_blob_reads() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let data = b"hot-cache-blob";
    let hash_hex = store.put_blob(data).unwrap();
    let hash = from_hex(&hash_hex).unwrap();

    assert_eq!(
        get_blob_size_without_blocking_runtime(&state, hash)
            .await
            .unwrap(),
        Some(data.len() as u64)
    );
    assert_eq!(
        get_blob_without_blocking_runtime(&state, hash)
            .await
            .unwrap()
            .as_deref(),
        Some(data.as_slice())
    );

    assert!(store.router().delete_sync(&hash).unwrap());

    assert_eq!(
        get_blob_size_without_blocking_runtime(&state, hash)
            .await
            .unwrap(),
        Some(data.len() as u64)
    );
    assert_eq!(
        get_blob_without_blocking_runtime(&state, hash)
            .await
            .unwrap()
            .as_deref(),
        Some(data.as_slice())
    );
}

#[tokio::test]
async fn raw_blob_miss_allows_short_edge_negative_cache() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let corrupt_remote = Arc::new(MemoryStore::new());
    corrupt_remote
        .put([0; 32], b"must not be fetched for a sentinel hash".to_vec())
        .await
        .unwrap();
    let resolver = blob_resolver_with_source(store.store_arc(), corrupt_remote).await;
    let mut state = test_app_state(store, Vec::new());
    state.fips_blob_resolver = Some(resolver);
    let missing_hash = "0000000000000000000000000000000000000000000000000000000000000000";

    let response = serve_content_or_blob(
        State(state),
        Path(format!("{missing_hash}.bin")),
        Query(HashMap::new()),
        axum::http::Method::GET,
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some(IMMUTABLE_NOT_FOUND_CACHE_CONTROL)
    );
}

#[tokio::test]
async fn generic_not_found_stays_uncacheable() {
    let response = not_found_response("missing");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some(NOT_FOUND_CACHE_CONTROL)
    );
}

#[tokio::test]
async fn cache_tree_root_seeds_mutable_root_cache() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let state = test_app_state(store, Vec::new());

    let response = cache_tree_root(
        State(state.clone()),
        Json(CacheTreeRootRequest {
            npub: "npub1example".to_string(),
            tree_name: "video".to_string(),
            hash: "988db3f24dc222715f1c1e1fa5876690d3147122243d72d85fd44283867cd61a".to_string(),
            key: None,
            visibility: Some("public".to_string()),
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let cached = get_cached_tree_root(&state, "npub1example/video").expect("cached cid");
    assert_eq!(
        to_hex(&cached.cid.hash),
        "988db3f24dc222715f1c1e1fa5876690d3147122243d72d85fd44283867cd61a"
    );
    assert!(cached.cid.key.is_none());
}

#[tokio::test]
async fn resolve_root_offline_accepts_npub_owner_for_local_relay_events() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let keys = Keys::generate();
    let relay = test_nostr_relay(&temp_dir, keys.public_key().to_hex()).await;
    let state = AppState {
        nostr_relay: Some(relay.clone()),
        ..test_app_state(store, Vec::new())
    };
    let hash_hex = "ab".repeat(32);
    let tree_name = "offline-tree";
    let event = event_builder!(
        Kind::Custom(30078),
        "",
        [
            Tag::identifier(tree_name.to_string()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec!["hashtree".to_string()],
            ),
            Tag::custom(TagKind::Custom("hash".into()), vec![hash_hex.clone()]),
        ],
    )
    .sign_with_keys(&keys)
    .unwrap();
    relay.ingest_trusted_event(event.clone()).await.unwrap();

    let resolved = resolve_root_offline(
        &state,
        &keys.public_key().to_bech32().unwrap(),
        tree_name,
        None,
    )
    .await
    .expect("offline root should resolve from local relay with npub");

    assert_eq!(resolved.source, "local-relay");
    assert_eq!(to_hex(&resolved.cid.hash), hash_hex);
    assert_eq!(
        resolved
            .root_event
            .as_ref()
            .map(|root| root.event_id.as_str()),
        Some(event.id.to_hex().as_str())
    );
}

#[tokio::test]
async fn resolve_root_offline_falls_back_to_nip5a_named_site_manifests() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let keys = Keys::generate();
    let relay = test_nostr_relay(&temp_dir, keys.public_key().to_hex()).await;
    let state = AppState {
        nostr_relay: Some(relay.clone()),
        ..test_app_state(store.clone(), Vec::new())
    };
    let npub = keys.public_key().to_bech32().unwrap();

    // 1. Hashtree-rooted NIP-5A named site (kind 35128 + ["x", "<root>", "hashtree"])
    let root_hex = "16121fa792b3afc72ec8bfc1dc85060518b6adba1429973ecc12891165cbe67e";
    let tree_event = event_builder!(
        Kind::Custom(35128),
        "",
        [
            Tag::identifier("docs".to_string()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::X)),
                vec![root_hex.to_string(), "hashtree".to_string()],
            ),
        ],
    )
    .sign_with_keys(&keys)
    .unwrap();
    relay
        .ingest_trusted_event(tree_event.clone())
        .await
        .unwrap();

    let resolved_tree = resolve_root_offline(&state, &npub, "docs", None)
        .await
        .expect("NIP-5A hashtree-rooted named site should resolve");
    assert_eq!(to_hex(&resolved_tree.cid.hash), root_hex);
    assert!(resolved_tree.cid.key.is_none());

    // 2. Flat-path NIP-5A named site (kind 35128 + ["path", "/index.html", "<hash>"])
    let index_hex = "186ea5fd14e88fd1ac49351759e7ab906fa94892002b60bf7f5a428f28ca1c99";
    let flat_event = event_builder!(
        Kind::Custom(35128),
        "",
        [
            Tag::identifier("blog".to_string()),
            Tag::custom(
                TagKind::Custom("path".into()),
                vec!["/index.html".to_string(), index_hex.to_string()],
            ),
        ],
    )
    .sign_with_keys(&keys)
    .unwrap();
    relay.ingest_trusted_event(flat_event).await.unwrap();

    let resolved_flat = resolve_root_offline(&state, &npub, "blog", None)
        .await
        .expect("NIP-5A flat-path named site should synthesize a traversable hashtree");
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let index = tree
        .resolve_path(&resolved_flat.cid, "index.html")
        .await
        .unwrap()
        .expect("synthesized tree should resolve /index.html");
    assert_eq!(to_hex(&index.hash), index_hex);
}

#[tokio::test]
async fn nostr_profile_queries_upstream_relays_after_local_miss() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let keys = Keys::generate();
    let relay = test_nostr_relay(&temp_dir, keys.public_key().to_hex()).await;
    let event = event_builder!(
        Kind::Metadata,
        serde_json::json!({
            "display_name": "Sirius Business",
            "picture": "https://example.com/avatar.png",
        })
        .to_string(),
        [],
    )
    .custom_created_at(Timestamp::from_secs(42))
    .sign_with_keys(&keys)
    .unwrap();
    let upstream_url = spawn_mock_upstream_relay(vec![event.clone()], true).await;
    let mut state = test_app_state(store, Vec::new());
    state.nostr_relay = Some(relay.clone());
    state.nostr_provider = Some(Arc::new(
        nostr_pubsub_relay::RelayEventBus::new([upstream_url.clone()], Duration::from_secs(2))
            .await
            .unwrap(),
    ));
    state.nostr_relay_urls = Arc::new(vec![upstream_url]);

    let response = nostr_profile(AxumState(state), AxumPath(keys.public_key().to_hex()))
        .await
        .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        payload["profile"]["display_name"].as_str(),
        Some("Sirius Business")
    );
    assert_eq!(payload["created_at"].as_u64(), Some(42));

    let cached = relay
        .query_events(
            &nostr::Filter::new()
                .author(keys.public_key())
                .kind(Kind::Metadata)
                .limit(10),
            10,
        )
        .await;
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].id, event.id);
}

#[test]
fn resolver_config_prefers_state_relay_urls() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let mut state = test_app_state(store, Vec::new());
    state.nostr_relay_urls = Arc::new(vec![
        "wss://temp.iris.to".to_string(),
        "wss://upload.iris.to/nostr".to_string(),
    ]);

    let config = resolver_config(&state);

    assert_eq!(config.relays, *state.nostr_relay_urls);
    assert_eq!(config.resolve_timeout, HTTP_RESOLVER_TIMEOUT);
}

#[tokio::test]
async fn public_root_read_relay_only_queries_configured_names_and_preserves_newer_heads() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(dir.path().join("db")).unwrap());
    let keys = Keys::generate();
    let npub = keys.public_key().to_bech32().unwrap();
    let signed = |name: &str, hash: &str, ts: u64| {
        hashtree_resolver::nostr::NostrRootResolver::root_event_builder(
            name,
            &Cid::parse(hash).unwrap(),
            None,
        )
        .custom_created_at(Timestamp::from_secs(ts))
        .sign_with_keys(&keys)
        .unwrap()
    };
    let old = signed("guide", &"aa".repeat(32), 10);
    let newer = signed("guide", &"bb".repeat(32), 20);
    let unrelated = signed("private", &"cc".repeat(32), 30);
    let endpoint = spawn_mock_upstream_relay(vec![old.clone(), unrelated], false).await;
    let mut state = test_app_state(store, Vec::new());
    state.public_root_read_relays = crate::server::root_read_relays::RootReadRelays::new(
        &[(format!("{npub}/guide"), endpoint)].into_iter().collect(),
    );
    let author = keys.public_key().to_hex();
    let guide = crate::root_events::build_root_filter(&author, "guide").unwrap();
    let private = crate::root_events::build_root_filter(&author, "private").unwrap();
    state.nostr_event_transport = Some(crate::config::NostrEventTransport::Relay);
    assert!(state
        .public_root_read_relays
        .query(&state, "guide", &guide)
        .await
        .is_none());
    Arc::make_mut(&mut state.nostr_relay_urls).push("ws://127.0.0.1:1".into());
    state.nostr_event_transport = Some(crate::config::NostrEventTransport::FipsLocalOnly);
    assert!(state
        .public_root_read_relays
        .query(&state, "guide", &guide)
        .await
        .is_none());
    state.nostr_event_transport = Some(crate::config::NostrEventTransport::Relay);
    assert!(state
        .public_root_read_relays
        .query(&state, "private", &private)
        .await
        .is_none());
    let other = Keys::generate().public_key().to_hex();
    let other_filter = crate::root_events::build_root_filter(&other, "guide").unwrap();
    assert!(state
        .public_root_read_relays
        .query(&state, "guide", &other_filter)
        .await
        .is_none());

    let first = resolve_root_from_nostr_relays(&state, &npub, "guide")
        .await
        .unwrap();
    assert_eq!(first.root_event.event_id, old.id.to_hex());
    assert_eq!(first.source, "root-read-relay");
    // A simultaneous refresh may already have cached a newer signed root.
    let newer_root =
        crate::root_events::root_event_from_peer(&newer, "root-read-relay", "guide").unwrap();
    let key = tree_root_cache_key(&npub, "guide", None);
    put_cached_tree_root(
        &state,
        key,
        peer_root_to_cid(&newer_root).unwrap(),
        "root-read-relay",
        Some(newer_root),
    );
    let refreshed = resolve_root_without_cache(&state, &npub, "guide", None)
        .await
        .unwrap();
    assert_eq!(refreshed.root_event.unwrap().event_id, newer.id.to_hex());

    let relay = test_nostr_relay(&dir, author.clone()).await;
    relay
        .ingest_trusted_event_silent(newer.clone())
        .await
        .unwrap();
    state.nostr_relay = Some(relay);
    let latest = resolve_root_from_nostr_relays(&state, &author, "guide")
        .await
        .unwrap();
    assert_eq!(latest.root_event.event_id, newer.id.to_hex());
}

#[tokio::test]
async fn resolve_refresh_filters_relay_results_before_root_selection_and_limit() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let keys = Keys::generate();
    let requested_hash = "ab".repeat(32);
    let root = |name: &str, hash: String, created_at: u64| {
        event_builder!(
            Kind::Custom(30064),
            "",
            [
                Tag::identifier(name.to_string()),
                Tag::custom(
                    TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                    vec!["hashtree".to_string()],
                ),
                Tag::custom(TagKind::Custom("hash".into()), vec![hash]),
            ],
        )
        .custom_created_at(Timestamp::from_secs(created_at))
        .sign_with_keys(&keys)
        .unwrap()
    };
    let requested = root("sites", requested_hash.clone(), 100);
    let unrelated = root("drive", "cd".repeat(32), 200);
    // Model an upstream relay returning valid signatures outside its REQ filter.
    let upstream_url = spawn_mock_upstream_relay(vec![requested.clone(), unrelated], false).await;
    let provider = Arc::new(
        nostr_pubsub_relay::RelayEventBus::new([upstream_url.clone()], Duration::from_secs(2))
            .await
            .unwrap(),
    );
    let mut state = test_app_state(store, Vec::new());
    state.nostr_provider = Some(provider.clone());
    state.nostr_relay_urls = Arc::new(vec![upstream_url]);
    let npub = keys.public_key().to_bech32().unwrap();
    let response = timeout(
        Duration::from_secs(5),
        resolve_to_hash(
            State(state),
            OriginalUri(format!("/api/resolve/{npub}/sites").parse().unwrap()),
            Path((npub.clone(), "sites".to_string())),
            Query(HashMap::from([("refresh".to_string(), "1".to_string())])),
        ),
    )
    .await
    .expect("bounded root resolution")
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["hash"], requested_hash);
    assert_eq!(payload["source"], "nostr-relay");

    let filter = crate::root_events::build_root_filter(&npub, "sites").unwrap();
    let report = nostr_pubsub::EventBus::query(
        provider.as_ref(),
        vec![filter],
        nostr_pubsub::QueryOptions { limit: Some(1) },
    )
    .await
    .unwrap();
    assert_eq!(report.events.len(), 1);
    assert_eq!(report.events[0].event.as_event().id, requested.id);
}

#[tokio::test]
async fn resolve_to_hash_refresh_skips_cached_root() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let state = test_app_state(store, Vec::new());
    let hash_hex = "11".repeat(32);
    let cid = Cid::parse(&hash_hex).expect("valid cid");
    put_cached_tree_root(
        &state,
        tree_root_cache_key("npub1example", "video", None),
        cid,
        "cache",
        None,
    );

    let cached = resolve_to_hash(
        State(state.clone()),
        OriginalUri("/api/resolve/npub1example/video".parse().unwrap()),
        Path(("npub1example".to_string(), "video".to_string())),
        Query(HashMap::new()),
    )
    .await
    .into_response();
    let cached_body = to_bytes(cached.into_body(), usize::MAX).await.unwrap();
    let cached_json: serde_json::Value = serde_json::from_slice(&cached_body).unwrap();
    assert_eq!(cached_json["hash"], hash_hex);
    assert_eq!(cached_json["source"], "cache");

    let refresh = resolve_to_hash(
        State(state),
        OriginalUri("/api/resolve/npub1example/video".parse().unwrap()),
        Path(("npub1example".to_string(), "video".to_string())),
        Query(HashMap::from([("refresh".to_string(), "1".to_string())])),
    )
    .await
    .into_response();
    let refresh_body = to_bytes(refresh.into_body(), usize::MAX).await.unwrap();
    let refresh_json: serde_json::Value = serde_json::from_slice(&refresh_body).unwrap();
    assert!(refresh_json.get("error").is_some());
    assert_eq!(refresh_json["key"], "npub1example/video");
}

#[tokio::test]
async fn resolve_to_hash_refresh_uses_local_relay_before_relays() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let keys = Keys::generate();
    let relay = test_nostr_relay(&temp_dir, keys.public_key().to_hex()).await;
    let tree_name = "video";
    let cached_hash = "11".repeat(32);
    let refreshed_hash = "22".repeat(32);

    let event = event_builder!(
        Kind::Custom(30078),
        "",
        [
            Tag::identifier(tree_name.to_string()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec!["hashtree".to_string()],
            ),
            Tag::custom(TagKind::Custom("hash".into()), vec![refreshed_hash.clone()]),
        ],
    )
    .sign_with_keys(&keys)
    .unwrap();
    relay.ingest_trusted_event(event.clone()).await.unwrap();

    let state = AppState {
        nostr_relay: Some(relay),
        ..test_app_state(store, Vec::new())
    };
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&keys.public_key().to_bech32().unwrap(), tree_name, None),
        Cid::parse(&cached_hash).expect("valid cached cid"),
        "cache",
        None,
    );

    let refresh = resolve_to_hash(
        State(state),
        OriginalUri(
            format!(
                "/api/resolve/{}/{}",
                keys.public_key().to_bech32().unwrap(),
                tree_name
            )
            .parse()
            .unwrap(),
        ),
        Path((
            keys.public_key().to_bech32().unwrap(),
            tree_name.to_string(),
        )),
        Query(HashMap::from([("refresh".to_string(), "1".to_string())])),
    )
    .await
    .into_response();
    let refresh_body = to_bytes(refresh.into_body(), usize::MAX).await.unwrap();
    let refresh_json: serde_json::Value = serde_json::from_slice(&refresh_body).unwrap();
    assert_eq!(refresh_json["hash"], refreshed_hash);
    assert_eq!(refresh_json["source"], "local-relay");
    assert_eq!(refresh_json["event_id"], event.id.to_hex());
}

#[tokio::test]
async fn mutable_root_request_serves_stale_cached_root_and_refreshes_in_background() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let keys = Keys::generate();
    let relay = test_nostr_relay(&temp_dir, keys.public_key().to_hex()).await;
    let tree_name = "video";
    let cached_hash = "11".repeat(32);
    let refreshed_hash = "22".repeat(32);

    let event = event_builder!(
        Kind::Custom(30078),
        "",
        [
            Tag::identifier(tree_name.to_string()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec!["hashtree".to_string()],
            ),
            Tag::custom(TagKind::Custom("hash".into()), vec![refreshed_hash.clone()]),
        ],
    )
    .sign_with_keys(&keys)
    .unwrap();
    relay.ingest_trusted_event(event.clone()).await.unwrap();

    let state = AppState {
        nostr_relay: Some(relay),
        ..test_app_state(store, Vec::new())
    };
    let npub = keys.public_key().to_bech32().unwrap();
    let cache_key = tree_root_cache_key(&npub, tree_name, None);
    put_cached_tree_root(
        &state,
        cache_key.clone(),
        Cid::parse(&cached_hash).expect("valid cached cid"),
        "cache",
        None,
    );
    state
        .tree_root_cache
        .lock()
        .unwrap()
        .get_mut(&cache_key)
        .unwrap()
        .cached_at = Instant::now() - Duration::from_secs(120);

    let resolved = resolve_root_for_mutable_request(&state, &npub, tree_name, None)
        .await
        .expect("stale root should resolve immediately");

    assert_eq!(to_hex(&resolved.cid.hash), cached_hash);
    assert_eq!(resolved.source, "stale-cache");

    wait_for_cached_tree_root_hash(&state, &cache_key, &refreshed_hash).await;
}

#[tokio::test]
async fn mutable_root_request_keeps_fresh_cached_root_without_refresh() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let keys = Keys::generate();
    let relay = test_nostr_relay(&temp_dir, keys.public_key().to_hex()).await;
    let tree_name = "video";
    let cached_hash = "11".repeat(32);
    let refreshed_hash = "22".repeat(32);

    let event = event_builder!(
        Kind::Custom(30078),
        "",
        [
            Tag::identifier(tree_name.to_string()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec!["hashtree".to_string()],
            ),
            Tag::custom(TagKind::Custom("hash".into()), vec![refreshed_hash]),
        ],
    )
    .sign_with_keys(&keys)
    .unwrap();
    relay.ingest_trusted_event(event).await.unwrap();

    let state = AppState {
        nostr_relay: Some(relay),
        ..test_app_state(store, Vec::new())
    };
    let npub = keys.public_key().to_bech32().unwrap();
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, tree_name, None),
        Cid::parse(&cached_hash).expect("valid cached cid"),
        "cache",
        None,
    );

    let resolved = resolve_root_for_mutable_request(&state, &npub, tree_name, None)
        .await
        .expect("fresh cache should resolve");

    assert_eq!(to_hex(&resolved.cid.hash), cached_hash);
    assert_eq!(resolved.source, "cache");
}

#[tokio::test]
async fn mutable_root_request_serves_stale_cached_root_when_refresh_misses() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let state = test_app_state(store, Vec::new());
    let tree_name = "video";
    let cached_hash = "11".repeat(32);
    let cache_key = tree_root_cache_key("npub1example", tree_name, None);
    put_cached_tree_root(
        &state,
        cache_key.clone(),
        Cid::parse(&cached_hash).expect("valid cached cid"),
        "cache",
        None,
    );
    state
        .tree_root_cache
        .lock()
        .unwrap()
        .get_mut(&cache_key)
        .unwrap()
        .cached_at = Instant::now() - Duration::from_secs(120);

    let resolved = resolve_root_for_mutable_request(&state, "npub1example", tree_name, None)
        .await
        .expect("stale cache should be served when refresh misses");

    assert_eq!(to_hex(&resolved.cid.hash), cached_hash);
    assert_eq!(resolved.source, "stale-cache");
}

#[tokio::test]
async fn htree_npub_path_serves_stale_cached_root_and_refreshes_in_background() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let keys = Keys::generate();
    let relay = test_nostr_relay(&temp_dir, keys.public_key().to_hex()).await;
    let tree_name = "releases/hashtree";

    let (old_release_cid, _) = tree.put(br#"{"version":"old"}"#).await.unwrap();
    let old_latest = tree
        .put_directory(vec![
            DirEntry::from_cid("release.json", &old_release_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();
    let old_root = tree
        .put_directory(vec![
            DirEntry::from_cid("latest", &old_latest).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();

    let new_release = br#"{"version":"new"}"#;
    let (new_release_cid, _) = tree.put(new_release).await.unwrap();
    let new_latest = tree
        .put_directory(vec![
            DirEntry::from_cid("release.json", &new_release_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();
    let new_root = tree
        .put_directory(vec![
            DirEntry::from_cid("latest", &new_latest).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();

    let event = event_builder!(
        Kind::Custom(30078),
        "",
        [
            Tag::identifier(tree_name.to_string()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec!["hashtree".to_string()],
            ),
            Tag::custom(TagKind::Custom("hash".into()), vec![to_hex(&new_root.hash)],),
        ],
    )
    .sign_with_keys(&keys)
    .unwrap();
    relay.ingest_trusted_event(event).await.unwrap();

    let state = AppState {
        nostr_relay: Some(relay),
        ..test_app_state(store, Vec::new())
    };
    let npub = keys.public_key().to_bech32().unwrap();
    let cache_key = tree_root_cache_key(&npub, tree_name, None);
    put_cached_tree_root(&state, cache_key.clone(), old_root, "cache", None);
    state
        .tree_root_cache
        .lock()
        .unwrap()
        .get_mut(&cache_key)
        .unwrap()
        .cached_at = Instant::now() - Duration::from_secs(120);

    let response = htree_npub_impl(
        &state,
        MutableTreeRequest {
            npub,
            treename: tree_name.to_string(),
            path: Some("latest/release.json".to_string()),
            params: HashMap::new(),
            headers: axum::http::HeaderMap::new(),
            is_localhost: true,
            head_only: false,
        },
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let old_release_etag = format!("\"{}\"", to_hex(&old_release_cid.hash));
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("public, max-age=60, stale-while-revalidate=86400")
    );
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some(old_release_etag.as_str())
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), br#"{"version":"old"}"#);

    wait_for_cached_tree_root_hash(&state, &cache_key, &to_hex(&new_root.hash)).await;
}

#[tokio::test]
async fn htree_npub_path_returns_304_for_matching_mutable_file_etag() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let keys = Keys::generate();
    let npub = keys.public_key().to_bech32().unwrap();
    let tree_name = "maps";

    let (file_cid, _) = tree.put(b"cached app js").await.unwrap();
    let root = tree
        .put_directory(vec![
            DirEntry::from_cid("app.js", &file_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();

    let state = test_app_state(store, Vec::new());
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, tree_name, None),
        root,
        "cache",
        None,
    );

    let etag = format!("\"{}\"", to_hex(&file_cid.hash));
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        header::IF_NONE_MATCH,
        axum::http::HeaderValue::from_str(&etag).unwrap(),
    );

    let response = htree_npub_impl(
        &state,
        MutableTreeRequest {
            npub,
            treename: tree_name.to_string(),
            path: Some("app.js".to_string()),
            params: HashMap::new(),
            headers,
            is_localhost: true,
            head_only: false,
        },
    )
    .await;

    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some(MUTABLE_TREE_CACHE_CONTROL)
    );
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some(etag.as_str())
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn resolve_to_hash_refresh_uses_upstream_relays_after_local_miss() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let keys = Keys::generate();
    let relay = test_nostr_relay(&temp_dir, keys.public_key().to_hex()).await;
    let tree_name = "video";
    let refreshed_hash = "33".repeat(32);

    let event = event_builder!(
        Kind::Custom(30078),
        "",
        [
            Tag::identifier(tree_name.to_string()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec!["hashtree".to_string()],
            ),
            Tag::custom(TagKind::Custom("hash".into()), vec![refreshed_hash.clone()]),
        ],
    )
    .sign_with_keys(&keys)
    .unwrap();
    let upstream_url = spawn_mock_upstream_relay(vec![event.clone()], true).await;

    let mut state = test_app_state(store, Vec::new());
    state.nostr_relay = Some(relay.clone());
    state.nostr_provider = Some(Arc::new(
        nostr_pubsub_relay::RelayEventBus::new([upstream_url.clone()], Duration::from_secs(2))
            .await
            .unwrap(),
    ));
    state.nostr_relay_urls = Arc::new(vec![upstream_url]);

    let refresh = resolve_to_hash(
        State(state),
        OriginalUri(
            format!(
                "/api/resolve/{}/{}",
                keys.public_key().to_bech32().unwrap(),
                tree_name
            )
            .parse()
            .unwrap(),
        ),
        Path((
            keys.public_key().to_bech32().unwrap(),
            tree_name.to_string(),
        )),
        Query(HashMap::from([("refresh".to_string(), "1".to_string())])),
    )
    .await
    .into_response();
    let refresh_body = to_bytes(refresh.into_body(), usize::MAX).await.unwrap();
    let refresh_json: serde_json::Value = serde_json::from_slice(&refresh_body).unwrap();
    assert_eq!(refresh_json["hash"], refreshed_hash);
    assert_eq!(refresh_json["source"], "nostr-relay");
    assert_eq!(refresh_json["event_id"], event.id.to_hex());

    let cached = relay
        .query_events(
            &nostr::Filter::new()
                .author(keys.public_key())
                .kind(Kind::Custom(30078))
                .limit(10),
            10,
        )
        .await;
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].id, event.id);
}

#[tokio::test]
async fn htree_npub_path_thumbnail_does_not_fall_back_to_historical_root() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let keys = Keys::generate();
    let relay = test_nostr_relay(&temp_dir, keys.public_key().to_hex()).await;

    let thumb_bytes = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46];
    let (thumb_cid, _) = tree.put(&thumb_bytes).await.unwrap();
    let historical_root = tree
        .put_directory(vec![
            DirEntry::from_cid("thumbnail.jpg", &thumb_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();
    let (video_cid, _) = tree.put(b"video-data").await.unwrap();
    let current_root = tree
        .put_directory(vec![
            DirEntry::from_cid("video.mp4", &video_cid).with_link_type(LinkType::File)
        ])
        .await
        .unwrap();

    let tree_name = "videos/Mine Bombers in-game music";
    let historical_event = event_builder!(
        Kind::Custom(30078),
        "",
        [
            Tag::identifier(tree_name.to_string()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec!["hashtree".to_string()],
            ),
            Tag::custom(
                TagKind::Custom("hash".into()),
                vec![to_hex(&historical_root.hash)],
            ),
        ],
    )
    .custom_created_at(Timestamp::from(10))
    .sign_with_keys(&keys)
    .unwrap();
    relay
        .ingest_trusted_event(historical_event.clone())
        .await
        .unwrap();

    let current_event = event_builder!(
        Kind::Custom(30078),
        "",
        [
            Tag::identifier(tree_name.to_string()),
            Tag::custom(
                TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::L)),
                vec!["hashtree".to_string()],
            ),
            Tag::custom(
                TagKind::Custom("hash".into()),
                vec![to_hex(&current_root.hash)],
            ),
        ],
    )
    .custom_created_at(Timestamp::from(20))
    .sign_with_keys(&keys)
    .unwrap();
    relay.ingest_trusted_event(current_event).await.unwrap();

    let state = AppState {
        nostr_relay: Some(relay),
        ..test_app_state(store, Vec::new())
    };
    let npub = keys.public_key().to_bech32().unwrap();
    put_cached_tree_root(
        &state,
        tree_root_cache_key(&npub, tree_name, None),
        current_root.clone(),
        "cache",
        None,
    );

    let response = htree_npub_impl(
        &state,
        MutableTreeRequest {
            npub,
            treename: tree_name.to_string(),
            path: Some("thumbnail".to_string()),
            params: HashMap::new(),
            headers: axum::http::HeaderMap::new(),
            is_localhost: true,
            head_only: false,
        },
    )
    .await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn cache_tree_root_rejects_decryption_key() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let state = test_app_state(store, Vec::new());

    let response = cache_tree_root(
        State(state.clone()),
        Json(CacheTreeRootRequest {
            npub: "npub1example".to_string(),
            tree_name: "video".to_string(),
            hash: "be8f5da537f62d02d3ff113d213a7058116f790a8d0e158c2766543deda10e35".to_string(),
            key: Some(
                "34e24fadaddc60da2e761501aae44c1c2b6b8706b73dff736eb0fc7d803133bb".to_string(),
            ),
            visibility: Some("public".to_string()),
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(get_cached_tree_root(&state, "npub1example/video").is_none());
    assert!(get_cached_tree_root(
        &state,
        "npub1example/video?k=34e24fadaddc60da2e761501aae44c1c2b6b8706b73dff736eb0fc7d803133bb"
    )
    .is_none());
}

#[tokio::test]
async fn clear_tree_root_cache_removes_seeded_mutable_root_cache() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let state = test_app_state(store, Vec::new());

    let seed_response = cache_tree_root(
        State(state.clone()),
        Json(CacheTreeRootRequest {
            npub: "npub1example".to_string(),
            tree_name: "video".to_string(),
            hash: "988db3f24dc222715f1c1e1fa5876690d3147122243d72d85fd44283867cd61a".to_string(),
            key: None,
            visibility: Some("public".to_string()),
        }),
    )
    .await
    .into_response();
    assert_eq!(seed_response.status(), StatusCode::OK);
    assert!(get_cached_tree_root(&state, "npub1example/video").is_some());

    let clear_response = clear_tree_root_cache(
        State(state.clone()),
        Json(ClearTreeRootCacheRequest {
            npub: "npub1example".to_string(),
            tree_name: "video".to_string(),
            key: None,
            visibility: Some("public".to_string()),
        }),
    )
    .await
    .into_response();

    assert_eq!(clear_response.status(), StatusCode::OK);
    assert!(get_cached_tree_root(&state, "npub1example/video").is_none());
}

#[tokio::test]
async fn clear_tree_root_cache_rejects_decryption_key() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let state = test_app_state(store, Vec::new());

    let response = clear_tree_root_cache(
        State(state),
        Json(ClearTreeRootCacheRequest {
            npub: "npub1example".to_string(),
            tree_name: "video".to_string(),
            key: Some(
                "34e24fadaddc60da2e761501aae44c1c2b6b8706b73dff736eb0fc7d803133bb".to_string(),
            ),
            visibility: Some("public".to_string()),
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn cached_root_preserves_encrypted_key_metadata_for_followup_resolves() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("db")).unwrap());
    let state = test_app_state(store, Vec::new());
    let hash_hex = "cd".repeat(32);
    let encrypted_key = "ef".repeat(32);
    let cid = Cid::parse(&hash_hex).expect("valid cid");
    let root_event = PeerRootEvent {
        hash: hash_hex.clone(),
        key: None,
        encrypted_key: Some(encrypted_key.clone()),
        self_encrypted_key: None,
        event_id: "event-1".to_string(),
        created_at: 1,
        peer_id: "peer-a".to_string(),
    };

    put_cached_tree_root(
        &state,
        tree_root_cache_key("npub1example", "video", None),
        cid.clone(),
        "nostr",
        Some(root_event.clone()),
    );

    let resolved = resolve_root_offline(&state, "npub1example", "video", None)
        .await
        .expect("cached root should resolve");

    assert_eq!(resolved.source, "cache");
    assert_eq!(resolved.cid, cid);
    assert_eq!(
        resolved
            .root_event
            .as_ref()
            .and_then(|root| root.encrypted_key.as_deref()),
        Some(encrypted_key.as_str())
    );
}

#[tokio::test]
async fn download_blob_batch_concurrent_preserves_order_and_skips_missing() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());

    let mut request_hashes = Vec::new();
    let mut expected = Vec::new();
    for i in 0u32..32 {
        let data = format!("concurrent-batch-item-{i:04}").into_bytes();
        let hash_hex = store.put_blob(&data).unwrap();
        let hash = from_hex(&hash_hex).unwrap();
        request_hashes.push(hash_hex);
        expected.push((hash, data));
        if i % 4 == 0 {
            let missing = sha256(format!("missing-item-{i}").as_bytes());
            request_hashes.push(to_hex(&missing));
        }
    }

    let response = download_blob_batch(
        AxumState(state),
        Json(BlobBatchDownloadRequest {
            hashes: request_hashes,
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let entries = decode_blob_batch_download_response(&body).unwrap();
    assert_eq!(entries.len(), expected.len());
    for (actual, (exp_hash, exp_data)) in entries.into_iter().zip(expected) {
        assert_eq!(actual.hash, exp_hash);
        assert_eq!(actual.data, exp_data);
    }
}

#[tokio::test]
async fn serve_raw_blob_plain_get_populates_cache_in_single_read() {
    let temp_dir = TempDir::new().unwrap();
    let store = Arc::new(HashtreeStore::new(temp_dir.path().join("store")).unwrap());
    let state = test_app_state(store.clone(), Vec::new());
    let data = b"single-dispatch-plain-get-payload";
    let hash_hex = store.put_blob(data).unwrap();
    let hash = from_hex(&hash_hex).unwrap();

    let first =
        serve_raw_blob_with_range(&state, hash, HeaderMap::new(), true, true, false, false).await;
    assert_eq!(first.status(), StatusCode::OK);
    let first_body = to_bytes(first.into_body(), usize::MAX).await.unwrap();
    assert_eq!(first_body.as_ref(), data);
    assert_eq!(
        state.blob_cache.get_body(&hash_hex).as_deref(),
        Some(data.as_slice())
    );

    // Delete from store to prove subsequent plain GET serves straight from zero-copy cache.
    assert!(store.router().delete_sync(&hash).unwrap());
    let second =
        serve_raw_blob_with_range(&state, hash, HeaderMap::new(), true, true, false, false).await;
    assert_eq!(second.status(), StatusCode::OK);
    let second_body = to_bytes(second.into_body(), usize::MAX).await.unwrap();
    assert_eq!(second_body.as_ref(), data);
}
