use super::*;
use crate::helper::push::{
    GIT_PACK_CHECKPOINT_MIN_OBJECTS_ENV, GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS_ENV,
};
use axum::{
    body::{Body, Bytes},
    extract::{Json, Path as AxumPath, State},
    http::{header, HeaderMap, Response, StatusCode},
    routing::{post, put},
    Router,
};
use hashtree_core::{
    collect_hashes, DirEntry, HashTree, HashTreeConfig, Link, LinkType, MemoryStore, Store,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::JoinHandle;
use tempfile::TempDir;
use tokio::sync::oneshot;

#[path = "../../tests/common/blossom_claims.rs"]
mod blossom_claims;
use blossom_claims::{signed_author, ListQuery, OwnerClaims};

mod cached_root_repair;
mod chunked_directory;
mod closure_validation;
mod hydration;
mod local_rebuild;
mod pack_fallback;
mod root_observation;
mod upload;

const TEST_PUBKEY: &str = "4523be58d395b1b196a9b8c82b038b6895cb02b683d0c253a955068dba1facd0";
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct TransientMissingStore {
    inner: Arc<MemoryStore>,
    missing_hash: hashtree_core::Hash,
    misses_remaining: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl Store for TransientMissingStore {
    async fn put(
        &self,
        hash: hashtree_core::Hash,
        data: Vec<u8>,
    ) -> Result<bool, hashtree_core::StoreError> {
        self.inner.put(hash, data).await
    }

    async fn get(
        &self,
        hash: &hashtree_core::Hash,
    ) -> Result<Option<Vec<u8>>, hashtree_core::StoreError> {
        if hash == &self.missing_hash
            && self
                .misses_remaining
                .fetch_update(
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                    |remaining| remaining.checked_sub(1),
                )
                .is_ok()
        {
            return Ok(None);
        }
        self.inner.get(hash).await
    }

    async fn has(&self, hash: &hashtree_core::Hash) -> Result<bool, hashtree_core::StoreError> {
        self.inner.has(hash).await
    }

    async fn delete(&self, hash: &hashtree_core::Hash) -> Result<bool, hashtree_core::StoreError> {
        self.inner.delete(hash).await
    }
}

#[derive(Default)]
struct CountingBlossomState {
    claims: OwnerClaims,
    drop_all_claims: bool,
    blobs: HashMap<String, Vec<u8>>,
    get_requests: usize,
    batch_download_requests: usize,
    owner_check_requests: usize,
    head_requests: usize,
    upload_requests: usize,
    batch_upload_requests: usize,
    upload_check_requests: usize,
    fail_uploads: bool,
    hide_head: bool,
    support_upload_check: bool,
    support_batch_upload: bool,
    support_batch_download: bool,
    support_owner_check: bool,
    max_batch_body_bytes: Option<usize>,
    transient_batch_upload_failures: usize,
}

struct CountingBlossomServer {
    state: Arc<Mutex<CountingBlossomState>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_thread: Option<JoinHandle<()>>,
    base_url: String,
}

impl CountingBlossomServer {
    fn new() -> Self {
        Self::with_options(false, true, true)
    }

    fn failing_uploads() -> Self {
        Self::with_options(true, true, true)
    }

    fn without_upload_extensions() -> Self {
        Self::with_options(false, false, false)
    }

    fn with_max_batch_body_bytes(max_batch_body_bytes: usize) -> Self {
        let server = Self::with_options(false, true, true);
        server
            .state
            .lock()
            .expect("state lock")
            .max_batch_body_bytes = Some(max_batch_body_bytes);
        server
    }

    fn with_transient_batch_upload_failures(failures: usize) -> Self {
        let server = Self::with_options(false, true, true);
        server
            .state
            .lock()
            .expect("state lock")
            .transient_batch_upload_failures = failures;
        server
    }

    fn with_options(
        fail_uploads: bool,
        support_upload_check: bool,
        support_batch_upload: bool,
    ) -> Self {
        let state = Arc::new(Mutex::new(CountingBlossomState {
            fail_uploads,
            support_upload_check,
            support_batch_upload,
            ..CountingBlossomState::default()
        }));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake blossom");
        let port = listener.local_addr().expect("fake blossom addr").port();
        listener
            .set_nonblocking(true)
            .expect("set fake blossom nonblocking");
        let state_clone = Arc::clone(&state);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let server_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("build fake blossom runtime");

            rt.block_on(async move {
                let app = Router::new()
                    .route("/list/:owner", axum::routing::get(list_claims))
                    .route("/list/:owner/check", post(owner_check))
                    .route("/blob/batch", post(download_blob_batch))
                    .route("/upload", put(upload_blob))
                    .route("/upload/check", post(upload_check))
                    .route("/upload/batch-binary", post(upload_blob_batch_binary))
                    .route("/:id", axum::routing::get(get_blob).head(head_blob))
                    .with_state(state_clone);

                let listener = tokio::net::TcpListener::from_std(listener)
                    .expect("tokio fake blossom listener");

                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .expect("fake blossom serve");
            });
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Self {
                    state,
                    shutdown_tx: Some(shutdown_tx),
                    server_thread: Some(server_thread),
                    base_url: format!("http://127.0.0.1:{}", port),
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        panic!("fake blossom did not start");
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn get_request_count(&self) -> usize {
        self.state.lock().expect("state lock").get_requests
    }

    fn get_batch_download_request_count(&self) -> usize {
        self.state
            .lock()
            .expect("state lock")
            .batch_download_requests
    }

    fn enable_hashtree_extensions(&self) {
        let mut state = self.state.lock().expect("state lock");
        state.support_batch_download = true;
        state.support_owner_check = true;
    }

    fn get_head_request_count(&self) -> usize {
        self.state.lock().expect("state lock").head_requests
    }

    fn get_upload_request_count(&self) -> usize {
        self.state.lock().expect("state lock").upload_requests
    }

    fn get_batch_upload_request_count(&self) -> usize {
        self.state.lock().expect("state lock").batch_upload_requests
    }

    fn get_upload_check_request_count(&self) -> usize {
        self.state.lock().expect("state lock").upload_check_requests
    }

    fn has_blob(&self, hash: &[u8; 32]) -> bool {
        let hash = hex::encode(hash);
        self.state
            .lock()
            .expect("state lock")
            .blobs
            .contains_key(&hash)
    }

    fn insert_blob(&self, data: Vec<u8>) -> String {
        let mut hasher = Sha256::new();
        hasher.update(&data);
        let hash = hex::encode(hasher.finalize());
        self.state
            .lock()
            .expect("state lock")
            .blobs
            .insert(hash.clone(), data);
        hash
    }
}

impl Drop for CountingBlossomServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.server_thread.take() {
            let _ = handle.join();
        }
    }
}

fn parse_hash_from_path(id: &str) -> Option<String> {
    let hash = id.strip_suffix(".bin").unwrap_or(id);
    if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hash.to_ascii_lowercase())
    } else {
        None
    }
}

async fn list_claims(
    State(state): State<Arc<Mutex<CountingBlossomState>>>,
    AxumPath(owner): AxumPath<String>,
    axum::extract::Query(query): axum::extract::Query<ListQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    let mut state = state.lock().unwrap();
    state.owner_check_requests += 1;
    state.claims.list(&headers, &owner, &query)
}

#[derive(serde::Serialize)]
struct OwnerCheckResponse {
    count: usize,
    owned: String,
}

async fn owner_check(
    State(state): State<Arc<Mutex<CountingBlossomState>>>,
    AxumPath(owner): AxumPath<String>,
    Json(payload): Json<UploadCheckRequest>,
) -> Response<Body> {
    let mut bits = vec![false; payload.hashes.len()];
    {
        let mut state = state.lock().expect("state lock");
        state.owner_check_requests += 1;
        if !state.support_owner_check {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap();
        }
        let owner_lower = owner.to_ascii_lowercase();
        for (index, hash) in payload.hashes.iter().enumerate() {
            let hash_lower = hash.to_ascii_lowercase();
            bits[index] = state.blobs.contains_key(&hash_lower)
                && state.claims.contains(&owner_lower, &hash_lower);
        }
    }
    let body = serde_json::to_vec(&OwnerCheckResponse {
        count: payload.hashes.len(),
        owned: encode_test_upload_check_bitset(&bits),
    })
    .unwrap();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap()
}

async fn download_blob_batch(
    State(state): State<Arc<Mutex<CountingBlossomState>>>,
    Json(payload): Json<UploadCheckRequest>,
) -> Response<Body> {
    let blobs = {
        let mut state = state.lock().expect("state lock");
        state.batch_download_requests += 1;
        if !state.support_batch_download {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap();
        }
        let mut found = Vec::new();
        for hash in &payload.hashes {
            let hash_lower = hash.to_ascii_lowercase();
            if let Some(data) = state.blobs.get(&hash_lower) {
                if let Ok(raw_hash) = hex::decode(&hash_lower) {
                    if raw_hash.len() == 32 {
                        found.push((raw_hash, data.clone()));
                    }
                }
            }
        }
        found
    };
    let mut body = Vec::new();
    body.extend_from_slice(hashtree_blossom::BLOB_BATCH_DOWNLOAD_MAGIC);
    body.extend_from_slice(&(blobs.len() as u32).to_be_bytes());
    for (raw_hash, data) in blobs {
        body.extend_from_slice(&raw_hash);
        body.extend_from_slice(&(data.len() as u64).to_be_bytes());
        body.extend_from_slice(&data);
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            hashtree_blossom::BLOB_BATCH_DOWNLOAD_CONTENT_TYPE,
        )
        .body(Body::from(body))
        .unwrap()
}

async fn upload_blob(
    State(state): State<Arc<Mutex<CountingBlossomState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    {
        let mut state = state.lock().expect("state lock");
        state.upload_requests += 1;
        if state.fail_uploads {
            return Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Body::empty())
                .unwrap();
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(&body);
    let computed_hash = hex::encode(hasher.finalize());

    if let Some(expected_hash) = headers
        .get("x-sha-256")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_ascii_lowercase())
    {
        if expected_hash != computed_hash {
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Body::empty())
                .unwrap();
        }
    }

    let mut state = state.lock().expect("state lock");
    if !state.drop_all_claims {
        state
            .claims
            .record(signed_author(&headers, "upload").as_deref(), &computed_hash);
    }
    let status = if state
        .blobs
        .insert(computed_hash.clone(), body.to_vec())
        .is_some()
    {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"sha256": computed_hash, "size": body.len()}).to_string(),
        ))
        .unwrap()
}

#[derive(serde::Deserialize)]
struct UploadCheckRequest {
    hashes: Vec<String>,
}

#[derive(serde::Serialize)]
struct UploadCheckResponse {
    count: usize,
    present: String,
}

async fn upload_check(
    State(state): State<Arc<Mutex<CountingBlossomState>>>,
    Json(payload): Json<UploadCheckRequest>,
) -> Response<Body> {
    let mut bits = vec![false; payload.hashes.len()];
    {
        let mut state = state.lock().expect("state lock");
        state.upload_check_requests += 1;
        if !state.support_upload_check {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap();
        }
        for (index, hash) in payload.hashes.iter().enumerate() {
            bits[index] = state.blobs.contains_key(&hash.to_ascii_lowercase());
        }
    }

    let body = serde_json::to_vec(&UploadCheckResponse {
        count: payload.hashes.len(),
        present: encode_test_upload_check_bitset(&bits),
    })
    .unwrap();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap()
}

#[derive(serde::Serialize)]
struct BatchUploadResponse {
    uploaded: usize,
    blobs: Vec<BatchUploadDescriptor>,
}

#[derive(serde::Serialize)]
struct BatchUploadDescriptor {
    sha256: String,
}

fn take_batch_bytes<'a>(body: &'a [u8], cursor: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = cursor.checked_add(len)?;
    if end > body.len() {
        return None;
    }
    let bytes = &body[*cursor..end];
    *cursor = end;
    Some(bytes)
}

fn read_batch_u16(body: &[u8], cursor: &mut usize) -> Option<u16> {
    let bytes = take_batch_bytes(body, cursor, 2)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn read_batch_u32(body: &[u8], cursor: &mut usize) -> Option<u32> {
    let bytes = take_batch_bytes(body, cursor, 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_batch_u64(body: &[u8], cursor: &mut usize) -> Option<u64> {
    let bytes = take_batch_bytes(body, cursor, 8)?;
    Some(u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn parse_test_binary_batch(body: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    let mut cursor = 0usize;
    if take_batch_bytes(body, &mut cursor, 8)? != b"HTBBV1\0\0" {
        return None;
    }
    let count = read_batch_u32(body, &mut cursor)? as usize;
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        let hash = hex::encode(take_batch_bytes(body, &mut cursor, 32)?);
        let content_type_len = read_batch_u16(body, &mut cursor)? as usize;
        let data_len = usize::try_from(read_batch_u64(body, &mut cursor)?).ok()?;
        let _content_type = take_batch_bytes(body, &mut cursor, content_type_len)?;
        let data = take_batch_bytes(body, &mut cursor, data_len)?.to_vec();
        items.push((hash, data));
    }
    (cursor == body.len()).then_some(items)
}

async fn upload_blob_batch_binary(
    State(state): State<Arc<Mutex<CountingBlossomState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    {
        let mut state = state.lock().expect("state lock");
        state.batch_upload_requests += 1;
        if !state.support_batch_upload {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap();
        }
        if state.fail_uploads {
            return Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Body::empty())
                .unwrap();
        }
        if state.transient_batch_upload_failures > 0 {
            state.transient_batch_upload_failures -= 1;
            return Response::builder()
                .status(StatusCode::from_u16(520).unwrap())
                .body(Body::empty())
                .unwrap();
        }
        if state
            .max_batch_body_bytes
            .is_some_and(|max_bytes| body.len() > max_bytes)
        {
            return Response::builder()
                .status(StatusCode::from_u16(520).unwrap())
                .body(Body::empty())
                .unwrap();
        }
    }

    let Some(items) = parse_test_binary_batch(&body) else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::empty())
            .unwrap();
    };

    let mut descriptors = Vec::with_capacity(items.len());
    let mut uploaded = 0usize;
    let mut state = state.lock().expect("state lock");

    let author = signed_author(&headers, "upload");
    for (expected_hash, data) in items {
        let actual_hash = hex::encode(Sha256::digest(&data));
        if actual_hash != expected_hash {
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Body::empty())
                .unwrap();
        }
        if !state.drop_all_claims {
            state.claims.record(author.as_deref(), &expected_hash);
        }
        if state.blobs.insert(expected_hash.clone(), data).is_none() {
            uploaded += 1;
        }
        descriptors.push(BatchUploadDescriptor {
            sha256: expected_hash,
        });
    }

    let body = serde_json::to_vec(&BatchUploadResponse {
        uploaded,
        blobs: descriptors,
    })
    .unwrap();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap()
}

