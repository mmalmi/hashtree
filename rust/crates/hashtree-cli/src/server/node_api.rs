//! Authenticated local / Umbrel Node Control API (`/api/node/*`, `/api/umbrel/widget`)
//! and optional static SPA UI serving (`HTREE_UI_STATIC_DIR`) so `iris-torrents`
//! can act as the native web control panel for a headless or Umbrel `htree` node.

use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

use axum::{
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Path as AxumPath, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Json, Response},
    routing::{delete, get, patch, post},
    Router,
};
use serde::Deserialize;
use serde_json::json;

use super::{
    auth::AppState, local_access::is_direct_loopback, mime, INTERNAL_JSON_BODY_LIMIT_BYTES,
};
use crate::torrent_seeder::{AddNodeTorrentRequest, NodeSettingsPatch};

pub const ENV_UI_STATIC_DIR: &str = "HTREE_UI_STATIC_DIR";
pub const ENV_NODE_API_TRUSTED_PROXY: &str = "HTREE_NODE_API_TRUSTED_PROXY";
pub const ENV_NODE_API_TOKEN: &str = "HTREE_NODE_API_TOKEN";

#[derive(Clone, Default)]
pub struct NodeApiAccess {
    pub behind_trusted_proxy: bool,
    pub bearer_token: Option<String>,
}

impl NodeApiAccess {
    pub fn from_env() -> Self {
        let behind_trusted_proxy =
            std::env::var(ENV_NODE_API_TRUSTED_PROXY)
                .ok()
                .is_some_and(|v| {
                    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
                });
        let bearer_token = std::env::var(ENV_NODE_API_TOKEN)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        Self {
            behind_trusted_proxy,
            bearer_token,
        }
    }

    fn is_authorized(&self, peer_ip: std::net::IpAddr, headers: &HeaderMap) -> bool {
        if let Some(expected) = &self.bearer_token {
            if let Some(raw) = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
            {
                if let Some(token) = raw.strip_prefix("Bearer ").map(str::trim) {
                    if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                        return true;
                    }
                }
            }
        }
        // Reject cross-origin browser requests unless authenticated by Bearer token above
        // so arbitrary web tabs cannot mutate a loopback or LAN node (CSRF / DNS-rebinding defense).
        if is_cross_origin_browser_request(headers) {
            return false;
        }
        if is_direct_loopback(peer_ip, headers) {
            return true;
        }
        // When explicitly running behind Umbrel/Docker app_proxy on an isolated bridge.
        if self.behind_trusted_proxy && is_private_or_loopback_ip(peer_ip) {
            return true;
        }
        false
    }
}

fn is_cross_origin_browser_request(headers: &HeaderMap) -> bool {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    else {
        return false;
    };
    let origin_authority = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .map(|rest| rest.split('/').next().unwrap_or(rest));
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    match (origin_authority, host) {
        (Some(orig), Some(h)) => !orig.eq_ignore_ascii_case(h),
        _ => true,
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_private_or_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local(),
    }
}

async fn node_cors_preflight(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if state.node_api_access.bearer_token.is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(origin) = headers.get(header::ORIGIN).cloned() else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let mut resp = StatusCode::NO_CONTENT.into_response();
    let h = resp.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PATCH, DELETE, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization, Content-Type"),
    );
    h.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("3600"),
    );
    h.insert(header::VARY, HeaderValue::from_static("Origin"));
    resp
}

async fn require_node_api_access(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() == axum::http::Method::OPTIONS {
        return next.run(request).await;
    }
    let origin = request.headers().get(header::ORIGIN).cloned();
    if state
        .node_api_access
        .is_authorized(peer.ip(), request.headers())
    {
        let mut resp = next.run(request).await;
        if state.node_api_access.bearer_token.is_some() {
            if let Some(origin) = origin {
                resp.headers_mut()
                    .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
                resp.headers_mut()
                    .insert(header::VARY, HeaderValue::from_static("Origin"));
            }
        }
        return resp;
    }
    let mut resp = (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "node API requires localhost, trusted proxy, or bearer token" })),
    )
        .into_response();
    if state.node_api_access.bearer_token.is_some() {
        if let Some(origin) = origin {
            resp.headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            resp.headers_mut()
                .insert(header::VARY, HeaderValue::from_static("Origin"));
        }
    }
    resp
}