fn encode_test_upload_check_bitset(bits: &[bool]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = vec![0u8; bits.len().div_ceil(8)];
    for (index, present) in bits.iter().enumerate() {
        if *present {
            bytes[index / 8] |= 1 << (index % 8);
        }
    }

    let mut output = String::new();
    let mut chunks = bytes.chunks(3).peekable();
    while let Some(chunk) = chunks.next() {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        output.push(TABLE[(b0 >> 2) as usize] as char);
        output.push(TABLE[(((b0 & 0b0000_0011) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            output.push(TABLE[(((b1 & 0b0000_1111) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(TABLE[(b2 & 0b0011_1111) as usize] as char);
        } else {
            output.push('=');
        }
        if chunks.peek().is_none() {
            break;
        }
    }
    output
}

async fn head_blob(
    State(state): State<Arc<Mutex<CountingBlossomState>>>,
    AxumPath(id): AxumPath<String>,
) -> Response<Body> {
    let Some(hash) = parse_hash_from_path(&id) else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::empty())
            .unwrap();
    };

    let mut state = state.lock().expect("state lock");
    state.head_requests += 1;
    if let Some(data) = state.blobs.get(&hash).filter(|_| !state.hide_head) {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, data.len().to_string())
            .body(Body::empty())
            .unwrap();
    }

    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::empty())
        .unwrap()
}

async fn get_blob(
    State(state): State<Arc<Mutex<CountingBlossomState>>>,
    AxumPath(id): AxumPath<String>,
) -> Response<Body> {
    let Some(hash) = parse_hash_from_path(&id) else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::empty())
            .unwrap();
    };

    let data = {
        let mut state = state.lock().expect("state lock");
        state.get_requests += 1;
        state.blobs.get(&hash).cloned()
    };

    match data {
        Some(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, bytes.len().to_string())
            .body(Body::from(bytes))
            .unwrap(),
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap(),
    }
}

struct HomeGuard {
    previous: Option<String>,
}

impl HomeGuard {
    fn set(path: &std::path::Path) -> Self {
        let previous = std::env::var("HOME").ok();
        std::env::set_var("HOME", path);
        Self { previous }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.as_deref() {
            std::env::set_var("HOME", previous);
        } else {
            std::env::remove_var("HOME");
        }
    }
}

struct CwdGuard {
    previous: std::path::PathBuf,
}

impl CwdGuard {
    fn set(path: &std::path::Path) -> Self {
        let previous = std::env::current_dir().expect("current dir");
        std::env::set_current_dir(path).expect("set current dir");
        Self { previous }
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.previous).expect("restore current dir");
    }
}

struct EnvGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, previous }
    }

    fn clear(key: &'static str) -> Self {
        let previous = std::env::var(key).ok();
        std::env::remove_var(key);
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.as_deref() {
            std::env::set_var(self.key, previous);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

fn git(repo: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap_or_else(|err| panic!("git {:?} failed to start: {}", args, err))
}

fn create_repo_with_diverged_master_and_dev() -> (TempDir, TempDir, String, String, String) {
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());

    let repo = TempDir::new().expect("temp repo");
    assert!(git(repo.path(), &["init", "-b", "master"]).status.success());
    assert!(
        git(repo.path(), &["config", "user.email", "test@example.com"])
            .status
            .success()
    );
    assert!(git(repo.path(), &["config", "user.name", "Test User"])
        .status
        .success());

    std::fs::write(repo.path().join("README.md"), "initial\n").unwrap();
    assert!(git(repo.path(), &["add", "README.md"]).status.success());
    assert!(git(repo.path(), &["commit", "-m", "Initial commit"])
        .status
        .success());
    let base_sha = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    assert!(git(repo.path(), &["checkout", "-b", "dev"])
        .status
        .success());
    std::fs::write(repo.path().join("dev-only.txt"), "dev-only\n").unwrap();
    assert!(git(repo.path(), &["add", "dev-only.txt"]).status.success());
    assert!(git(repo.path(), &["commit", "-m", "Dev commit"])
        .status
        .success());
    let dev_sha = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    assert!(git(repo.path(), &["checkout", "master"]).status.success());
    std::fs::write(repo.path().join("master-only.txt"), "master-only\n").unwrap();
    assert!(git(repo.path(), &["add", "master-only.txt"])
        .status
        .success());
    assert!(git(repo.path(), &["commit", "-m", "Master commit"])
        .status
        .success());
    let master_sha = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    (home, repo, base_sha, master_sha, dev_sha)
}

fn create_repo_with_large_base_and_small_increment() -> (TempDir, TempDir, String, String) {
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());

    let repo = TempDir::new().expect("temp repo");
    assert!(git(repo.path(), &["init", "-b", "master"]).status.success());
    assert!(
        git(repo.path(), &["config", "user.email", "test@example.com"])
            .status
            .success()
    );
    assert!(git(repo.path(), &["config", "user.name", "Test User"])
        .status
        .success());

    for index in 0..20 {
        std::fs::write(
            repo.path().join(format!("base-{index:02}.txt")),
            format!("base file {index}\n"),
        )
        .unwrap();
    }
    assert!(git(repo.path(), &["add", "."]).status.success());
    assert!(git(repo.path(), &["commit", "-m", "Large base"])
        .status
        .success());
    let base_sha = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    std::fs::write(repo.path().join("increment.txt"), "small increment\n").unwrap();
    assert!(git(repo.path(), &["add", "increment.txt"]).status.success());
    assert!(git(repo.path(), &["commit", "-m", "Small increment"])
        .status
        .success());
    let master_sha = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    (home, repo, base_sha, master_sha)
}

fn create_repo_with_linear_history(commit_count: usize) -> (TempDir, TempDir, Vec<String>) {
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());

    let repo = TempDir::new().expect("temp repo");
    assert!(git(repo.path(), &["init", "-b", "master"]).status.success());
    assert!(
        git(repo.path(), &["config", "user.email", "test@example.com"])
            .status
            .success()
    );
    assert!(git(repo.path(), &["config", "user.name", "Test User"])
        .status
        .success());

    let mut shas = Vec::new();
    for index in 0..commit_count {
        std::fs::write(
            repo.path().join(format!("file-{index:02}.txt")),
            format!("file {index}\n"),
        )
        .unwrap();
        assert!(git(repo.path(), &["add", &format!("file-{index:02}.txt")])
            .status
            .success());
        assert!(
            git(repo.path(), &["commit", "-m", &format!("Commit {index}")])
                .status
                .success()
        );
        shas.push(
            String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
                .trim()
                .to_string(),
        );
    }

    (home, repo, shas)
}

fn create_repo_with_rewritten_text_history(
    commit_count: usize,
    lines_per_file: usize,
) -> (TempDir, TempDir, Vec<String>) {
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());

    let repo = TempDir::new().expect("temp repo");
    assert!(git(repo.path(), &["init", "-b", "master"]).status.success());
    assert!(
        git(repo.path(), &["config", "user.email", "test@example.com"])
            .status
            .success()
    );
    assert!(git(repo.path(), &["config", "user.name", "Test User"])
        .status
        .success());

    let mut shas = Vec::new();
    let mut lines = (0..lines_per_file)
        .map(|line| format!("stable source-like line {line:04}\n"))
        .collect::<Vec<_>>();
    for index in 0..commit_count {
        let changed = index % lines_per_file;
        lines[changed] = format!("stable source-like line {changed:04} revision {index}\n");
        std::fs::write(repo.path().join("large.txt"), lines.concat()).unwrap();
        assert!(git(repo.path(), &["add", "large.txt"]).status.success());
        assert!(git(
            repo.path(),
            &["commit", "-m", &format!("Rewrite large file {index}")]
        )
        .status
        .success());
        shas.push(
            String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
                .trim()
                .to_string(),
        );
    }

    (home, repo, shas)
}

fn create_test_helper() -> Option<RemoteHelper> {
    let config = Config::default();
    RemoteHelper::new(TEST_PUBKEY, "test-repo", None, None, false, config).ok()
}

fn create_signed_test_helper(config: Config) -> RemoteHelper {
    let keys = nostr::Keys::generate();
    RemoteHelper::new(
        &keys.public_key().to_hex(),
        "test-repo",
        Some(hex::encode(keys.secret_key().to_secret_bytes())),
        None,
        false,
        config,
    )
    .unwrap()
}

fn create_test_helper_with_config(config: Config) -> Option<RemoteHelper> {
    RemoteHelper::new(TEST_PUBKEY, "test-repo", None, None, false, config).ok()
}

#[test]
fn test_cached_fetch_tree_reuses_open_git_storage_store() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let helper = create_test_helper().expect("helper");

    let storage_store = helper.storage.store().clone();
    let before = Arc::strong_count(&storage_store);
    let (_tree, _eviction_store) = helper.build_cached_fetch_tree().expect("cached fetch tree");

    assert_eq!(
        Arc::strong_count(&storage_store),
        before + 2,
        "cached fetch tree should reuse the already-open GitStorage blob store instead of reopening the shared LMDB environment",
    );
}

#[test]
fn test_collect_git_object_locations_errors_on_bad_objects_tree_key() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let fake_blossom = CountingBlossomServer::new();

    let mut config = Config::default();
    config.blossom.read_servers = vec![fake_blossom.base_url().to_string()];
    config.blossom.write_servers = config.blossom.read_servers.clone();
    let helper = create_test_helper_with_config(config).expect("helper");

    let rt = tokio::runtime::Runtime::new().unwrap();
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let root_cid = rt.block_on(async {
        let objects_cid = tree.put_directory(vec![]).await.expect("objects directory");
        let refs_cid = tree.put_directory(vec![]).await.expect("refs directory");

        let mut bytes = objects_cid.key.expect("objects tree key").to_vec();
        *bytes.last_mut().unwrap() ^= 0x01;
        let bad_objects_key = hashtree_core::ObjectKey::from_bytes(&bytes).unwrap();
        let git_cid = tree
            .put_directory(vec![
                DirEntry::from_cid("objects", &objects_cid)
                    .with_key(bad_objects_key)
                    .with_link_type(LinkType::Dir),
                DirEntry::from_cid("refs", &refs_cid).with_link_type(LinkType::Dir),
            ])
            .await
            .expect(".git directory");
        let root_cid = tree
            .put_directory(vec![
                DirEntry::from_cid(".git", &git_cid).with_link_type(LinkType::Dir)
            ])
            .await
            .expect("root directory");

        for cid in [&objects_cid, &refs_cid, &git_cid, &root_cid] {
            let blob = store
                .get(&cid.hash)
                .await
                .expect("read test blob")
                .expect("test blob exists");
            fake_blossom.insert_blob(blob);
        }

        root_cid
    });

    let root_hash = hex::encode(root_cid.hash);
    let err = match rt
        .block_on(helper.collect_git_object_locations_async(&root_hash, root_cid.key.as_ref()))
    {
        Ok(_) => panic!("bad .git/objects key should fail the object tree load"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("Failed to resolve .git/objects")
            || err.to_string().contains("Failed to list objects directory")
            || err.to_string().contains("resolve .git/objects/info/packs")
            || err
                .to_string()
                .contains("required .git/objects directory while looking for packs"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_collect_git_pack_locations_scans_pack_dir_when_info_packs_missing() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let helper = create_test_helper().expect("helper");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let locations = rt.block_on(async {
        let store = helper.storage.store().clone();
        let tree = HashTree::new(HashTreeConfig::new(store).public());
        let pack_hash = "0123456789abcdef0123456789abcdef01234567";
        let pack_name = format!("pack-{pack_hash}.pack");
        let idx_name = format!("pack-{pack_hash}.idx");
        let (pack_cid, pack_size) = tree.put(b"pack bytes").await.expect("pack blob");
        let (idx_cid, idx_size) = tree.put(b"idx bytes").await.expect("idx blob");
        let pack_dir_cid = tree
            .put_directory(vec![
                DirEntry::from_cid(&pack_name, &pack_cid).with_size(pack_size),
                DirEntry::from_cid(&idx_name, &idx_cid).with_size(idx_size),
            ])
            .await
            .expect("pack dir");
        let missing_info_cid = Cid {
            hash: [0x42; 32],
            key: None,
        };
        let objects_cid = tree
            .put_directory(vec![
                DirEntry::from_cid("pack", &pack_dir_cid),
                DirEntry::from_cid("info", &missing_info_cid),
            ])
            .await
            .expect("objects dir");

        helper
            .collect_git_pack_locations_async(&tree, &objects_cid)
            .await
            .expect("collect pack locations")
    });

    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0].pack_name,
        "pack-0123456789abcdef0123456789abcdef01234567.pack"
    );
    assert_eq!(
        locations[0].idx_name,
        "pack-0123456789abcdef0123456789abcdef01234567.idx"
    );
}

#[test]
fn test_collect_git_pack_locations_rejects_unavailable_pack_directory() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let helper = create_test_helper().expect("helper");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let error = rt.block_on(async {
        let store = helper.storage.store().clone();
        let tree = HashTree::new(HashTreeConfig::new(store).public());
        let missing_pack_dir = Cid {
            hash: [0x43; 32],
            key: None,
        };
        let objects_cid = tree
            .put_directory(vec![DirEntry::from_cid("pack", &missing_pack_dir)])
            .await
            .expect("objects dir");

        helper
            .collect_git_pack_locations_async(&tree, &objects_cid)
            .await
            .expect_err("linked pack directory must not disappear as an empty pack set")
    });

    assert!(
        error.to_string().contains("required .git/objects/pack"),
        "unexpected error: {error:#}"
    );
}

#[test]
fn test_collect_git_pack_locations_retries_transient_pack_directory_miss() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let helper = create_test_helper().expect("helper");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let locations = rt.block_on(async {
        let inner = Arc::new(MemoryStore::new());
        let source_tree = HashTree::new(HashTreeConfig::new(Arc::clone(&inner)).public());
        let pack_name = "pack-0123456789abcdef0123456789abcdef01234567.pack";
        let (pack_cid, pack_size) = source_tree.put(b"pack bytes").await.expect("pack blob");
        let pack_dir_cid = source_tree
            .put_directory(vec![
                DirEntry::from_cid(pack_name, &pack_cid).with_size(pack_size)
            ])
            .await
            .expect("pack dir");
        let objects_cid = source_tree
            .put_directory(vec![DirEntry::from_cid("pack", &pack_dir_cid)])
            .await
            .expect("objects dir");
        let store = Arc::new(TransientMissingStore {
            inner,
            missing_hash: pack_dir_cid.hash,
            misses_remaining: std::sync::atomic::AtomicUsize::new(1),
        });
        let tree = HashTree::new(HashTreeConfig::new(store).public());

        helper
            .collect_git_pack_locations_async(&tree, &objects_cid)
            .await
            .expect("transient pack directory miss should be retried")
    });

    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0].pack_name,
        "pack-0123456789abcdef0123456789abcdef01234567.pack"
    );
}

#[test]
fn test_collect_git_pack_locations_rejects_announced_missing_pack() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let helper = create_test_helper().expect("helper");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let error = rt.block_on(async {
        let store = helper.storage.store().clone();
        let tree = HashTree::new(HashTreeConfig::new(store).public());
        let pack_name = "pack-0123456789abcdef0123456789abcdef01234567.pack";
        let pack_dir_cid = tree.put_directory(vec![]).await.expect("pack dir");
        let (info_packs_cid, info_packs_size) = tree
            .put(format!("P {pack_name}\n").as_bytes())
            .await
            .expect("info packs");
        let info_dir_cid = tree
            .put_directory(vec![
                DirEntry::from_cid("packs", &info_packs_cid).with_size(info_packs_size)
            ])
            .await
            .expect("info dir");
        let objects_cid = tree
            .put_directory(vec![
                DirEntry::from_cid("pack", &pack_dir_cid),
                DirEntry::from_cid("info", &info_dir_cid),
            ])
            .await
            .expect("objects dir");

        helper
            .collect_git_pack_locations_async(&tree, &objects_cid)
            .await
            .expect_err("announced pack must be present in the linked pack directory")
    });

    assert!(
        error.to_string().contains("announced unavailable pack"),
        "unexpected error: {error:#}"
    );
}

#[test]
fn test_git_pack_progress_formats_single_aggregate_line() {
    let total = 82 * 1024 * 1024;
    let loaded = 20 * 1024 * 1024;
    assert_eq!(
        RemoteHelper::format_git_pack_progress_line(GitPackProgressSnapshot {
            processed_packs: 3,
            total_packs: 5,
            loaded_pack_bytes: loaded,
            total_pack_bytes: total,
            current_pack: 4,
            phase: GIT_PACK_PHASE_DOWNLOADING,
            done: false,
            elapsed: std::time::Duration::from_secs(12),
        }),
        "  Loading git packs: 3/5 (20.0 MiB/82.0 MiB), downloading 4/5, 12s"
    );
    assert_eq!(
        RemoteHelper::format_git_pack_progress_line(GitPackProgressSnapshot {
            processed_packs: 5,
            total_packs: 5,
            loaded_pack_bytes: total,
            total_pack_bytes: total,
            current_pack: 5,
            phase: GIT_PACK_PHASE_IDLE,
            done: true,
            elapsed: std::time::Duration::from_secs(12),
        }),
        "  Loading git packs: 5/5 (82.0 MiB/82.0 MiB) done in 12.0s"
    );
}

#[test]
fn test_collect_git_object_locations_ignores_missing_info_subtree_for_loose_objects() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let helper = create_test_helper().expect("helper");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let (root_cid, oid) = rt.block_on(async {
        let store = helper.storage.store().clone();
        let tree = HashTree::new(HashTreeConfig::new(store).public());
        let oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let (object_cid, object_size) = tree
            .put(b"compressed loose git object")
            .await
            .expect("loose object");
        let prefix_cid = tree
            .put_directory(vec![
                DirEntry::from_cid(&oid[2..], &object_cid).with_size(object_size)
            ])
            .await
            .expect("loose prefix");
        let missing_info_cid = Cid {
            hash: [0x77; 32],
            key: None,
        };
        let objects_cid = tree
            .put_directory(vec![
                DirEntry::from_cid(&oid[..2], &prefix_cid),
                DirEntry::from_cid("info", &missing_info_cid),
            ])
            .await
            .expect("objects dir");
        let refs_cid = tree.put_directory(vec![]).await.expect("refs dir");
        let git_cid = tree
            .put_directory(vec![
                DirEntry::from_cid("objects", &objects_cid).with_link_type(LinkType::Dir),
                DirEntry::from_cid("refs", &refs_cid).with_link_type(LinkType::Dir),
            ])
            .await
            .expect(".git dir");
        let root_cid = tree
            .put_directory(vec![
                DirEntry::from_cid(".git", &git_cid).with_link_type(LinkType::Dir)
            ])
            .await
            .expect("root dir");

        (root_cid, oid)
    });

    let (_tree, fetch_tasks, pack_locations, _local_store) = rt
        .block_on(helper.collect_git_object_locations_async(&hex::encode(root_cid.hash), None))
        .expect("collect object locations");

    assert!(pack_locations.is_empty());
    assert_eq!(fetch_tasks.len(), 1);
    assert_eq!(fetch_tasks[0].oid, oid);
}

#[test]
fn test_collect_git_loose_objects_retries_transient_prefix_miss() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let helper = create_test_helper().expect("helper");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let locations = rt.block_on(async {
        let inner = Arc::new(MemoryStore::new());
        let source_tree = HashTree::new(HashTreeConfig::new(Arc::clone(&inner)).public());
        let oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (object_cid, object_size) = source_tree
            .put(b"compressed loose git object")
            .await
            .expect("loose object");
        let prefix_cid = source_tree
            .put_directory(vec![
                DirEntry::from_cid(&oid[2..], &object_cid).with_size(object_size)
            ])
            .await
            .expect("loose prefix");
        let objects_cid = source_tree
            .put_directory(vec![DirEntry::from_cid(&oid[..2], &prefix_cid)])
            .await
            .expect("objects dir");
        let store = Arc::new(TransientMissingStore {
            inner,
            missing_hash: prefix_cid.hash,
            misses_remaining: std::sync::atomic::AtomicUsize::new(1),
        });
        let tree = HashTree::new(HashTreeConfig::new(store).public());

        helper
            .collect_git_loose_object_locations_async(&tree, &objects_cid)
            .await
            .expect("transient loose prefix miss should be retried")
    });

    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].oid, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
}

fn write_test_config(home: &std::path::Path, blossom_url: &str, force_upload: bool) {
    write_test_config_for_servers(home, &[blossom_url], force_upload);
}

fn write_test_config_for_servers(
    home: &std::path::Path,
    blossom_urls: &[&str],
    force_upload: bool,
) {
    let config_dir = home.join(".hashtree");
    std::fs::create_dir_all(&config_dir).expect("create config dir");
    let servers = blossom_urls
        .iter()
        .map(|url| format!("\"{url}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let config = format!(
        r#"
[server]
enable_auth = false

[nostr]
relays = []
social_graph_crawl_depth = 0

[blossom]
read_servers = [{servers}]
write_servers = [{servers}]
force_upload = {force_upload}
"#
    );
    std::fs::write(config_dir.join("config.toml"), config).expect("write config");
}

#[test]
fn test_build_repo_viewer_url_uses_git_host() {
    assert_eq!(
        build_repo_viewer_url("npub1example/repo", None),
        "https://git.iris.to/#/npub1example/repo"
    );
}

#[test]
fn test_build_repo_viewer_url_preserves_link_key() {
    let url_secret = [0xab; 32];
    assert_eq!(
        build_repo_viewer_url(
            "npub1example/repo",
            Some(&hashtree_core::LinkKeyBytes::Legacy(url_secret))
        ),
        format!(
            "https://git.iris.to/#/npub1example/repo?k={}",
            "ab".repeat(32)
        )
    );
}

#[test]
fn test_capabilities() {
    let Some(helper) = create_test_helper() else {
        return;
    };

    let caps = helper.capabilities();
    assert!(caps.contains(&"fetch".to_string()));
    assert!(caps.contains(&"push".to_string()));
    assert!(caps.contains(&"option".to_string()));
    assert_eq!(caps.last(), Some(&String::new()));
}

#[test]
fn test_local_daemon_only_disables_helper_relay_retry() {
    assert!(should_retry_local_daemon_fetch_failure(true, false));
    assert!(!should_retry_local_daemon_fetch_failure(true, true));
    assert!(!should_retry_local_daemon_fetch_failure(false, false));
}

#[test]
fn test_handle_capabilities_command() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    let result = helper.handle_command("capabilities").unwrap();
    assert!(result.is_some());
    let caps = result.unwrap();
    assert!(caps.contains(&"fetch".to_string()));
    assert!(caps.contains(&"push".to_string()));
}

#[test]
fn test_handle_list_command() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let directory = TempDir::new().unwrap();
    let _data = EnvGuard::set("HTREE_DATA_DIR", directory.path().to_str().unwrap());
    let mut config = Config::default();
    config.storage.data_dir = directory.path().to_string_lossy().into_owned();
    config.server.bind_address = "127.0.0.1:1".to_string();
    config.nostr.relays.clear();
    config.blossom.servers.clear();
    config.blossom.read_servers.clear();
    config.blossom.write_servers.clear();
    let mut helper = create_test_helper_with_config(config).expect("helper");

    match helper.handle_command("list") {
        Ok(Some(lines)) => {
            assert_eq!(lines.last(), Some(&String::new()));
        }
        Ok(None) => panic!("list should return output lines"),
        Err(err) => {
            assert!(
                RemoteHelper::is_repo_unobserved_error(&err),
                "unexpected list error: {}",
                err
            );
        }
    }
}

#[test]
fn test_handle_list_for_push_command() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    // Local rebuild mode refuses force_upload, so keep it off here.
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let mut config = Config::default();
    config.blossom.force_upload = true;
    let Some(mut helper) = create_test_helper_with_config(config) else {
        return;
    };

    let result = helper.handle_command("list for-push").unwrap();
    assert!(result.is_some());
}

#[test]
fn test_unobserved_listing_does_not_skip_pre_push_remote_state_check() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = TempDir::new().expect("temporary home");
    let _home = HomeGuard::set(home.path());
    let directory = TempDir::new().expect("temporary store");
    let mut config = Config::default();
    config.storage.data_dir = directory.path().to_string_lossy().into_owned();
    config.server.bind_address = "127.0.0.1:1".to_string();
    config.nostr.relays.clear();
    config.blossom.servers.clear();
    config.blossom.read_servers.clear();
    config.blossom.write_servers.clear();
    let mut helper = create_test_helper_with_config(config).expect("helper");
    let listed = helper
        .handle_command("list for-push")
        .expect("an unobserved root can advertise no refs")
        .expect("ref advertisement");
    assert_eq!(listed, vec![String::new()]);

    // A quiet advertisement is not proof that the remote is still absent.
    // Any fresh remote read failure must stop an ordinary push before local work.
    helper.nostr.force_fetch_refs_error_for_test(
        "Repository root observation incomplete: relay disconnected",
    );
    helper.push_specs.push(PushSpec {
        src: "refs/heads/intentionally-missing".to_string(),
        dst: "refs/heads/master".to_string(),
        force: false,
    });
    let result = helper
        .execute_push()
        .expect("fresh remote failure must return rejection, not resolve local refs")
        .expect("push status");
    assert!(
        result
            .iter()
            .any(|line| line.contains("remote-state-unreadable")),
        "{result:?}"
    );
    assert!(helper
        .storage
        .list_refs()
        .expect("unchanged refs")
        .is_empty());
}

#[test]
fn test_for_push_allows_normal_push_to_replace_missing_remote_root() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    // Local rebuild tests set this variable while holding ENV_LOCK.
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let Some(mut helper) = create_test_helper() else {
        return;
    };
    helper
        .nostr
        .cache_root_for_test("test-repo", "42".repeat(32), None);
    let root_error = "Failed to download .git directory (424242424242): Download failed on all servers: https://upload.example returned 404 Not Found";
    helper.nostr.force_fetch_refs_error_for_test(root_error);
    helper.nostr.force_fetch_refs_error_for_test(root_error);

    let listed = helper
        .handle_command("list for-push")
        .expect("unreadable refs should be deferred until push specs")
        .expect("list for-push should still return an advertisement terminator");
    assert_eq!(listed, vec![String::new()]);

    helper.push_specs.push(PushSpec {
        src: "refs/heads/missing-root-repair-test".to_string(),
        dst: "refs/heads/master".to_string(),
        force: false,
    });

    let error = helper
        .execute_push()
        .expect_err("push should proceed past the missing remote root");
    assert!(
        error.to_string().contains("Failed to resolve ref"),
        "normal push should reach local ref resolution when only the published root is missing: {error}"
    );
}

#[test]
fn test_for_push_still_rejects_ambiguous_remote_read_failure() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    // Local rebuild tests set this variable while holding ENV_LOCK.
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let Some(mut helper) = create_test_helper() else {
        return;
    };
    helper.nostr.force_fetch_refs_error_for_test(
        "Failed to download .git directory (424242424242): Download failed on all servers: https://upload.example returned 404 Not Found",
    );
    helper
        .nostr
        .force_fetch_refs_error_for_test("Relay query timed out");
    helper
        .handle_command("list for-push")
        .expect("missing root should defer the decision until push");
    helper.push_specs.push(PushSpec {
        src: "HEAD".to_string(),
        dst: "refs/heads/master".to_string(),
        force: false,
    });

    let result = helper
        .execute_push()
        .expect("ambiguous read failure should be reported to git")
        .expect("push should return status lines");
    assert!(
        result
            .iter()
            .any(|line| line.contains("remote-state-unreadable")),
        "ambiguous read failure must not replace remote state: {result:?}"
    );
}

#[test]
fn test_for_push_reuploads_missing_cached_root_and_retries_ref_advertisement() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let _git_dir = EnvGuard::clear("GIT_DIR");
    let (home, repo, commits) = create_repo_with_linear_history(1);
    let master_sha = &commits[0];
    let _cwd = CwdGuard::set(repo.path());
    let source_data = TempDir::new().unwrap();
    let _data = EnvGuard::set("HTREE_DATA_DIR", source_data.path().to_str().unwrap());
    let _home_guard = HomeGuard::set(home.path());
    let fake_blossom = CountingBlossomServer::new();
    write_test_config(home.path(), fake_blossom.base_url(), false);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![fake_blossom.base_url().to_string()];
    config.blossom.write_servers = vec![fake_blossom.base_url().to_string()];

    let mut helper = create_signed_test_helper(config.clone());
    let objects = helper.list_objects_for_shas(&commits, &[]).unwrap();
    let contents = helper.read_git_objects_batch(&objects).unwrap();
    helper.storage.write_raw_objects_batch(&contents).unwrap();
    helper
        .storage
        .import_ref("refs/heads/master", master_sha)
        .unwrap();
    helper
        .storage
        .import_ref("HEAD", "ref: refs/heads/master")
        .unwrap();
    let root_cid = helper.storage.build_tree().unwrap();
    let root_hash = hex::encode(root_cid.hash);
    helper
        .nostr
        .cache_root_for_test("test-repo", root_hash.clone(), root_cid.key);
    helper.nostr.force_fetch_refs_error_for_test(format!(
        "Failed to download root hash {}: {} returned 404",
        &root_hash[..12],
        fake_blossom.base_url()
    ));
    let mut refs = HashMap::new();
    refs.insert("refs/heads/master".to_string(), master_sha.clone());
    helper
        .nostr
        .force_fetch_refs_success_for_test(refs, Some(root_hash.clone()), root_cid.key);

    assert!(!fake_blossom.has_blob(&root_cid.hash));
    let listed = helper
        .handle_command("list for-push")
        .expect("root 404 should repair from local cache")
        .expect("list for-push should return advertised refs");

    assert!(
        fake_blossom.has_blob(&root_cid.hash),
        "missing cached root should be reuploaded to Blossom"
    );
    assert!(fake_blossom
        .state
        .lock()
        .unwrap()
        .claims
        .contains(&helper.pubkey, &root_hash));
    assert!(
        listed.contains(&format!("{} refs/heads/master", master_sha)),
        "ref advertisement should be retried after reupload: {:?}",
        listed
    );

    // Confirm the advertised ref and commit can be recovered from the writer
    // by a reader with neither the publisher's blob cache nor its Git objects.
    let fresh_data = TempDir::new().unwrap();
    let _reader_data = EnvGuard::set("HTREE_DATA_DIR", fresh_data.path().to_str().unwrap());
    let fresh = TempDir::new().unwrap();
    assert!(git(fresh.path(), &["init", "-b", "master"])
        .status
        .success());
    let _reader_cwd = CwdGuard::set(fresh.path());
    let reader = create_test_helper_with_config(config).unwrap();
    assert!(reader
        .storage
        .store()
        .get_sync(&root_cid.hash)
        .unwrap()
        .is_none());
    let actual_refs = block_on_result(
        reader
            .nostr
            .fetch_refs_from_hashtree(&root_hash, root_cid.key.as_ref()),
    )
    .unwrap();
    assert_eq!(actual_refs.get("refs/heads/master"), Some(master_sha));
    block_on_result(reader.fetch_git_objects_to_local_git_async(&root_hash, root_cid.key.as_ref()))
        .unwrap();
    assert!(git(
        fresh.path(),
        &["update-ref", "refs/heads/master", master_sha]
    )
    .status
    .success());
    let cloned = TempDir::new().unwrap();
    let clone = git(
        fresh.path(),
        &["clone", "--no-local", ".", cloned.path().to_str().unwrap()],
    );
    assert!(
        clone.status.success(),
        "{}",
        String::from_utf8_lossy(&clone.stderr)
    );
    assert_eq!(
        std::fs::read(cloned.path().join("file-00.txt")).unwrap(),
        b"file 0\n"
    );
    assert!(git(cloned.path(), &["fsck", "--strict", "--full"])
        .status
        .success());
}

#[test]
fn test_handle_option_command() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    let result = helper.handle_command("option verbosity 1").unwrap();
    assert!(result.is_some());
    let lines = result.unwrap();
    assert!(lines.contains(&"ok".to_string()));
}