pub(super) fn routes(state: AppState) -> Router<AppState> {
    let gate = middleware::from_fn_with_state(state, require_node_api_access);
    Router::new()
        .route(
            "/api/node/status",
            get(node_status).options(node_cors_preflight),
        )
        .route(
            "/api/node/torrents",
            get(list_node_torrents)
                .post(add_node_torrent)
                .options(node_cors_preflight),
        )
        .route(
            "/api/node/torrents/:id",
            delete(remove_node_torrent).options(node_cors_preflight),
        )
        .route(
            "/api/node/watch-dirs",
            post(add_watch_dir)
                .delete(remove_watch_dir)
                .options(node_cors_preflight),
        )
        .route(
            "/api/node/scan",
            post(scan_watch_dirs).options(node_cors_preflight),
        )
        .route(
            "/api/node/settings",
            patch(patch_node_settings).options(node_cors_preflight),
        )
        .route(
            "/api/umbrel/widget",
            get(umbrel_widget).options(node_cors_preflight),
        )
        .layer(DefaultBodyLimit::max(INTERNAL_JSON_BODY_LIMIT_BYTES))
        .layer(gate)
}

async fn node_status(State(state): State<AppState>) -> Response {
    let Some(seeder) = &state.torrent_seeder else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "torrent seeder not initialized" })),
        )
            .into_response();
    };
    Json(seeder.status_snapshot().await).into_response()
}

async fn umbrel_widget(State(state): State<AppState>) -> Response {
    let Some(seeder) = &state.torrent_seeder else {
        return Json(json!({
            "type": "four-stats",
            "refresh": "30s",
            "items": [
                { "title": "Status", "text": "Starting" },
                { "title": "Seeding", "text": "0" },
                { "title": "Storage", "text": "0 B" },
                { "title": "Earned", "text": "0 sats" }
            ]
        }))
        .into_response();
    };
    Json(seeder.umbrel_widget_json().await).into_response()
}

async fn list_node_torrents(State(state): State<AppState>) -> Response {
    let Some(seeder) = &state.torrent_seeder else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "torrent seeder not initialized" })),
        )
            .into_response();
    };
    Json(json!({ "torrents": seeder.list_torrents() })).into_response()
}

async fn add_node_torrent(
    State(state): State<AppState>,
    Json(req): Json<AddNodeTorrentRequest>,
) -> Response {
    let Some(seeder) = &state.torrent_seeder else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "torrent seeder not initialized" })),
        )
            .into_response();
    };
    match seeder.add_torrent(req).await {
        Ok(record) => (StatusCode::CREATED, Json(record)).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn remove_node_torrent(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let Some(seeder) = &state.torrent_seeder else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "torrent seeder not initialized" })),
        )
            .into_response();
    };
    match seeder.remove_torrent(&id) {
        Ok(true) => Json(json!({ "removed": true, "id": id })).into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "torrent not found" })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct WatchDirRequest {
    path: String,
}