#[test]
fn test_object_format_option_with_and_without_value() {
    let home = TempDir::new().unwrap();
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = HomeGuard::set(home.path());
    let mut helper = create_test_helper().expect("test helper");
    for option in ["option object-format", "option object-format true"] {
        helper.advertise_object_format = false;
        assert_eq!(helper.handle_command(option).unwrap().unwrap(), ["ok"]);
        assert!(helper.advertise_object_format);
    }
    assert_eq!(
        helper
            .handle_command("option object-format unknown")
            .unwrap()
            .unwrap(),
        ["unsupported"]
    );
}

#[test]
fn test_handle_unknown_command() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    let result = helper.handle_command("unknown-command").unwrap();
    assert!(result.is_none());
}

#[test]
fn test_handle_empty_line_exits() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    assert!(!helper.should_exit());
    let _ = helper.handle_command("").unwrap();
    assert!(helper.should_exit());
}

#[test]
fn test_queue_fetch() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    let result = helper
        .handle_command("fetch abc123def456 refs/heads/main")
        .unwrap();
    assert!(result.is_none());

    assert_eq!(helper.fetch_specs.len(), 1);
    assert_eq!(helper.fetch_specs[0].sha, "abc123def456");
    assert_eq!(helper.fetch_specs[0].name, "refs/heads/main");
}

#[test]
fn test_queue_multiple_fetches() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    helper
        .handle_command("fetch abc123 refs/heads/main")
        .unwrap();
    helper
        .handle_command("fetch def456 refs/heads/feature")
        .unwrap();

    assert_eq!(helper.fetch_specs.len(), 2);
}

#[test]
fn test_queue_fetch_invalid() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    let result = helper.handle_command("fetch abc123");
    assert!(result.is_err());
}

#[test]
fn test_queue_push() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    let result = helper
        .handle_command("push refs/heads/main:refs/heads/main")
        .unwrap();
    assert!(result.is_none());

    assert_eq!(helper.push_specs.len(), 1);
    assert_eq!(helper.push_specs[0].src, "refs/heads/main");
    assert_eq!(helper.push_specs[0].dst, "refs/heads/main");
    assert!(!helper.push_specs[0].force);
}

#[test]
fn test_queue_force_push() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    helper
        .handle_command("push +refs/heads/main:refs/heads/main")
        .unwrap();

    assert_eq!(helper.push_specs.len(), 1);
    assert!(helper.push_specs[0].force);
}

#[test]
fn test_queue_delete_push() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    helper
        .handle_command("push :refs/heads/old-branch")
        .unwrap();

    assert_eq!(helper.push_specs.len(), 1);
    assert_eq!(helper.push_specs[0].src, "");
    assert_eq!(helper.push_specs[0].dst, "refs/heads/old-branch");
}

#[test]
fn test_queue_push_invalid() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    let result = helper.handle_command("push refs/heads/main");
    assert!(result.is_err());
}

#[test]
fn test_push_spec_parsing() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    helper.queue_push("src:dst").unwrap();
    assert_eq!(helper.push_specs[0].src, "src");
    assert_eq!(helper.push_specs[0].dst, "dst");
    assert!(!helper.push_specs[0].force);

    helper.push_specs.clear();

    helper.queue_push("+src:dst").unwrap();
    assert!(helper.push_specs[0].force);
    assert_eq!(helper.push_specs[0].src, "src");

    helper.push_specs.clear();

    helper.queue_push(":dst").unwrap();
    assert_eq!(helper.push_specs[0].src, "");
    assert_eq!(helper.push_specs[0].dst, "dst");
}

#[test]
fn test_fetch_spec_parsing() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    helper
        .queue_fetch("abc123def456789 refs/heads/main")
        .unwrap();

    assert_eq!(helper.fetch_specs[0].sha, "abc123def456789");
    assert_eq!(helper.fetch_specs[0].name, "refs/heads/main");
}

#[test]
fn test_fetch_spec_with_tag() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    helper.queue_fetch("abc123 refs/tags/v1.0.0").unwrap();
    assert_eq!(helper.fetch_specs[0].name, "refs/tags/v1.0.0");
}

#[test]
fn test_should_exit_initially_false() {
    let Some(helper) = create_test_helper() else {
        return;
    };

    assert!(!helper.should_exit());
}

#[test]
fn test_get_hashtree_data_dir() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let data_dir = TempDir::new().expect("data dir");
    let _data_env = EnvGuard::set(
        "HTREE_DATA_DIR",
        data_dir.path().to_str().expect("utf-8 temp path"),
    );

    let dir = get_hashtree_data_dir();

    assert_eq!(dir, data_dir.path());
}

#[test]
fn test_command_parsing_with_spaces() {
    let Some(mut helper) = create_test_helper() else {
        return;
    };

    let result = helper.handle_command("option verbosity 1").unwrap();
    assert!(result.is_some());
}

#[test]
fn test_list_clears_remote_refs() {
    let mut config = Config::default();
    config.nostr.relays.clear();
    let Some(mut helper) = create_test_helper_with_config(config) else {
        return;
    };

    helper
        .remote_refs
        .insert("refs/heads/old".to_string(), "abc".to_string());

    let _ = helper.handle_command("list");
    assert!(helper.remote_refs.is_empty());
}

#[test]
fn test_classify_merge_base_result_code_zero_is_ancestor() {
    let result = RemoteHelper::classify_merge_base_result(Some(0), b"");
    assert_eq!(result, AncestorCheck::Ancestor);
}

#[test]
fn test_classify_merge_base_result_code_one_is_not_ancestor() {
    let result = RemoteHelper::classify_merge_base_result(Some(1), b"");
    assert_eq!(result, AncestorCheck::NotAncestor);
}

#[test]
fn test_classify_merge_base_result_other_code_is_error() {
    let result = RemoteHelper::classify_merge_base_result(Some(2), b"fatal: bad object");
    match result {
        AncestorCheck::Unknown(reason) => {
            assert!(reason.contains("exit code 2"));
            assert!(reason.contains("fatal: bad object"));
        }
        _ => panic!("Expected Unknown result"),
    }
}

#[test]
fn test_classify_merge_base_result_missing_exit_code_is_error() {
    let result = RemoteHelper::classify_merge_base_result(None, b"terminated by signal");
    match result {
        AncestorCheck::Unknown(reason) => {
            assert!(reason.contains("no exit code"));
            assert!(reason.contains("terminated by signal"));
        }
        _ => panic!("Expected Unknown result"),
    }
}

#[test]
fn test_queue_hash_if_new_counts_unique_hashes_when_queued() {
    let mut queue = Vec::new();
    let mut queued = HashSet::new();
    let hash_a = [0x11; 32];
    let hash_b = [0x22; 32];

    assert!(queue_hash_if_new(&mut queue, &mut queued, hash_a, None));
    assert!(!queue_hash_if_new(
        &mut queue,
        &mut queued,
        hash_a,
        Some([0x33; 32].into())
    ));
    assert!(queue_hash_if_new(
        &mut queue,
        &mut queued,
        hash_b,
        Some([0x44; 32].into())
    ));

    assert_eq!(queue.len(), 2);
    assert_eq!(queued.len(), 2);
    assert_eq!(queue[0], (hash_a, None));
    assert_eq!(queue[1], (hash_b, Some([0x44; 32].into())));
}

#[test]
fn test_list_objects_for_shas_excludes_shared_history() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (home, repo, base_sha, master_sha, dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home_guard = HomeGuard::set(home.path());
    let _cwd_guard = CwdGuard::set(repo.path());

    let helper = create_test_helper().expect("helper");
    let full = helper
        .list_objects_for_shas(std::slice::from_ref(&dev_sha), &[])
        .expect("list full objects");
    let exclusive = helper
        .list_objects_for_shas(
            std::slice::from_ref(&dev_sha),
            std::slice::from_ref(&master_sha),
        )
        .expect("list exclusive objects");

    assert!(full.contains(&base_sha));
    assert!(full.contains(&dev_sha));
    assert!(exclusive.contains(&dev_sha));
    assert!(
        !exclusive.contains(&base_sha),
        "shared base history should be excluded"
    );
    assert!(
        exclusive.len() < full.len(),
        "excluding pushed history should reduce preserved-object count"
    );
}

#[test]
fn test_import_preserved_remote_objects_from_local_git_uses_exclusive_history() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (home, repo, _base_sha, master_sha, dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home_guard = HomeGuard::set(home.path());
    let _cwd_guard = CwdGuard::set(repo.path());

    let mut helper = create_test_helper().expect("helper");
    helper.push_specs.push(PushSpec {
        src: "master".to_string(),
        dst: "refs/heads/master".to_string(),
        force: false,
    });

    let exclusive = helper
        .list_objects_for_shas(
            std::slice::from_ref(&dev_sha),
            std::slice::from_ref(&master_sha),
        )
        .expect("list exclusive objects");

    let imported = helper
        .import_preserved_remote_objects_from_local_git(&[(
            "refs/heads/dev".to_string(),
            dev_sha.clone(),
        )])
        .expect("import preserved objects");

    assert!(imported, "local git should satisfy preserved ref import");
    assert_eq!(
        helper.storage.object_count().expect("object count"),
        exclusive.len()
    );
}

#[test]
fn test_failed_ordinary_push_listing_preserves_refs() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _, master, _) = create_repo_with_diverged_master_and_dev();
    let _home = HomeGuard::set(home.path());
    let _cwd = CwdGuard::set(repo.path());
    let _git_dir = EnvGuard::clear("GIT_DIR");
    let _mode = EnvGuard::clear("HTREE_GIT_REBUILD_FROM_LOCAL");
    let mut helper = create_test_helper().unwrap();
    helper
        .storage
        .import_ref("refs/heads/master", &master)
        .unwrap();
    helper
        .storage
        .import_ref("HEAD", "ref: refs/heads/dev")
        .unwrap();
    let before = helper.storage.list_refs().unwrap();
    let error = helper
        .push_objects(&"2".repeat(40), "refs/heads/master", false, None)
        .unwrap_err();
    assert_eq!(helper.storage.list_refs().unwrap(), before);
    assert!(
        error.to_string().contains("Failed to list objects"),
        "{error:#}"
    );
}

#[test]
fn test_push_objects_skips_exact_remote_tip_without_local_tree_rebuild() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (home, repo, _base_sha, master_sha, _dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home_guard = HomeGuard::set(home.path());
    let _cwd_guard = CwdGuard::set(repo.path());

    let mut helper = create_test_helper().expect("helper");
    helper
        .storage
        .import_ref("refs/tags/v0.1.0", &master_sha)
        .expect("import preserved tag ref");

    helper
        .push_objects(&master_sha, "refs/heads/master", false, Some(&master_sha))
        .expect("exact no-op push should succeed");

    assert_eq!(
        helper.storage.object_count().expect("object count"),
        0,
        "no-op push should not import local git objects just to rebuild an unchanged tree"
    );
    assert!(
        !helper
            .storage
            .has_ref("refs/heads/master")
            .expect("branch ref presence"),
        "no-op push should leave the in-memory tree untouched"
    );
}

#[test]
fn test_checkpoint_push_import_selection_keeps_current_tree_but_skips_old_history() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (home, repo, base_sha, master_sha, _dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home_guard = HomeGuard::set(home.path());
    let _cwd_guard = CwdGuard::set(repo.path());

    let helper = create_test_helper().expect("helper");
    let full = helper
        .list_objects_for_shas(std::slice::from_ref(&master_sha), &[])
        .expect("list full objects");
    let checkpoint_covered: HashSet<String> = full.iter().cloned().collect();
    let current_tree =
        RemoteHelper::current_tree_object_ids(&master_sha).expect("current tree object ids");

    let selected = helper
        .select_objects_to_import_for_push(&master_sha, &full, &checkpoint_covered, false)
        .expect("select import objects");
    let selected: HashSet<String> = selected.into_iter().collect();

    assert!(
        current_tree.iter().all(|oid| selected.contains(oid)),
        "current checkout tree objects are needed to build the hashtree view"
    );
    assert!(
        !selected.contains(&base_sha),
        "old history covered by the checkpoint pack should not be imported as loose helper state"
    );
    assert!(
        selected.len() < full.len(),
        "checkpoint import should be smaller than the full history"
    );
}

#[test]
fn test_new_tag_push_uses_existing_remote_branch_as_delta_base() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (home, repo, _base_sha, master_sha, _dev_sha) = create_repo_with_diverged_master_and_dev();
    let _home_guard = HomeGuard::set(home.path());
    let _cwd_guard = CwdGuard::set(repo.path());

    assert!(git(repo.path(), &["tag", "-a", "v1.0.0", "-m", "release"])
        .status
        .success());
    let tag_sha =
        String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "refs/tags/v1.0.0"]).stdout)
            .trim()
            .to_string();

    let mut helper = create_test_helper().expect("helper");
    helper
        .remote_refs
        .insert("refs/heads/master".to_string(), master_sha.clone());

    let delta_base = helper
        .delta_base_for_push(&tag_sha, false, None)
        .expect("new tag should reuse existing remote branch as delta base");
    assert_eq!(delta_base, master_sha);

    let objects = helper
        .list_objects_for_shas(
            std::slice::from_ref(&tag_sha),
            std::slice::from_ref(&delta_base),
        )
        .expect("list tag delta objects");
    assert_eq!(
        objects,
        vec![tag_sha],
        "annotated tag push should not relist the whole repository when its target is already remote"
    );
}

#[test]
fn test_pack_backed_delta_import_keeps_current_tree_objects() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (home, repo, base_sha, master_sha) = create_repo_with_large_base_and_small_increment();
    let _home_guard = HomeGuard::set(home.path());
    let _cwd_guard = CwdGuard::set(repo.path());

    let helper = create_test_helper().expect("helper");
    let delta = helper
        .list_objects_for_shas(
            std::slice::from_ref(&master_sha),
            std::slice::from_ref(&base_sha),
        )
        .expect("list delta objects");
    let current_tree =
        RemoteHelper::current_tree_object_ids(&master_sha).expect("current tree object ids");
    let current_tree_trees =
        RemoteHelper::current_tree_tree_object_ids(&master_sha).expect("current tree tree ids");

    let selected_without_pack = helper
        .select_objects_to_import_for_push(&master_sha, &delta, &HashSet::new(), false)
        .expect("select delta import objects");
    let selected_without_pack: HashSet<String> = selected_without_pack.into_iter().collect();
    assert!(
        !current_tree
            .iter()
            .all(|oid| selected_without_pack.contains(oid)),
        "fixture should have current tree objects outside the commit delta"
    );

    let selected_with_pack = helper
        .select_objects_to_import_for_push(&master_sha, &delta, &HashSet::new(), true)
        .expect("select pack-backed import objects");
    let selected_with_pack: HashSet<String> = selected_with_pack.into_iter().collect();
    assert!(
        current_tree_trees
            .iter()
            .all(|oid| selected_with_pack.contains(oid)),
        "pack-backed delta merge should import current tree objects needed for the browsable tree"
    );

    let delta_set: HashSet<String> = delta.iter().cloned().collect();
    let unchanged_current_blobs = current_tree
        .difference(&current_tree_trees)
        .filter(|oid| !delta_set.contains(*oid))
        .collect::<Vec<_>>();
    assert!(
        !unchanged_current_blobs.is_empty(),
        "fixture should have unchanged current blobs already covered by the base pack"
    );
    assert!(
        unchanged_current_blobs
            .iter()
            .all(|oid| !selected_with_pack.contains(*oid)),
        "pack-backed delta merge should not re-import unchanged pack-covered blobs as loose objects"
    );

    let inherited_pack_covered =
        RemoteHelper::inherited_pack_covered_imported_tree_candidates(&master_sha, &delta)
            .expect("pack-covered imported tree ids");
    assert!(
        current_tree_trees
            .iter()
            .filter(|oid| !delta_set.contains(*oid))
            .all(|oid| inherited_pack_covered.contains(oid)),
        "unchanged tree objects imported for view building should be marked pack-covered"
    );
    assert!(
        inherited_pack_covered
            .iter()
            .all(|oid| !delta_set.contains(oid)),
        "new delta tree objects must still be written as loose objects when no new pack is built"
    );
}