async fn add_watch_dir(
    State(state): State<AppState>,
    Json(req): Json<WatchDirRequest>,
) -> Response {
    let Some(seeder) = &state.torrent_seeder else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "torrent seeder not initialized" })),
        )
            .into_response();
    };
    let path = PathBuf::from(req.path.trim());
    match seeder.add_watch_dir(path).await {
        Ok(indexed) => Json(json!({
            "added": true,
            "indexed": indexed,
            "watchDirs": seeder
                .fs_seeds()
                .watch_dirs()
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        }))
        .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn remove_watch_dir(
    State(state): State<AppState>,
    Json(req): Json<WatchDirRequest>,
) -> Response {
    let Some(seeder) = &state.torrent_seeder else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "torrent seeder not initialized" })),
        )
            .into_response();
    };
    let path = PathBuf::from(req.path.trim());
    match seeder.remove_watch_dir(&path) {
        Ok(removed) => Json(json!({ "removed": removed })).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn scan_watch_dirs(State(state): State<AppState>) -> Response {
    let Some(seeder) = &state.torrent_seeder else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "torrent seeder not initialized" })),
        )
            .into_response();
    };
    match seeder.scan_now().await {
        Ok(indexed) => Json(json!({ "indexed": indexed })).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn patch_node_settings(
    State(state): State<AppState>,
    Json(patch): Json<NodeSettingsPatch>,
) -> Response {
    let Some(seeder) = &state.torrent_seeder else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "torrent seeder not initialized" })),
        )
            .into_response();
    };
    match seeder.update_settings(patch) {
        Ok(settings) => Json(settings).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

/// Serve a static asset or SPA `index.html` fallback from `ui_dir` while
/// strictly preventing directory traversal outside `ui_dir`.
pub(super) fn serve_ui_static(ui_dir: &Path, req_path: &str, head_only: bool) -> Option<Response> {
    let clean = req_path.trim_start_matches('/');
    // Never shadow API, protocol, or Blossom routes with SPA HTML fallback.
    if clean.starts_with("api/")
        || clean == "api"
        || clean.starts_with("htree/")
        || clean.starts_with("__iris/")
        || clean == "paid-blob"
        || clean == "ws"
    {
        return None;
    }

    let root = std::fs::canonicalize(ui_dir).ok()?;
    let candidate = if clean.is_empty() {
        root.join("index.html")
    } else {
        let mut rel = PathBuf::new();
        for comp in Path::new(clean).components() {
            match comp {
                Component::Normal(part) => rel.push(part),
                Component::CurDir => {}
                _ => return None,
            }
        }
        let target = root.join(&rel);
        if let Ok(canon) = std::fs::canonicalize(&target) {
            if canon.starts_with(&root) && canon.is_file() {
                canon
            } else {
                root.join("index.html")
            }
        } else {
            // Asset with explicit file extension missing -> 404; client SPA route -> index.html.
            if rel.extension().is_some() {
                return None;
            }
            root.join("index.html")
        }
    };

    let canon = std::fs::canonicalize(&candidate).ok()?;
    if !canon.starts_with(&root) || !canon.is_file() {
        return None;
    }
    let bytes = std::fs::read(&canon).ok()?;
    let filename = canon
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("index.html");
    let content_type = mime::get_mime_type(filename);
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, bytes.len().to_string());
    if filename != "index.html" {
        builder = builder.header(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    } else {
        builder = builder.header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    let body = if head_only {
        Body::empty()
    } else {
        Body::from(bytes)
    };
    builder.body(body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_ui_rejects_path_traversal_and_serves_spa_routes() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("index.html"), b"<html>iris-torrents</html>").unwrap();
        std::fs::create_dir_all(tmp.path().join("assets")).unwrap();
        std::fs::write(tmp.path().join("assets/app.js"), b"console.log(1)").unwrap();

        // Root and SPA routes serve index.html
        let root_resp = serve_ui_static(tmp.path(), "/", false).unwrap();
        assert_eq!(root_resp.status(), StatusCode::OK);
        let spa_resp = serve_ui_static(tmp.path(), "/settings/node", false).unwrap();
        assert_eq!(spa_resp.status(), StatusCode::OK);

        // Static JS asset served directly
        let js_resp = serve_ui_static(tmp.path(), "/assets/app.js", false).unwrap();
        assert_eq!(js_resp.status(), StatusCode::OK);

        // Missing asset with extension returns None (404), NOT index.html
        assert!(serve_ui_static(tmp.path(), "/assets/missing.js", false).is_none());

        // Path traversal rejected
        assert!(serve_ui_static(tmp.path(), "/../../etc/passwd", false).is_none());

        // API paths never shadowed
        assert!(serve_ui_static(tmp.path(), "/api/node/status", false).is_none());
    }

    #[tokio::test]
    async fn node_api_end_to_end_watch_dir_torrents_settings_widget_and_ui() {
        use crate::server::HashtreeServer;
        use crate::storage::HashtreeStore;
        use crate::torrent_seeder::{DaemonTorrentSeeder, TorrentSeederConfig};
        use std::sync::Arc;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let watch_dir = tmp.path().join("downloads");
        let ui_dir = tmp.path().join("ui");
        std::fs::create_dir_all(&watch_dir).unwrap();
        std::fs::create_dir_all(&ui_dir).unwrap();
        std::fs::write(watch_dir.join("movie-sample.mkv"), vec![7u8; 128 * 1024]).unwrap();
        std::fs::write(
            ui_dir.join("index.html"),
            b"<html><body>Iris Torrents Node</body></html>",
        )
        .unwrap();

        let store = Arc::new(HashtreeStore::new(&data_dir).unwrap());
        let seeder = DaemonTorrentSeeder::open(
            &data_dir,
            &TorrentSeederConfig::default(),
            Arc::clone(&store),
            None,
            None,
            true,
            false,
        )
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let shutdown_rx = Arc::clone(&shutdown);
        let server = HashtreeServer::new(Arc::clone(&store), format!("127.0.0.1:{port}"))
            .with_torrent_seeder(Arc::clone(&seeder))
            .with_ui_static_dir(ui_dir);
        let task = tokio::spawn(async move {
            let _ = server
                .run_with_listener_until(listener, async move {
                    shutdown_rx.notified().await;
                })
                .await;
        });

        let client = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{port}");

        // 1. Static UI served at / and SPA routes.
        let html = client
            .get(format!("{base}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(html.contains("Iris Torrents Node"));
        let spa = client
            .get(format!("{base}/settings/node"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(spa.contains("Iris Torrents Node"));

        // 2. Register watch dir -> indexes movie-sample.mkv zero-copy immediately!
        let watch_resp: serde_json::Value = client
            .post(format!("{base}/api/node/watch-dirs"))
            .json(&json!({ "path": watch_dir.to_string_lossy() }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(watch_resp["added"], true);
        assert_eq!(watch_resp["indexed"], 1);

        // 3. List torrents & check Umbrel four-stats widget.
        let list_resp: serde_json::Value = client
            .get(format!("{base}/api/node/torrents"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let arr = list_resp["torrents"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], "movie-sample.mkv");
        let id = arr[0]["id"].as_str().unwrap().to_string();

        let widget: serde_json::Value = client
            .get(format!("{base}/api/umbrel/widget"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(widget["type"], "four-stats");
        assert_eq!(widget["items"][1]["text"], "1");

        // 4. Patch settings & verify status reflects updates.
        let updated: serde_json::Value = client
            .patch(format!("{base}/api/node/settings"))
            .json(&json!({ "retainPaidHashes": false, "maxDiskGb": 250 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(updated["retainPaidHashes"], false);
        assert_eq!(updated["maxDiskGb"], 250);

        let status: serde_json::Value = client
            .get(format!("{base}/api/node/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["activeTorrents"], 1);
        assert_eq!(status["settings"]["retainPaidHashes"], false);

        // 5. Cross-origin browser request without Bearer token must be rejected (CSRF defense).
        let csrf = client
            .post(format!("{base}/api/node/scan"))
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(csrf.status(), reqwest::StatusCode::FORBIDDEN);

        // 6. Remove from index -> disk file MUST remain intact!
        let del: serde_json::Value = client
            .delete(format!("{base}/api/node/torrents/{id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(del["removed"], true);
        assert!(watch_dir.join("movie-sample.mkv").exists());

        shutdown.notify_waiters();
        let _ = task.await;
    }
}