#[test]
fn test_git_pack_checkpoint_generation_is_deterministic() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (_home, repo, base_sha, _master_sha, _dev_sha) = create_repo_with_diverged_master_and_dev();
    let _cwd_guard = CwdGuard::set(repo.path());

    let first = RemoteHelper::generate_git_pack_checkpoint(&base_sha, None)
        .expect("generate first checkpoint pack");
    assert!(
        git(repo.path(), &["repack", "-ad", "--depth=1", "--window=1"])
            .status
            .success(),
        "local repack should succeed"
    );
    let second = RemoteHelper::generate_git_pack_checkpoint(&base_sha, None)
        .expect("generate second checkpoint pack");

    assert_eq!(
        first.keys().collect::<Vec<_>>(),
        second.keys().collect::<Vec<_>>(),
        "checkpoint pack filenames should converge for the same tip"
    );
    assert_eq!(
        first, second,
        "checkpoint pack bytes should converge for the same tip"
    );
}

#[test]
fn test_git_pack_checkpoint_builds_inside_object_directory() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (_home, repo, base_sha, _master_sha, _dev_sha) = create_repo_with_diverged_master_and_dev();
    let _cwd_guard = CwdGuard::set(repo.path());
    let objects_dir = repo
        .path()
        .join(".git/objects")
        .canonicalize()
        .expect("objects directory");

    // git pack-objects renames its temporary pack from the object directory
    // into place, which fails across filesystems.
    let temp_dir = RemoteHelper::create_pack_temp_dir().expect("create pack temp dir");
    let temp_path = temp_dir
        .path()
        .canonicalize()
        .expect("pack temp dir exists");
    assert_eq!(temp_path.parent(), Some(objects_dir.as_path()));
    drop(temp_dir);
    assert!(
        !temp_path.exists(),
        "pack temp dir should be removed on drop"
    );

    let packs = RemoteHelper::generate_git_pack_checkpoint(&base_sha, None)
        .expect("generate checkpoint pack");
    assert_eq!(
        packs.len(),
        2,
        "checkpoint should hold one pack and its index"
    );
    let leftovers: Vec<_> = std::fs::read_dir(&objects_dir)
        .expect("read objects directory")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("tmp_"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temporary pack directory should be removed: {leftovers:?}"
    );
}

#[test]
fn test_git_pack_checkpoint_plans_incremental_chain() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (_home, repo, shas) = create_repo_with_linear_history(6);
    let _cwd_guard = CwdGuard::set(repo.path());
    let head = shas.last().expect("head sha");

    let total_objects =
        RemoteHelper::reachable_git_object_count(head).expect("count current reachable objects");
    let plan = RemoteHelper::plan_git_pack_checkpoint(head, total_objects, None, 3, 0, false)
        .expect("plan checkpoint")
        .expect("checkpoint should be planned");

    assert!(
        plan.packs.len() >= 3,
        "linear history should produce several checkpoint pack ranges"
    );
    for pair in plan.packs.windows(2) {
        assert_eq!(
            pair[1].exclude_tip.as_deref(),
            Some(pair[0].tip.as_str()),
            "each checkpoint pack should exclude the previous checkpoint tip"
        );
    }
    let unique_tips = plan
        .packs
        .iter()
        .map(|pack| pack.tip.as_str())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        unique_tips.len(),
        plan.packs.len(),
        "duplicate checkpoint tips should be collapsed"
    );
}

#[test]
fn test_underfull_initial_push_gets_single_head_checkpoint_pack() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (_home, repo, shas) = create_repo_with_linear_history(3);
    let _cwd_guard = CwdGuard::set(repo.path());
    let head = shas.last().expect("head sha");

    let total_objects =
        RemoteHelper::reachable_git_object_count(head).expect("count current reachable objects");
    let plan = RemoteHelper::plan_git_pack_checkpoint(
        head,
        total_objects,
        None,
        total_objects + 100,
        total_objects,
        false,
    )
    .expect("plan checkpoint")
    .expect("underfull initial push should get a head pack");

    assert_eq!(plan.packs.len(), 1);
    assert_eq!(plan.packs[0].tip, *head);
    assert_eq!(plan.packs[0].exclude_tip, None);
    assert!(
        plan.covered_objects.contains(head),
        "head commit should be covered by the underfull initial pack"
    );
}

#[test]
fn test_underfull_initial_push_skips_pack_when_it_increases_bytes() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let _min_objects = EnvGuard::set(GIT_PACK_CHECKPOINT_MIN_OBJECTS_ENV, "4096");
    let _underfull_min = EnvGuard::set(GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS_ENV, "1");
    let (home, repo, shas) = create_repo_with_linear_history(3);
    let _home_guard = HomeGuard::set(home.path());
    let _cwd_guard = CwdGuard::set(repo.path());
    let head = shas.last().expect("head sha");

    let helper = create_test_helper().expect("helper");
    let total_objects =
        RemoteHelper::reachable_git_object_count(head).expect("count current reachable objects");
    let covered = helper
        .prepare_git_pack_checkpoint(head, total_objects, None, false)
        .expect("prepare checkpoint");

    assert!(
        covered.is_none(),
        "underfull pack should be skipped when pack+idx is larger than loose Git content"
    );
}

#[test]
fn test_underfull_initial_push_keeps_pack_when_it_saves_bytes() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let _min_objects = EnvGuard::set(GIT_PACK_CHECKPOINT_MIN_OBJECTS_ENV, "4096");
    let _underfull_min = EnvGuard::set(GIT_PACK_CHECKPOINT_UNDERFULL_MIN_OBJECTS_ENV, "1");
    let (home, repo, shas) = create_repo_with_rewritten_text_history(20, 4096);
    let _home_guard = HomeGuard::set(home.path());
    let _cwd_guard = CwdGuard::set(repo.path());
    let head = shas.last().expect("head sha");

    let helper = create_test_helper().expect("helper");
    let total_objects =
        RemoteHelper::reachable_git_object_count(head).expect("count current reachable objects");
    let covered = helper
        .prepare_git_pack_checkpoint(head, total_objects, None, false)
        .expect("prepare checkpoint")
        .expect("underfull pack should save compressed loose upload bytes");

    assert!(
        covered.contains(head),
        "head commit should remain covered when the underfull pack saves bytes"
    );
}

#[test]
fn test_underfull_delta_push_gets_single_tail_checkpoint_pack() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (home, repo, base_sha, master_sha) = create_repo_with_large_base_and_small_increment();
    let _home_guard = HomeGuard::set(home.path());
    let _cwd_guard = CwdGuard::set(repo.path());
    let helper = create_test_helper().expect("helper");

    let delta = helper
        .list_objects_for_shas(
            std::slice::from_ref(&master_sha),
            std::slice::from_ref(&base_sha),
        )
        .expect("list delta objects");
    let total_objects = RemoteHelper::reachable_git_object_count(&master_sha)
        .expect("count current reachable objects");
    let plan = RemoteHelper::plan_git_pack_checkpoint(
        &master_sha,
        delta.len(),
        Some(&base_sha),
        total_objects + 100,
        delta.len(),
        false,
    )
    .expect("plan checkpoint")
    .expect("underfull delta push should get a head tail pack");

    assert_eq!(plan.packs.len(), 1);
    assert_eq!(plan.packs[0].tip, master_sha);
    assert_eq!(
        plan.packs[0].exclude_tip.as_deref(),
        Some(base_sha.as_str())
    );
    assert!(
        delta.iter().all(|oid| plan.covered_objects.contains(oid)),
        "tail pack should cover the pushed delta objects"
    );
    assert!(
        !plan.covered_objects.contains(&base_sha),
        "tail pack should not claim the excluded base commit"
    );
}

#[test]
fn test_delta_tail_pack_import_selection_keeps_base_blobs_out() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (home, repo, base_sha, master_sha) = create_repo_with_large_base_and_small_increment();
    let _home_guard = HomeGuard::set(home.path());
    let _cwd_guard = CwdGuard::set(repo.path());

    let helper = create_test_helper().expect("helper");
    let delta = helper
        .list_objects_for_shas(
            std::slice::from_ref(&master_sha),
            std::slice::from_ref(&base_sha),
        )
        .expect("list delta objects");
    let delta_set: HashSet<String> = delta.iter().cloned().collect();
    let current_tree =
        RemoteHelper::current_tree_object_ids(&master_sha).expect("current tree object ids");
    let current_tree_trees =
        RemoteHelper::current_tree_tree_object_ids(&master_sha).expect("current tree tree ids");

    let selected = helper
        .select_objects_to_import_for_push(&master_sha, &delta, &delta_set, true)
        .expect("select tail-pack import objects");
    let selected: HashSet<String> = selected.into_iter().collect();

    assert!(
        current_tree_trees.iter().all(|oid| selected.contains(oid)),
        "tree objects are still needed to build the browsable tree"
    );
    assert!(
        current_tree
            .intersection(&delta_set)
            .all(|oid| selected.contains(oid)),
        "current delta blobs covered by the tail pack still need local content for the working tree"
    );

    let unchanged_current_blobs = current_tree
        .difference(&current_tree_trees)
        .filter(|oid| !delta_set.contains(*oid))
        .collect::<Vec<_>>();
    assert!(
        !unchanged_current_blobs.is_empty(),
        "fixture should have unchanged current blobs already covered by the base pack"
    );
    assert!(
        unchanged_current_blobs
            .iter()
            .all(|oid| !selected.contains(*oid)),
        "tail-pack delta merge should not re-import unchanged base blobs as loose objects"
    );
}

#[test]
fn test_git_pack_checkpoint_delta_pack_excludes_previous_tip() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (_home, repo, shas) = create_repo_with_linear_history(3);
    let _cwd_guard = CwdGuard::set(repo.path());
    let base_sha = &shas[0];
    let head_sha = shas.last().expect("head sha");

    let pack_files = RemoteHelper::generate_git_pack_checkpoint(head_sha, Some(base_sha))
        .expect("generate delta checkpoint pack");
    let pack_dir = TempDir::new().expect("temp pack dir");
    let idx_name = pack_files
        .keys()
        .find(|name| name.ends_with(".idx"))
        .cloned()
        .expect("idx file");
    for (name, bytes) in pack_files {
        std::fs::write(pack_dir.path().join(name), bytes).expect("write pack file");
    }

    let idx_path = pack_dir.path().join(idx_name);
    let verify = Command::new("git")
        .args(["verify-pack", "-v"])
        .arg(&idx_path)
        .output()
        .expect("run git verify-pack");
    assert!(
        verify.status.success(),
        "git verify-pack failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let verify_output = String::from_utf8_lossy(&verify.stdout);
    assert!(
        !verify_output.contains(base_sha),
        "delta checkpoint pack should not contain objects reachable from the previous checkpoint"
    );
    assert!(
        verify_output.contains(head_sha),
        "delta checkpoint pack should contain the new checkpoint tip"
    );
}

#[test]
fn test_git_pack_checkpoint_rebuilds_chain_without_tail_when_base_root_has_no_pack() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (_home, repo, base_sha, master_sha) = create_repo_with_large_base_and_small_increment();
    let _cwd_guard = CwdGuard::set(repo.path());

    let total_objects = RemoteHelper::reachable_git_object_count(&master_sha)
        .expect("count current reachable objects");
    let interval = 10;
    assert!(
        total_objects >= interval,
        "fixture should exceed checkpoint threshold"
    );

    let skipped =
        RemoteHelper::plan_git_pack_checkpoint(&master_sha, 1, Some(&base_sha), interval, 0, false)
            .expect("plan checkpoint without force");
    assert!(
        skipped.is_none(),
        "small increment in the same bucket should not normally rebuild a checkpoint"
    );

    let rebuilt =
        RemoteHelper::plan_git_pack_checkpoint(&master_sha, 1, Some(&base_sha), interval, 0, true)
            .expect("plan rebuilt checkpoint")
            .expect("missing base checkpoint should rebuild deterministic checkpoints");
    assert!(
        rebuilt
            .packs
            .iter()
            .all(|pack| pack.tip.as_str() != master_sha.as_str()),
        "rebuilding a missing base checkpoint should not add a current-tip tail pack"
    );
    assert!(
        !rebuilt.covered_objects.contains(&master_sha),
        "current commit should remain in the loose frontier unless it is a deterministic checkpoint boundary"
    );
}

#[test]
fn test_git_pack_checkpoint_skips_bucket_without_new_boundary_tip() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let (_home, repo, base_sha, master_sha) = create_repo_with_large_base_and_small_increment();
    let _cwd_guard = CwdGuard::set(repo.path());

    let skipped =
        RemoteHelper::plan_git_pack_checkpoint(&master_sha, 1, Some(&base_sha), 6, 0, false)
            .expect("plan checkpoint");
    assert!(
        skipped.is_none(),
        "a bucket increase should not publish a duplicate checkpoint pack when no newer commit boundary is below the target object count"
    );
}

#[test]
fn test_git_pack_checkpoint_ignores_untracked_gitignored_files() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let repo = TempDir::new().expect("temp repo");
    assert!(git(repo.path(), &["init", "-b", "master"]).status.success());
    assert!(
        git(repo.path(), &["config", "user.email", "test@example.com"])
            .status
            .success()
    );
    assert!(git(repo.path(), &["config", "user.name", "Test User"])
        .status
        .success());

    std::fs::write(repo.path().join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(repo.path().join("tracked.txt"), "tracked\n").unwrap();
    assert!(git(repo.path(), &["add", ".gitignore", "tracked.txt"])
        .status
        .success());
    assert!(git(repo.path(), &["commit", "-m", "Tracked files"])
        .status
        .success());

    std::fs::write(repo.path().join("ignored.txt"), "ignored and untracked\n").unwrap();
    let status = git(repo.path(), &["status", "--ignored", "--short"]);
    assert!(status.status.success());
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("!! ignored.txt"),
        "fixture should have an ignored untracked file"
    );

    let ignored_oid_output = git(repo.path(), &["hash-object", "ignored.txt"]);
    assert!(ignored_oid_output.status.success());
    let ignored_oid = String::from_utf8_lossy(&ignored_oid_output.stdout)
        .trim()
        .to_string();
    let head_sha = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    let _cwd_guard = CwdGuard::set(repo.path());
    let pack_files = RemoteHelper::generate_git_pack_checkpoint(&head_sha, None)
        .expect("generate checkpoint pack");
    let pack_dir = TempDir::new().expect("temp pack dir");
    let idx_name = pack_files
        .keys()
        .find(|name| name.ends_with(".idx"))
        .cloned()
        .expect("idx file");
    for (name, bytes) in pack_files {
        std::fs::write(pack_dir.path().join(name), bytes).expect("write pack file");
    }

    let idx_path = pack_dir.path().join(idx_name);
    let verify = Command::new("git")
        .args(["verify-pack", "-v"])
        .arg(&idx_path)
        .output()
        .expect("run git verify-pack");
    assert!(
        verify.status.success(),
        "git verify-pack failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&verify.stdout).contains(&ignored_oid),
        "ignored untracked file blob should not be in checkpoint pack"
    );
}

#[test]
fn test_git_commit_graph_creates_verified_split_chain_without_mutating_local_objects() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let repo = TempDir::new().expect("temp repo");
    assert!(git(repo.path(), &["init", "-q", "-b", "main"])
        .status
        .success());
    assert!(git(
        repo.path(),
        &["config", "user.email", "test@example.invalid"]
    )
    .status
    .success());
    assert!(git(repo.path(), &["config", "user.name", "Test User"])
        .status
        .success());
    assert!(git(repo.path(), &["config", "commit.gpgsign", "false"])
        .status
        .success());

    for i in 0..18 {
        std::fs::write(repo.path().join("file.txt"), format!("rev {i}\n")).expect("write fixture");
        assert!(git(repo.path(), &["add", "file.txt"]).status.success());
        assert!(git(repo.path(), &["commit", "-qm", &format!("commit {i}")])
            .status
            .success());
    }
    let tip1 = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    assert!(git(repo.path(), &["tag", "-a", "v1", "-m", "release v1"])
        .status
        .success());
    let tag_oid = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "v1"]).stdout)
        .trim()
        .to_string();
    let tree_oid = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD^{tree}"]).stdout)
        .trim()
        .to_string();

    // Write a pre-existing local commit-graph inside `.git/objects/info` to verify
    // we neither mutate it nor accidentally chain onto it during initial generation.
    assert!(git(
        repo.path(),
        &["commit-graph", "write", "--reachable", "--split"]
    )
    .status
    .success());
    let local_cg_dir = repo.path().join(".git/objects/info/commit-graphs");
    let local_chain_before =
        std::fs::read(local_cg_dir.join("commit-graph-chain")).expect("local chain before");

    let _cwd = CwdGuard::set(repo.path());

    let peeled = RemoteHelper::peel_local_commit_tips(&[
        tag_oid.clone(),
        tree_oid.clone(),
        "0000000000000000000000000000000000000000".to_string(),
    ])
    .expect("peel commit tips");
    assert_eq!(peeled, vec![tip1.clone()]);

    assert!(git(
        repo.path(),
        &["tag", "-a", "v-nested", "-m", "nested", &tag_oid]
    )
    .status
    .success());
    let nested_tag_oid =
        String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "refs/tags/v-nested"]).stdout)
            .trim()
            .to_string();
    let peeled_tags = RemoteHelper::peel_local_tag_targets(&[
        tip1.clone(),
        tag_oid.clone(),
        nested_tag_oid.clone(),
        "0000000000000000000000000000000000000000".to_string(),
    ])
    .expect("peel local tag targets");
    assert_eq!(peeled_tags.get(&tag_oid), Some(&tip1));
    assert_eq!(peeled_tags.get(&nested_tag_oid), Some(&tip1));
    assert!(!peeled_tags.contains_key(&tip1));
    assert!(RemoteHelper::reachable_commits_at_least(&peeled, 16).unwrap());
    assert!(!RemoteHelper::reachable_commits_at_least(&peeled, 19).unwrap());

    let base_files =
        RemoteHelper::generate_git_commit_graph(&peeled, &std::collections::BTreeMap::new())
            .expect("generate base split commit-graph");
    let base_chain: Vec<String> = String::from_utf8(
        base_files
            .get("commit-graph-chain")
            .expect("base chain")
            .clone(),
    )
    .unwrap()
    .lines()
    .map(str::trim)
    .filter(|l| !l.is_empty())
    .map(str::to_string)
    .collect();
    assert_eq!(base_chain.len(), 1);
    let base_layer_name = format!("graph-{}.graph", base_chain[0]);
    let base_layer_bytes = base_files
        .get(&base_layer_name)
        .expect("base layer present")
        .clone();
    assert_eq!(&base_layer_bytes[..4], b"CGPH");

    // Local repo's own commit-graph must remain untouched.
    assert_eq!(
        std::fs::read(local_cg_dir.join("commit-graph-chain")).expect("local chain after"),
        local_chain_before
    );

    // Add 2 more commits and generate an incremental split update on top of base_files.
    for i in 18..20 {
        std::fs::write(repo.path().join("file.txt"), format!("rev {i}\n")).expect("write fixture");
        assert!(git(repo.path(), &["add", "file.txt"]).status.success());
        assert!(git(repo.path(), &["commit", "-qm", &format!("commit {i}")])
            .status
            .success());
    }
    let tip2 = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let updated_files =
        RemoteHelper::generate_git_commit_graph(&[tip2], &base_files).expect("split update");
    let updated_chain: Vec<String> = String::from_utf8(
        updated_files
            .get("commit-graph-chain")
            .expect("updated chain")
            .clone(),
    )
    .unwrap()
    .lines()
    .map(str::trim)
    .filter(|l| !l.is_empty())
    .map(str::to_string)
    .collect();
    assert_eq!(
        updated_chain.len(),
        2,
        "incremental push should append a small split layer"
    );
    assert_eq!(
        updated_chain[0], base_chain[0],
        "base layer hash must remain unchanged"
    );
    assert_eq!(
        updated_files.get(&base_layer_name),
        Some(&base_layer_bytes),
        "base layer bytes must remain byte-for-byte identical"
    );

    // Verify the generated 2-layer split commit-graph passes `git commit-graph verify`.
    let verify_dir = TempDir::new().expect("verify dir");
    let verify_graphs = verify_dir.path().join("info/commit-graphs");
    std::fs::create_dir_all(&verify_graphs).unwrap();
    for (name, bytes) in &updated_files {
        std::fs::write(verify_graphs.join(name), bytes).unwrap();
    }
    let status = Command::new("git")
        .args(["commit-graph", "verify"])
        .env("GIT_OBJECT_DIRECTORY", verify_dir.path())
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            repo.path().join(".git/objects"),
        )
        .status()
        .expect("run git commit-graph verify");
    assert!(
        status.success(),
        "git commit-graph verify should succeed on split chain"
    );
}

#[test]
fn test_git_pack_install_streams_pack_and_index_files() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let source_repo = TempDir::new().expect("source repo");
    assert!(git(source_repo.path(), &["init", "-b", "master"])
        .status
        .success());
    assert!(git(
        source_repo.path(),
        &["config", "user.email", "t@example.com"]
    )
    .status
    .success());
    assert!(git(source_repo.path(), &["config", "user.name", "Test"])
        .status
        .success());
    std::fs::write(source_repo.path().join("payload.bin"), vec![b'x'; 8192]).unwrap();
    assert!(git(source_repo.path(), &["add", "."]).status.success());
    assert!(git(source_repo.path(), &["commit", "-m", "pack test"])
        .status
        .success());
    let head_sha = String::from_utf8(git(source_repo.path(), &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    let packs = {
        let _src_cwd = CwdGuard::set(source_repo.path());
        RemoteHelper::generate_git_pack_checkpoint(&head_sha, None).expect("generate real pack")
    };
    let (pack_name, pack_bytes) = packs
        .iter()
        .find(|(name, _)| name.ends_with(".pack"))
        .expect("pack file");
    let (idx_name, idx_bytes) = packs
        .iter()
        .find(|(name, _)| name.ends_with(".idx"))
        .expect("idx file");

    let repo = TempDir::new().expect("temp repo");
    assert!(git(repo.path(), &["init", "-b", "master"]).status.success());
    let _cwd_guard = CwdGuard::set(repo.path());

    let helper = create_test_helper().expect("helper");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store).public().with_chunk_size(97));
    let (pack_cid, pack_size) = rt
        .block_on(tree.put(pack_bytes))
        .expect("write test pack to tree");
    let (idx_cid, idx_size) = rt
        .block_on(tree.put(b"tampered remote idx bytes"))
        .expect("write fake idx to tree");

    let locations = vec![GitPackLocation {
        pack_name: pack_name.clone(),
        pack_cid,
        pack_size,
        idx_name: idx_name.clone(),
        idx_cid: Some(idx_cid),
        idx_size: Some(idx_size),
    }];

    let installed = rt
        .block_on(helper.install_git_pack_files_async(&tree, &locations))
        .expect("install verified git pack files");

    assert_eq!(installed, 1);
    assert_eq!(
        std::fs::read(repo.path().join(".git/objects/pack").join(pack_name)).unwrap(),
        *pack_bytes
    );
    // The installed .idx must be locally generated by `git index-pack`, never the tampered remote .idx.
    assert_eq!(
        std::fs::read(repo.path().join(".git/objects/pack").join(idx_name)).unwrap(),
        *idx_bytes
    );

    // Corrupt pack must be rejected and leave no files installed in `.git/objects/pack`.
    let mut bad_pack = pack_bytes.clone();
    bad_pack[16] ^= 0xFF;
    let (bad_cid, bad_size) = rt
        .block_on(tree.put(&bad_pack))
        .expect("write corrupt pack");
    let bad_pack_name = "pack-0123456789abcdef0123456789abcdef01234567.pack".to_string();
    let bad_idx_name = "pack-0123456789abcdef0123456789abcdef01234567.idx".to_string();
    let bad_locations = vec![GitPackLocation {
        pack_name: bad_pack_name.clone(),
        pack_cid: bad_cid,
        pack_size: bad_size,
        idx_name: bad_idx_name.clone(),
        idx_cid: None,
        idx_size: None,
    }];
    assert!(
        rt.block_on(helper.install_git_pack_files_async(&tree, &bad_locations))
            .is_err(),
        "corrupt pack must be rejected by git index-pack"
    );
    assert!(!repo
        .path()
        .join(".git/objects/pack")
        .join(&bad_pack_name)
        .exists());
    assert!(!repo
        .path()
        .join(".git/objects/pack")
        .join(&bad_idx_name)
        .exists());
}

#[test]
fn test_git_pack_install_retries_a_transient_missing_chunk() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let repo = TempDir::new().expect("temp repo");
    assert!(git(repo.path(), &["init", "-b", "master"]).status.success());
    let _cwd_guard = CwdGuard::set(repo.path());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let pack_bytes = (0..5000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let inner = Arc::new(MemoryStore::new());
    let source_tree = HashTree::new(
        HashTreeConfig::new(Arc::clone(&inner))
            .public()
            .with_chunk_size(97),
    );
    let (pack_cid, pack_size) = rt
        .block_on(source_tree.put(&pack_bytes))
        .expect("write test pack to tree");
    let missing_hash = rt
        .block_on(collect_hashes(&source_tree, &pack_cid, 32))
        .expect("collect pack hashes")
        .into_iter()
        .find(|hash| hash != &pack_cid.hash)
        .expect("chunked pack has a leaf hash");
    let store = Arc::new(TransientMissingStore {
        inner: Arc::clone(&inner),
        missing_hash,
        misses_remaining: std::sync::atomic::AtomicUsize::new(1),
    });
    let tree = HashTree::new(HashTreeConfig::new(store));

    let pack_hash = "1123456789abcdef0123456789abcdef01234567";
    let pack_name = format!("pack-{pack_hash}.pack");
    let destination = repo.path().join(".git/objects/pack").join(&pack_name);
    let written = rt
        .block_on(RemoteHelper::stream_git_pack_file(
            &tree,
            &pack_cid,
            &destination,
            pack_name,
            Some(pack_size),
            None,
        ))
        .expect("transiently missing chunk should be retried");

    assert_eq!(written, pack_size);
    assert_eq!(std::fs::read(destination).unwrap(), pack_bytes);

    let unavailable_store = Arc::new(TransientMissingStore {
        inner,
        missing_hash,
        misses_remaining: std::sync::atomic::AtomicUsize::new(GIT_PACK_STREAM_MAX_ATTEMPTS),
    });
    let unavailable_tree = HashTree::new(HashTreeConfig::new(unavailable_store));
    let unavailable_name = format!("pack-{pack_hash}-unavailable.pack");
    let unavailable_destination = repo
        .path()
        .join(".git/objects/pack")
        .join(&unavailable_name);
    let error = rt
        .block_on(RemoteHelper::stream_git_pack_file(
            &unavailable_tree,
            &pack_cid,
            &unavailable_destination,
            unavailable_name,
            Some(pack_size),
            None,
        ))
        .expect_err("permanently missing chunk must fail within the attempt bound");
    assert!(
        error
            .to_string()
            .contains("remained unavailable after 3 attempts"),
        "unexpected terminal error: {error:#}"
    );
    assert!(!unavailable_destination.exists());
    assert!(std::fs::read_dir(unavailable_destination.parent().unwrap())
        .unwrap()
        .all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")));
}

#[test]
fn test_push_claims_all_cached_hashes_through_plain_bud02() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let fake_blossom = CountingBlossomServer::without_upload_extensions();
    write_test_config(home.path(), fake_blossom.base_url(), true);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![fake_blossom.base_url().to_string()];
    config.blossom.write_servers = vec![fake_blossom.base_url().to_string()];

    let helper = create_signed_test_helper(config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let (new_cid, new_hashes) = rt.block_on(async {
        let new_store = helper.storage.store().clone();
        let new_tree = HashTree::new(HashTreeConfig::new(new_store.clone()).public());
        let mut entries = Vec::new();
        for idx in 0..48 {
            let body = format!("unchanged small blob {idx:02}\n{}", "x".repeat(128));
            let (cid, size) = new_tree
                .put_file(body.as_bytes())
                .await
                .expect("write new file");
            entries.push(DirEntry::from_cid(format!("file-{idx:02}.txt"), &cid).with_size(size));
        }
        let new_cid = new_tree
            .put_directory(entries)
            .await
            .expect("write new directory");
        let new_hashes = collect_hashes(&new_tree, &new_cid, 32)
            .await
            .expect("collect new hashes");

        for hash in &new_hashes {
            let data = new_store
                .get(hash)
                .await
                .expect("read new blob")
                .expect("new blob exists");
            fake_blossom.insert_blob(data);
        }

        (new_cid, new_hashes)
    });

    let result = helper.push_to_file_servers(&hex::encode(new_cid.hash), new_cid.key.as_ref());

    assert!(
        result.failed.is_empty(),
        "signed BUD-02 writes must claim existing cache entries: {:?}",
        result.failed
    );
    assert_eq!(
        fake_blossom.get_upload_request_count(),
        new_hashes.len(),
        "plain BUD-02 writer should receive every cached input"
    );
    assert_eq!(fake_blossom.get_upload_check_request_count(), 1);
    let state = fake_blossom.state.lock().unwrap();
    for hash in &new_hashes {
        assert!(
            state.claims.contains(&helper.pubkey, &hex::encode(hash)),
            "new writer must retain {hash:?}"
        );
    }
}

#[test]
fn test_push_reuses_old_subtrees_stored_by_another_author() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let fake_blossom = CountingBlossomServer::new();
    write_test_config(home.path(), fake_blossom.base_url(), true);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![fake_blossom.base_url().to_string()];
    config.blossom.write_servers = vec![fake_blossom.base_url().to_string()];

    let helper = create_signed_test_helper(config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let (old_cid, new_cid, new_hashes) = rt.block_on(async {
        let store = helper.storage.store().clone();
        let tree = HashTree::new(HashTreeConfig::new(store.clone()).public());

        let mut old_entries = Vec::new();
        for idx in 0..64 {
            let content = format!("old-file-{idx:02}-{}", "x".repeat(64));
            let (file_cid, file_size) = tree
                .put_file(content.as_bytes())
                .await
                .expect("write old file");
            old_entries.push(
                DirEntry::from_cid(format!("file-{idx:02}.txt"), &file_cid).with_size(file_size),
            );
        }

        let old_cid = tree
            .put_directory(old_entries.clone())
            .await
            .expect("write old directory");
        let old_hashes = collect_hashes(&tree, &old_cid, 32)
            .await
            .expect("collect old hashes");

        let blossom = hashtree_blossom::BlossomClient::new_empty(nostr::Keys::generate())
            .with_servers(vec![fake_blossom.base_url().to_string()]);
        for hash in &old_hashes {
            let data = store
                .get(hash)
                .await
                .expect("read old blob")
                .expect("old blob exists");
            blossom.upload(&data).await.expect("upload old blob");
        }

        let (new_file_cid, new_file_size) =
            tree.put_file(b"new file").await.expect("write new file");
        let mut new_entries = old_entries;
        new_entries.push(DirEntry::from_cid("new.txt", &new_file_cid).with_size(new_file_size));
        let new_cid = tree
            .put_directory(new_entries)
            .await
            .expect("write new directory");

        let new_hashes = collect_hashes(&tree, &new_cid, 32)
            .await
            .expect("collect required hashes");
        (old_cid, new_cid, new_hashes)
    });

    let result = helper.push_to_file_servers(&hex::encode(new_cid.hash), None);

    assert!(
        result.failed.is_empty(),
        "diff upload should succeed when old tree is already on blossom: {:?}",
        result.failed
    );
    assert_eq!(
        fake_blossom.get_request_count(),
        0,
        "push diff should not need GET requests when old tree is already local"
    );
    let state = fake_blossom.state.lock().unwrap();
    for hash in &new_hashes {
        assert!(state.blobs.contains_key(&hex::encode(hash)));
    }
    assert!(state
        .claims
        .contains(&helper.pubkey, &hex::encode(new_cid.hash)));
    assert!(
        !state
            .claims
            .contains(&helper.pubkey, &hex::encode(old_cid.hash)),
        "the obsolete root is outside the new closure"
    );
}

#[test]
fn test_push_reuses_children_without_reuploading_obsolete_root() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let fake_blossom = CountingBlossomServer::new();
    write_test_config(home.path(), fake_blossom.base_url(), true);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![fake_blossom.base_url().to_string()];
    config.blossom.write_servers = vec![fake_blossom.base_url().to_string()];

    let helper = create_signed_test_helper(config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let (old_cid, new_cid, new_hashes) = rt.block_on(async {
        let store = helper.storage.store().clone();
        let tree = HashTree::new(HashTreeConfig::new(store.clone()).public());

        let mut old_entries = Vec::new();
        for idx in 0..64 {
            let content = format!("old-file-{idx:02}-{}", "x".repeat(64));
            let (file_cid, file_size) = tree
                .put_file(content.as_bytes())
                .await
                .expect("write old file");
            old_entries.push(
                DirEntry::from_cid(format!("file-{idx:02}.txt"), &file_cid).with_size(file_size),
            );
        }

        let old_cid = tree
            .put_directory(old_entries.clone())
            .await
            .expect("write old directory");
        let old_hashes = collect_hashes(&tree, &old_cid, 32)
            .await
            .expect("collect old hashes");

        for hash in &old_hashes {
            if hash == &old_cid.hash {
                continue;
            }
            let data = store
                .get(hash)
                .await
                .expect("read old blob")
                .expect("old blob exists");
            fake_blossom.insert_blob(data);
        }

        let (new_file_cid, new_file_size) =
            tree.put_file(b"new file").await.expect("write new file");
        let mut new_entries = old_entries;
        new_entries.push(DirEntry::from_cid("new.txt", &new_file_cid).with_size(new_file_size));
        let new_cid = tree
            .put_directory(new_entries)
            .await
            .expect("write new directory");

        let new_hashes = collect_hashes(&tree, &new_cid, 32)
            .await
            .expect("collect required hashes");
        (old_cid, new_cid, new_hashes)
    });

    let result = helper.push_to_file_servers(&hex::encode(new_cid.hash), None);

    assert!(
        result.failed.is_empty(),
        "diff upload should succeed when reusable old children are on Blossom: {:?}",
        result.failed
    );
    let state = fake_blossom.state.lock().unwrap();
    for hash in &new_hashes {
        assert!(state.blobs.contains_key(&hex::encode(hash)));
    }
    assert!(state
        .claims
        .contains(&helper.pubkey, &hex::encode(new_cid.hash)));
    assert!(
        !state
            .claims
            .contains(&helper.pubkey, &hex::encode(old_cid.hash)),
        "the obsolete root is outside the new closure"
    );
}

#[test]
fn test_force_upload_submits_new_tree_without_inventory() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let fake_blossom = CountingBlossomServer::new();
    write_test_config(home.path(), fake_blossom.base_url(), true);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![fake_blossom.base_url().to_string()];
    config.blossom.write_servers = vec![fake_blossom.base_url().to_string()];
    config.blossom.force_upload = true;

    let helper = create_signed_test_helper(config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let new_cid = rt.block_on(async {
        let store = helper.storage.store().clone();
        let tree = HashTree::new(HashTreeConfig::new(store).public());

        let (old_file_cid, old_file_size) = tree
            .put_file(b"old file kept in the new tree")
            .await
            .expect("write old file");
        let old_entries =
            vec![DirEntry::from_cid("shared.txt", &old_file_cid).with_size(old_file_size)];
        let (new_file_cid, new_file_size) =
            tree.put_file(b"new file").await.expect("write new file");
        let mut new_entries = old_entries;
        new_entries.push(DirEntry::from_cid("new.txt", &new_file_cid).with_size(new_file_size));
        tree.put_directory(new_entries)
            .await
            .expect("write new directory")
    });

    let result = helper.push_to_file_servers(&hex::encode(new_cid.hash), None);

    assert!(
        result.failed.is_empty(),
        "force upload should succeed without old-tree probes: {:?}",
        result.failed
    );
    assert_eq!(
        fake_blossom.get_upload_check_request_count(),
        0,
        "force upload should send the new tree directly"
    );
}

#[test]
fn test_push_uses_one_complete_writer_when_optional_replica_refuses() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let server_a = CountingBlossomServer::failing_uploads();
    let server_b = CountingBlossomServer::new();
    write_test_config_for_servers(
        home.path(),
        &[server_a.base_url(), server_b.base_url()],
        false,
    );

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![
        server_a.base_url().to_string(),
        server_b.base_url().to_string(),
    ];
    config.blossom.write_servers = vec![
        server_a.base_url().to_string(),
        server_b.base_url().to_string(),
    ];

    let helper = create_signed_test_helper(config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let (root_cid, required) = rt.block_on(async {
        let tree = HashTree::new(HashTreeConfig::new(helper.storage.store().clone()).public());
        let (child, size) = tree
            .put_file(b"retained by the second writer")
            .await
            .unwrap();
        let root = tree
            .put_directory(vec![DirEntry::from_cid("child", &child).with_size(size)])
            .await
            .unwrap();
        let required = collect_hashes(&tree, &root, 32).await.unwrap();
        assert!(required.len() >= 2);
        (root, required)
    });

    let result = helper.push_to_file_servers(&hex::encode(root_cid.hash), None);
    assert_eq!(result.succeeded, vec![server_b.base_url().to_string()]);
    assert!(!result.degraded);
    let state = server_b.state.lock().unwrap();
    for hash in required {
        assert!(state.claims.contains(&helper.pubkey, &hex::encode(hash)));
    }
    drop(state);
    assert!(
        server_a.get_batch_upload_request_count() > 0
            || server_b.get_batch_upload_request_count() > 0,
        "multi-server ordinary writes should preserve the binary batch upload path"
    );
    assert_eq!(
        server_b.get_upload_request_count(),
        0,
        "the complete writer supports binary batches"
    );
}

#[test]
fn test_separate_writers_cannot_combine_partial_archives() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = TempDir::new().unwrap();
    let _home = HomeGuard::set(home.path());
    let first = CountingBlossomServer::new();
    let second = CountingBlossomServer::new();
    write_test_config_for_servers(home.path(), &[first.base_url(), second.base_url()], false);
    let mut config = Config::default();
    config.nostr.relays.clear();
    config.blossom.write_servers = vec![first.base_url().into(), second.base_url().into()];
    config.blossom.read_servers = config.blossom.write_servers.clone();
    let helper = create_signed_test_helper(config);
    let (root, left, right) = block_on_result(async {
        let tree = HashTree::new(HashTreeConfig::new(helper.storage.store().clone()).public());
        let (left, left_size) = tree.put_file(b"left hand file").await?;
        let (right, right_size) = tree.put_file(b"right hand file").await?;
        let root = tree
            .put_directory(vec![
                DirEntry::from_cid("left", &left).with_size(left_size),
                DirEntry::from_cid("right", &right).with_size(right_size),
            ])
            .await?;
        Ok((root, left, right))
    })
    .unwrap();
    for (server, child) in [(&first, left), (&second, right)] {
        for hash in [root.hash, child.hash] {
            let data =
                block_on_result(async { Ok(helper.storage.store().get(&hash).await?.unwrap()) })
                    .unwrap();
            server.insert_blob(data);
        }
        server.state.lock().unwrap().fail_uploads = true;
    }

    let result = helper.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    assert_eq!(result.failed.len(), 2);
    assert!(result.succeeded.is_empty());
    assert!(super::push::ensure_blossom_publish_ready(&result).is_err());
}

#[test]
fn test_push_to_file_servers_splits_edge_rejected_batch_body() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let _batch_target = EnvGuard::set("HTREE_GIT_BATCH_UPLOAD_TARGET_BYTES", "16777216");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let fake_blossom = CountingBlossomServer::with_max_batch_body_bytes(2048);
    write_test_config(home.path(), fake_blossom.base_url(), false);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![fake_blossom.base_url().to_string()];
    config.blossom.write_servers = vec![fake_blossom.base_url().to_string()];

    let helper = create_signed_test_helper(config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let (root_cid, hashes) = rt.block_on(async {
        let store = helper.storage.store().clone();
        let tree = HashTree::new(HashTreeConfig::new(store).public());
        let mut entries = Vec::new();
        for index in 0..6 {
            let data = vec![index as u8; 512];
            let (file_cid, file_size) = tree.put_file(&data).await.expect("write file");
            entries.push(
                DirEntry::from_cid(format!("file-{index}.bin"), &file_cid).with_size(file_size),
            );
        }
        let root_cid = tree.put_directory(entries).await.expect("write root");
        let hashes = collect_hashes(&tree, &root_cid, 32)
            .await
            .expect("collect hashes");
        (root_cid, hashes)
    });

    let result = helper.push_to_file_servers(&hex::encode(root_cid.hash), None);

    assert!(
        result.failed.is_empty(),
        "adaptive split should upload through an edge body-size failure: {:?}",
        result.failed
    );
    assert!(
        fake_blossom.get_batch_upload_request_count() > 1,
        "the first oversized batch should be retried as smaller batch requests"
    );
    assert_eq!(
        fake_blossom.get_upload_request_count(),
        0,
        "batch-capable servers should not fall back to per-blob PUTs"
    );
    for hash in hashes {
        assert!(
            fake_blossom.has_blob(&hash),
            "missing {}",
            hex::encode(hash)
        );
    }
}

#[test]
fn test_push_to_file_servers_retries_transient_batch_before_split() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let _batch_target = EnvGuard::set("HTREE_GIT_BATCH_UPLOAD_TARGET_BYTES", "16777216");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let fake_blossom = CountingBlossomServer::with_transient_batch_upload_failures(1);
    write_test_config(home.path(), fake_blossom.base_url(), false);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![fake_blossom.base_url().to_string()];
    config.blossom.write_servers = vec![fake_blossom.base_url().to_string()];

    let helper = create_signed_test_helper(config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let (root_cid, hashes) = rt.block_on(async {
        let store = helper.storage.store().clone();
        let tree = HashTree::new(HashTreeConfig::new(store).public());
        let mut entries = Vec::new();
        for index in 0..6 {
            let data = vec![index as u8; 512];
            let (file_cid, file_size) = tree.put_file(&data).await.expect("write file");
            entries.push(
                DirEntry::from_cid(format!("file-{index}.bin"), &file_cid).with_size(file_size),
            );
        }
        let root_cid = tree.put_directory(entries).await.expect("write root");
        let hashes = collect_hashes(&tree, &root_cid, 32)
            .await
            .expect("collect hashes");
        (root_cid, hashes)
    });

    let result = helper.push_to_file_servers(&hex::encode(root_cid.hash), None);

    assert!(
        result.failed.is_empty(),
        "transient batch failure should recover without splitting: {:?}",
        result.failed
    );
    assert_eq!(
        fake_blossom.get_batch_upload_request_count(),
        2,
        "one transient edge failure should retry the original batch once, not split it"
    );
    assert_eq!(
        fake_blossom.get_upload_request_count(),
        0,
        "batch-capable transient recovery should not fall back to per-blob PUTs"
    );
    for hash in hashes {
        assert!(
            fake_blossom.has_blob(&hash),
            "missing {}",
            hex::encode(hash)
        );
    }
}

#[test]
fn test_push_to_file_servers_respects_blob_link_type_for_tree_shaped_leaf() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let fake_blossom = CountingBlossomServer::new();
    write_test_config(home.path(), fake_blossom.base_url(), false);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![fake_blossom.base_url().to_string()];
    config.blossom.write_servers = vec![fake_blossom.base_url().to_string()];

    let helper = create_signed_test_helper(config);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let (root_cid, leaf_hash, missing_child) = rt.block_on(async {
        let store = helper.storage.store().clone();
        let tree = HashTree::new(HashTreeConfig::new(store.clone()).public());
        let missing_child = [0x7bu8; 32];
        let tree_shaped_leaf = hashtree_core::encode_tree_node(&hashtree_core::TreeNode::dir(
            vec![Link::new(missing_child)
                .with_name("missing")
                .with_size(5)
                .with_link_type(LinkType::Blob)],
        ))
        .expect("encode synthetic tree-shaped blob");
        let leaf_hash = tree
            .put_blob(&tree_shaped_leaf)
            .await
            .expect("write raw leaf");
        let root_cid = tree
            .put_directory(vec![DirEntry::new("ambiguous.bin", leaf_hash)
                .with_size(tree_shaped_leaf.len() as u64)
                .with_link_type(LinkType::Blob)])
            .await
            .expect("write root");
        (root_cid, leaf_hash, missing_child)
    });

    let result = helper.push_to_file_servers(&hex::encode(root_cid.hash), None);

    assert!(
        result.failed.is_empty(),
        "blob leaf that looks like a tree node must not enqueue missing children: {:?}",
        result.failed
    );
    assert!(fake_blossom.has_blob(&root_cid.hash));
    assert!(fake_blossom.has_blob(&leaf_hash));
    assert!(
        !fake_blossom.has_blob(&missing_child),
        "missing child from raw blob payload should not be traversed"
    );
}

fn repository_directory_with_file(helper: &RemoteHelper, payload: &[u8]) -> (Cid, Cid) {
    block_on_result(async {
        let tree = HashTree::new(HashTreeConfig::new(helper.storage.store().clone()).public());
        let (file, size) = tree.put_file(payload).await?;
        let root = tree
            .put_directory(vec![DirEntry::from_cid("note.txt", &file).with_size(size)])
            .await?;
        Ok((root, file))
    })
    .expect("write repository fixture")
}

#[test]
fn test_push_to_file_servers_reports_degraded_local_only_upload() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let failing_server_a = CountingBlossomServer::failing_uploads();
    let failing_server_b = CountingBlossomServer::failing_uploads();
    write_test_config_for_servers(
        home.path(),
        &[failing_server_a.base_url(), failing_server_b.base_url()],
        false,
    );

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![
        failing_server_a.base_url().to_string(),
        failing_server_b.base_url().to_string(),
    ];
    config.blossom.write_servers = vec![
        failing_server_a.base_url().to_string(),
        failing_server_b.base_url().to_string(),
    ];

    let helper = create_signed_test_helper(config);
    let (root_cid, file) =
        repository_directory_with_file(&helper, b"new root can publish from local store only");

    let result = helper.push_to_file_servers(&hex::encode(root_cid.hash), None);

    assert!(
        result.local_complete,
        "local store should still be a complete availability source"
    );
    assert!(
        result.degraded,
        "all write server failures should be reported as degraded replication"
    );
    let mut actual_failed = result.failed.clone();
    actual_failed.sort();
    let mut expected_failed = vec![
        failing_server_a.base_url().to_string(),
        failing_server_b.base_url().to_string(),
    ];
    expected_failed.sort();
    assert_eq!(actual_failed, expected_failed);
    assert!(result.succeeded.is_empty());
    for server in [&failing_server_a, &failing_server_b] {
        assert!(!server.has_blob(&root_cid.hash));
        assert!(!server.has_blob(&file.hash));
    }
}

#[test]
fn test_blossom_publish_gate_rejects_degraded_upload() {
    let result = crate::nostr_client::BlossomResult {
        configured: vec!["http://127.0.0.1:1".to_string()],
        succeeded: vec![],
        failed: vec!["http://127.0.0.1:1".to_string()],
        local_complete: true,
        degraded: true,
    };

    let err = super::push::ensure_blossom_publish_ready(&result).expect_err("degraded upload");

    assert!(
        err.to_string().contains("not publishing root"),
        "degraded remote replication must block root publication: {err}"
    );
}

#[test]
fn test_blossom_publish_gate_accepts_complete_upload() {
    let result = crate::nostr_client::BlossomResult {
        configured: vec!["http://127.0.0.1:1".to_string()],
        succeeded: vec!["http://127.0.0.1:1".to_string()],
        failed: vec![],
        local_complete: true,
        degraded: false,
    };

    super::push::ensure_blossom_publish_ready(&result).expect("complete upload can publish");
}

#[test]
fn test_confirmed_writer_has_readable_root() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let server = CountingBlossomServer::new();
    write_test_config(home.path(), server.base_url(), false);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![server.base_url().to_string()];
    config.blossom.write_servers = vec![server.base_url().to_string()];

    let helper = create_signed_test_helper(config);
    let (root_cid, file) =
        repository_directory_with_file(&helper, b"root must be visible before publishing");
    let root_hash = hex::encode(root_cid.hash);

    let result = helper.push_to_file_servers(&root_hash, None);
    super::push::ensure_blossom_publish_ready(&result).expect("upload complete");
    assert_eq!(result.succeeded, vec![server.base_url().to_string()]);
    assert!(server.has_blob(&root_cid.hash));
    assert!(server.has_blob(&file.hash));

    assert!(
        server.get_head_request_count() > 0,
        "root visibility gate should probe the write server"
    );
}

#[test]
fn test_writer_with_owner_rows_but_unreadable_root_cannot_publish() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let server = CountingBlossomServer::new();
    server.state.lock().unwrap().hide_head = true;
    write_test_config(home.path(), server.base_url(), false);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![server.base_url().to_string()];
    config.blossom.write_servers = vec![server.base_url().to_string()];

    let helper = create_signed_test_helper(config);
    let (root, file) =
        repository_directory_with_file(&helper, b"owner lists the root but HEAD cannot read it");
    let result = helper.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    for cid in [&root, &file] {
        assert!(server
            .state
            .lock()
            .unwrap()
            .claims
            .contains(&helper.pubkey, &hex::encode(cid.hash)));
    }
    assert!(result.local_complete);
    assert!(server.get_head_request_count() > 0);
    assert!(result.succeeded.is_empty());
    assert!(super::push::ensure_blossom_publish_ready(&result).is_err());
}

#[test]
fn test_push_rejects_literal_repository_root_before_writing() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let server = CountingBlossomServer::new();
    write_test_config(home.path(), server.base_url(), false);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![server.base_url().to_string()];
    config.blossom.write_servers = vec![server.base_url().to_string()];
    let helper = create_signed_test_helper(config);
    let (_, file) = repository_directory_with_file(&helper, b"a literal file is not a directory");
    let result = helper.push_to_file_servers(&hex::encode(file.hash), file.key.as_ref());
    assert!(!result.local_complete);
    assert!(result.succeeded.is_empty());
    assert!(super::push::ensure_blossom_publish_ready(&result).is_err());
    assert_eq!(server.get_upload_request_count(), 0);
    assert_eq!(server.get_batch_upload_request_count(), 0);
}

#[test]
fn test_repo_unobserved_error_classifier() {
    let missing = anyhow::Error::new(crate::nostr_client::RootNotObserved {
        repo_name: "bench".to_string(),
        author: "test publisher".to_string(),
    })
    .context("load existing refs");
    assert!(RemoteHelper::is_repo_unobserved_error(&missing));

    let timeout = anyhow::anyhow!("relay query timed out");
    assert!(!RemoteHelper::is_repo_unobserved_error(&timeout));
    let incomplete =
        anyhow::anyhow!("Repository root observation incomplete: index read timed out");
    assert!(!RemoteHelper::is_repo_unobserved_error(&incomplete));
    let text =
        anyhow::anyhow!("No repository root observed for 'bench' by test publisher during lookup");
    assert!(!RemoteHelper::is_repo_unobserved_error(&text));
}

#[test]
fn test_git_tree_walk_concurrency_defaults_and_caps_env() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let _clear = EnvGuard::clear("HTREE_GIT_TREE_WALK_CONCURRENCY");
    assert_eq!(
        git_tree_walk_concurrency(),
        DEFAULT_GIT_TREE_WALK_CONCURRENCY
    );

    {
        let _set = EnvGuard::set("HTREE_GIT_TREE_WALK_CONCURRENCY", "12");
        assert_eq!(git_tree_walk_concurrency(), 12);
    }

    let _set = EnvGuard::set("HTREE_GIT_TREE_WALK_CONCURRENCY", "999");
    assert_eq!(git_tree_walk_concurrency(), MAX_GIT_TREE_WALK_CONCURRENCY);
}

#[test]
fn test_git_object_download_concurrency_defaults_and_caps_env() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let _clear = EnvGuard::clear("HTREE_GIT_OBJECT_DOWNLOAD_CONCURRENCY");
    let direct = vec!["https://upload.example".to_string()];
    let multi = vec![
        "https://cdn.example".to_string(),
        "https://upload.example".to_string(),
    ];
    let local_first = vec![
        "http://127.0.0.1:8080".to_string(),
        "https://cdn.example".to_string(),
    ];

    assert_eq!(
        git_object_download_concurrency_for_read_servers(&direct),
        DEFAULT_DIRECT_GIT_OBJECT_DOWNLOAD_CONCURRENCY
    );
    assert_eq!(
        git_object_download_concurrency_for_read_servers(&multi),
        DEFAULT_GIT_OBJECT_DOWNLOAD_CONCURRENCY
    );
    assert_eq!(
        git_object_download_concurrency_for_read_servers(&local_first),
        DEFAULT_GIT_OBJECT_DOWNLOAD_CONCURRENCY
    );

    {
        let _set = EnvGuard::set("HTREE_GIT_OBJECT_DOWNLOAD_CONCURRENCY", "96");
        assert_eq!(
            git_object_download_concurrency_for_read_servers(&direct),
            96
        );
        assert_eq!(git_object_download_concurrency_for_read_servers(&multi), 96);
    }

    {
        let _set = EnvGuard::set("HTREE_GIT_OBJECT_DOWNLOAD_CONCURRENCY", "0");
        assert_eq!(
            git_object_download_concurrency_for_read_servers(&direct),
            DEFAULT_DIRECT_GIT_OBJECT_DOWNLOAD_CONCURRENCY
        );
    }

    let _set = EnvGuard::set("HTREE_GIT_OBJECT_DOWNLOAD_CONCURRENCY", "999");
    assert_eq!(
        git_object_download_concurrency_for_read_servers(&direct),
        MAX_GIT_OBJECT_DOWNLOAD_CONCURRENCY
    );
}

#[test]
fn test_periodic_reporter_finishes_promptly_without_losing_cancel() {
    crate::runtime::block_on(async {
        let start = Instant::now();
        // Even with a 60s interval, immediate finish (before the spawned task
        // even reaches `select!`) must return in milliseconds, not stall.
        let reporter = PeriodicReporter::spawn(Duration::from_secs(60), || {});
        reporter.finish().await;
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "PeriodicReporter stalled on immediate finish: {:?}",
            start.elapsed()
        );
    })
    .unwrap();
}

#[test]
fn test_cache_only_writer_accepts_full_push_without_owner_queries() {
    let _env_lock = ENV_LOCK.lock().expect("env lock");
    let home = TempDir::new().expect("temp home");
    let _home_guard = HomeGuard::set(home.path());
    let server = CountingBlossomServer::new();
    server.state.lock().unwrap().drop_all_claims = true;
    write_test_config(home.path(), server.base_url(), false);

    let mut config = Config::default();
    config.nostr.relays = vec![];
    config.blossom.read_servers = vec![server.base_url().to_string()];
    config.blossom.write_servers = vec![server.base_url().to_string()];
    config.blossom.upload_concurrency = 1;

    let helper = create_signed_test_helper(config);
    let total_files = 80;
    let root = crate::runtime::block_on(async {
        let store = helper.storage.store().clone();
        let tree = hashtree_core::HashTree::new(hashtree_core::HashTreeConfig::new(store).public());
        let mut entries = Vec::with_capacity(total_files);
        for i in 0..total_files {
            let content = format!("untracked-key-blob-{i:04}");
            let (cid, size) = tree.put(content.as_bytes()).await?;
            entries.push(
                hashtree_core::DirEntry::from_cid(format!("f{i:04}.txt"), &cid).with_size(size),
            );
        }
        tree.put_directory(entries).await
    })
    .unwrap()
    .unwrap();

    let result = helper.push_to_file_servers(&hex::encode(root.hash), root.key.as_ref());
    super::push::ensure_blossom_publish_ready(&result).expect("cache-only upload");
    let state = server.state.lock().unwrap();
    assert_eq!(state.blobs.len(), total_files + 1);
    assert_eq!(state.owner_check_requests, 0);
    assert_eq!(state.get_requests + state.batch_download_requests, 0);
    assert_eq!(state.head_requests, 1);
}

#[test]
fn test_nostr_and_grasp_remote_matching_distinguishes_self_from_foreign_repos() {
    use nostr_sdk::prelude::{Coordinate, Keys, Kind, Nip19Coordinate, ToBech32};

    let self_keys = Keys::generate();
    let other_keys = Keys::generate();
    let self_hex = self_keys.public_key().to_hex();
    let self_npub = self_keys.public_key().to_bech32().unwrap();
    let other_npub = other_keys.public_key().to_bech32().unwrap();

    let self_naddr = Nip19Coordinate::new(
        Coordinate::new(Kind::Custom(30617), self_keys.public_key()).identifier("demo"),
        Vec::<nostr_sdk::RelayUrl>::new(),
    )
    .to_bech32()
    .unwrap();
    let self_other_repo_naddr = Nip19Coordinate::new(
        Coordinate::new(Kind::Custom(30617), self_keys.public_key()).identifier("other"),
        Vec::<nostr_sdk::RelayUrl>::new(),
    )
    .to_bech32()
    .unwrap();
    let other_naddr = Nip19Coordinate::new(
        Coordinate::new(Kind::Custom(30617), other_keys.public_key()).identifier("demo"),
        Vec::<nostr_sdk::RelayUrl>::new(),
    )
    .to_bech32()
    .unwrap();

    assert!(super::push::remote_url_matches_self_nostr_or_grasp(
        &format!("nostr://{self_npub}/demo"),
        &self_hex,
        "demo",
    ));
    assert!(super::push::remote_url_matches_self_nostr_or_grasp(
        &format!("nostr://{self_npub}/relay.ngit.dev/demo"),
        &self_hex,
        "demo",
    ));
    assert!(super::push::remote_url_matches_self_nostr_or_grasp(
        &format!("nostr://ssh/{self_npub}/relay.ngit.dev/demo.git"),
        &self_hex,
        "demo",
    ));
    assert!(super::push::remote_url_matches_self_nostr_or_grasp(
        &format!("nostr://{self_naddr}"),
        &self_hex,
        "demo",
    ));
    assert!(super::push::remote_url_matches_self_nostr_or_grasp(
        &format!("grasp://grasp.example.com/{self_npub}/demo.git"),
        &self_hex,
        "demo",
    ));
    assert!(super::push::remote_url_matches_self_nostr_or_grasp(
        "nostr://ngit.dev/demo.git",
        &self_hex,
        "demo",
    ));

    // Foreign repos or different repo identifiers should not suppress htree announcements.
    assert!(!super::push::remote_url_matches_self_nostr_or_grasp(
        &format!("nostr://{other_npub}/demo"),
        &self_hex,
        "demo",
    ));
    assert!(!super::push::remote_url_matches_self_nostr_or_grasp(
        &format!("nostr://{other_naddr}"),
        &self_hex,
        "demo",
    ));
    assert!(!super::push::remote_url_matches_self_nostr_or_grasp(
        &format!("nostr://{self_other_repo_naddr}"),
        &self_hex,
        "demo",
    ));
    assert!(!super::push::remote_url_matches_self_nostr_or_grasp(
        &format!("nostr://{self_npub}/other"),
        &self_hex,
        "demo",
    ));
    assert!(!super::push::remote_url_matches_self_nostr_or_grasp(
        &format!("grasp://grasp.example.com/{other_npub}/demo.git"),
        &self_hex,
        "demo",
    ));
    assert!(!super::push::remote_url_matches_self_nostr_or_grasp(
        "https://github.com/owner/demo.git",
        &self_hex,
        "demo",
    ));
    assert!(!super::push::remote_url_matches_self_nostr_or_grasp(
        "htree://self/demo",
        &self_hex,
        "demo",
    ));

    // `nostr.repo` coordinate matching
    assert!(super::push::nostr_coordinate_matches_self_repo(
        &self_naddr,
        &self_hex,
        "demo",
    ));
    assert!(super::push::nostr_coordinate_matches_self_repo(
        &format!("30617:{self_hex}:demo"),
        &self_hex,
        "demo",
    ));
    assert!(!super::push::nostr_coordinate_matches_self_repo(
        &other_naddr,
        &self_hex,
        "demo",
    ));
    assert!(!super::push::nostr_coordinate_matches_self_repo(
        &self_other_repo_naddr,
        &self_hex,
        "demo",
    ));
}

#[test]
fn public_readback_checks_every_block_on_one_writer() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = TempDir::new().unwrap();
    let _home = HomeGuard::set(home.path());
    for batch in [false, true] {
        let writer = CountingBlossomServer::new();
        let other = CountingBlossomServer::new();
        if batch {
            writer.enable_hashtree_extensions();
        }
        let mut config = Config::default();
        config.nostr.relays.clear();
        config.blossom.read_servers = vec![other.base_url().into()];
        config.blossom.write_servers = vec![writer.base_url().into()];
        let helper = create_signed_test_helper(config);
        let mut required = HashSet::new();
        for n in 0..35 {
            let bytes = vec![n; 16];
            writer.insert_blob(bytes.clone());
            other.insert_blob(bytes.clone());
            required.insert(hashtree_core::sha256(&bytes));
        }
        let verify = || {
            block_on_result(super::push::verify_archive_readback(
                helper.nostr.blossom(),
                writer.base_url(),
                &required,
                2,
            ))
        };
        verify().unwrap();
        if batch {
            assert_eq!(writer.get_batch_download_request_count(), 2);
            assert_eq!(writer.get_request_count(), 0);
        } else {
            assert_eq!(writer.get_request_count(), 35);
        }
        let key = hex::encode(hashtree_core::sha256(&[19; 16]));
        writer.state.lock().unwrap().blobs.remove(&key);
        assert!(
            verify().is_err(),
            "an unrelated reader must never fill a hole"
        );
        writer.state.lock().unwrap().blobs.insert(key, vec![42; 16]);
        assert!(verify().is_err(), "bad bytes must block publication");
        assert_eq!(
            other.get_request_count() + other.get_batch_download_request_count(),
            0
        );
    }
}
