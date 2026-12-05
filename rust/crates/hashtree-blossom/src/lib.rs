#![doc = include_str!("../README.md")]

mod batch_download;
mod owned_list;
pub use owned_list::{OwnerUploadPlan, OWNER_LIST_PAGE_SIZE};

use base64::Engine;
use nostr::prelude::*;
use reqwest::{
    header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, LOCATION},
    Method, StatusCode, Url,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Notify;
use tracing::{debug, warn};

const UPLOAD_CHECK_BATCH_SIZE: usize = 10_000;
const MAX_UPLOAD_REDIRECTS: usize = 3;
const UPLOAD_RECEIPT_MAX_BYTES: usize = 64 * 1024;
const BATCH_RECEIPT_BYTES_PER_ITEM: usize = 4 * 1024;
const UPLOAD_ERROR_MAX_BYTES: usize = 4 * 1024;
const UPLOAD_REDIRECT_OPT_IN_ENV: &str = "HTREE_BLOSSOM_UPLOAD_REDIRECT_OPT_IN";
const UPLOAD_REDIRECT_OPT_IN_HEADER: &str = "x-hashtree-upload-redirect";
pub const BATCH_UPLOAD_MAX_BLOBS: usize = 1024;
pub const BATCH_UPLOAD_MAX_BYTES: usize = 64 * 1024 * 1024;
pub const BATCH_UPLOAD_BINARY_CONTENT_TYPE: &str = "application/vnd.hashtree.blossom.batch.v1";
pub const BATCH_UPLOAD_HASH_LIST_AUTH_TAG: &str = "x-batch";
pub const BLOB_BATCH_DOWNLOAD_MAGIC: &[u8; 8] = b"HTBDV1\0\0";
pub const BLOB_BATCH_DOWNLOAD_CONTENT_TYPE: &str =
    "application/vnd.hashtree.blob-batch.v1+octet-stream";
const BINARY_BATCH_UPLOAD_MAGIC: &[u8; 8] = b"HTBBV1\0\0";
const BINARY_BATCH_UPLOAD_MAX_CONTENT_TYPE_BYTES: usize = 1024;
const DOWNLOAD_HEDGE_DELAY: Duration = Duration::from_millis(150);
const DOWNLOAD_BODY_STALL_HEDGE_DELAY: Duration = Duration::from_secs(3);
const DOWNLOAD_MAX_ATTEMPTS: usize = 3;

struct HedgeStreamingLease {
    active: Arc<AtomicUsize>,
    changed: Arc<Notify>,
    held: bool,
}

impl HedgeStreamingLease {
    fn new(active: Arc<AtomicUsize>, changed: Arc<Notify>) -> Self {
        Self {
            active,
            changed,
            held: false,
        }
    }

    fn sublease(&self) -> Self {
        Self {
            active: Arc::clone(&self.active),
            changed: Arc::clone(&self.changed),
            held: false,
        }
    }

    fn acquire(&mut self) {
        if !self.held {
            self.held = true;
            self.active.fetch_add(1, Ordering::AcqRel);
            self.changed.notify_one();
        }
    }

    fn release(&mut self) {
        if self.held {
            self.held = false;
            self.active.fetch_sub(1, Ordering::AcqRel);
            self.changed.notify_one();
        }
    }
}

impl Drop for HedgeStreamingLease {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(Error, Debug)]
pub enum BlossomError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("No servers configured")]
    NoServers,

    #[error("Upload failed: {0}")]
    UploadFailed(String),

    #[error("Download failed on all servers: {0}")]
    DownloadFailed(String),

    #[error("Hash mismatch: expected {expected}, got {actual}")]
    HashMismatch { expected: String, actual: String },

    #[error("Signing error: {0}")]
    Signing(String),
}

/// Result of probing a blob's presence on one Blossom server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobAvailability {
    Present,
    Missing,
    Unknown,
}

/// Blossom protocol client
#[derive(Clone)]
pub struct BlossomClient {
    keys: Keys,
    /// Servers for reading (download)
    read_servers: Vec<String>,
    /// Servers for writing (upload)
    write_servers: Vec<String>,
    http: reqwest::Client,
    upload_http: reqwest::Client,
    upload_http1_only: bool,
    upload_confirmation: UploadConfirmation,
    max_batch_download_bytes: usize,
    dns_overrides: Vec<(String, Vec<SocketAddr>)>,
    danger_accept_invalid_certs: bool,
    timeout: Duration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UploadConfirmation {
    Legacy,
    Completed,
    Descriptor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UploadOutcome {
    Uploaded,
    AlreadyExists,
}

impl UploadOutcome {
    fn was_uploaded(self) -> bool {
        matches!(self, Self::Uploaded)
    }
}

#[derive(Debug)]
struct UploadAttemptError {
    detail: String,
    retryable: bool,
}

#[derive(Clone)]
struct UploadBodyRequest {
    method: Method,
    url: String,
    auth_header: String,
    content_type: String,
    extra_headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

#[derive(Serialize)]
struct UploadCheckRequest<'a> {
    hashes: &'a [String],
}

#[derive(Deserialize)]
struct UploadCheckResponse {
    count: usize,
    present: String,
}

#[derive(Debug, Clone)]
pub struct BatchUploadItem {
    pub hash: String,
    pub data: Vec<u8>,
    pub content_type: Option<String>,
}

impl BatchUploadItem {
    pub fn new(hash: String, data: Vec<u8>) -> Self {
        Self {
            hash,
            data,
            content_type: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchUploadResult {
    pub accepted: usize,
    pub uploaded: usize,
}

#[derive(Serialize)]
struct BatchUploadRequest {
    blobs: Vec<BatchUploadBlobRequest>,
}

#[derive(Serialize)]
struct BatchUploadBlobRequest {
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none", rename = "contentType")]
    content_type: Option<String>,
    data: String,
}

#[derive(Deserialize)]
struct BatchUploadResponse {
    uploaded: usize,
    blobs: Vec<BatchUploadDescriptor>,
}

#[derive(Deserialize)]
struct BatchUploadDescriptor {
    sha256: String,
}

fn validate_batch_upload_items(items: &[BatchUploadItem]) -> Result<(), BlossomError> {
    if items.len() > BATCH_UPLOAD_MAX_BLOBS {
        return Err(BlossomError::UploadFailed(format!(
            "batch contains {} blobs, maximum is {}",
            items.len(),
            BATCH_UPLOAD_MAX_BLOBS
        )));
    }

    let total_bytes = items.iter().try_fold(0usize, |total, item| {
        total
            .checked_add(item.data.len())
            .filter(|value| *value <= BATCH_UPLOAD_MAX_BYTES)
    });
    if total_bytes.is_none() {
        return Err(BlossomError::UploadFailed(format!(
            "batch exceeds maximum size of {} bytes",
            BATCH_UPLOAD_MAX_BYTES
        )));
    }

    Ok(())
}

fn encode_binary_batch_upload(items: &[BatchUploadItem]) -> Result<Vec<u8>, BlossomError> {
    let total_bytes = items.iter().map(|item| item.data.len()).sum::<usize>();
    let mut body = Vec::with_capacity(
        BINARY_BATCH_UPLOAD_MAGIC.len() + 4 + items.len() * (32 + 2 + 8) + total_bytes,
    );
    body.extend_from_slice(BINARY_BATCH_UPLOAD_MAGIC);
    body.extend_from_slice(&(items.len() as u32).to_be_bytes());

    for item in items {
        let mut hash = [0u8; 32];
        hex::decode_to_slice(&item.hash, &mut hash)
            .map_err(|_| BlossomError::UploadFailed("invalid batch blob hash".to_string()))?;
        let content_type = item.content_type.as_deref().unwrap_or("");
        if content_type.len() > BINARY_BATCH_UPLOAD_MAX_CONTENT_TYPE_BYTES {
            return Err(BlossomError::UploadFailed(
                "batch blob content type is too long".to_string(),
            ));
        }
        let content_type_len = u16::try_from(content_type.len()).map_err(|_| {
            BlossomError::UploadFailed("batch blob content type is too long".to_string())
        })?;

        body.extend_from_slice(&hash);
        body.extend_from_slice(&content_type_len.to_be_bytes());
        body.extend_from_slice(&(item.data.len() as u64).to_be_bytes());
        body.extend_from_slice(content_type.as_bytes());
        body.extend_from_slice(&item.data);
    }

    Ok(body)
}

/// Return the compact authorization digest for an ordered batch upload hash list.
pub fn batch_upload_hash_list_digest<'a, I>(hashes: I) -> Result<String, BlossomError>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut hasher = Sha256::new();
    hasher.update(b"hashtree-blossom-batch-v1\n");
    for hash in hashes {
        let hash_bytes = hex::decode(hash)
            .map_err(|_| BlossomError::UploadFailed("invalid batch blob hash".to_string()))?;
        if hash_bytes.len() != 32 {
            return Err(BlossomError::UploadFailed(
                "invalid batch blob hash".to_string(),
            ));
        }
        hasher.update(hash_bytes);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn default_http_client(
    timeout: Duration,
    dns_overrides: &[(String, Vec<SocketAddr>)],
    danger_accept_invalid_certs: bool,
) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .danger_accept_invalid_certs(danger_accept_invalid_certs);
    for (host, addrs) in dns_overrides {
        builder = builder.resolve_to_addrs(host, addrs);
    }
    builder.build().unwrap()
}

fn upload_http_client(
    timeout: Duration,
    http1_only: bool,
    dns_overrides: &[(String, Vec<SocketAddr>)],
    danger_accept_invalid_certs: bool,
) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(danger_accept_invalid_certs);
    for (host, addrs) in dns_overrides {
        builder = builder.resolve_to_addrs(host, addrs);
    }
    if http1_only {
        builder = builder.http1_only();
    }
    builder.build().unwrap()
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host_str() {
        Some("localhost") => true,
        Some(host) => host
            .parse::<IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false),
        None => false,
    }
}

fn trusted_upload_redirect(from: &Url, to: &Url) -> bool {
    if same_origin(from, to) {
        return true;
    }

    if from.scheme() == "http" && to.scheme() == "https" && from.host_str() == to.host_str() {
        return true;
    }

    from.scheme() == "http" && to.scheme() == "http" && is_loopback_url(from) && is_loopback_url(to)
}

fn upload_redirect_extra_headers(confirmation: UploadConfirmation) -> Vec<(&'static str, String)> {
    if confirmation == UploadConfirmation::Descriptor {
        return Vec::new();
    }
    match std::env::var(UPLOAD_REDIRECT_OPT_IN_ENV) {
        Ok(value)
            if matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ) =>
        {
            vec![(UPLOAD_REDIRECT_OPT_IN_HEADER, "1".to_string())]
        }
        _ => Vec::new(),
    }
}

async fn bounded_descriptor_json<T: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
    limit: usize,
    name: &str,
) -> Result<T, BlossomError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - bytes.len() {
            return Err(BlossomError::UploadFailed(format!(
                "{name} exceeded its byte limit"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|err| BlossomError::UploadFailed(format!("invalid {name}: {err}")))
}

async fn upload_error_text(
    mut response: reqwest::Response,
    confirmation: UploadConfirmation,
) -> String {
    if confirmation != UploadConfirmation::Descriptor {
        return response.text().await.unwrap_or_default();
    }
    let mut prefix = Vec::new();
    while prefix.len() < UPLOAD_ERROR_MAX_BYTES {
        let Ok(Some(chunk)) = response.chunk().await else {
            break;
        };
        let len = chunk.len().min(UPLOAD_ERROR_MAX_BYTES - prefix.len());
        prefix.extend_from_slice(&chunk[..len]);
    }
    String::from_utf8_lossy(&prefix).into_owned()
}

async fn parse_batch_upload_response(
    resp: reqwest::Response,
    items: &[BatchUploadItem],
    confirmation: UploadConfirmation,
) -> Result<Option<BatchUploadResult>, BlossomError> {
    let status = resp.status();
    if status == StatusCode::NOT_FOUND
        || status == StatusCode::METHOD_NOT_ALLOWED
        || status == StatusCode::NOT_IMPLEMENTED
    {
        return Ok(None);
    }
    if confirmation != UploadConfirmation::Legacy && status == StatusCode::PAYLOAD_TOO_LARGE {
        // Keep the status available to the publisher so it can split the batch.
        resp.error_for_status_ref()?;
    }
    let confirmed_status = match confirmation {
        UploadConfirmation::Legacy => status.is_success(),
        UploadConfirmation::Completed => status.is_success() && status != StatusCode::ACCEPTED,
        UploadConfirmation::Descriptor => matches!(status, StatusCode::OK | StatusCode::CREATED),
    };
    if !confirmed_status {
        let text = upload_error_text(resp, confirmation).await;
        return Err(BlossomError::UploadFailed(format!("{}: {}", status, text)));
    }

    let parsed: BatchUploadResponse = if confirmation == UploadConfirmation::Descriptor {
        // The request already enforces BATCH_UPLOAD_MAX_BLOBS. Allow space for
        // the envelope and ordinary per-blob metadata such as URL and MIME type.
        let limit = UPLOAD_RECEIPT_MAX_BYTES + items.len() * BATCH_RECEIPT_BYTES_PER_ITEM;
        bounded_descriptor_json(resp, limit, "batch upload receipt").await?
    } else {
        resp.json().await?
    };
    if parsed.blobs.len() != items.len() {
        return Err(BlossomError::UploadFailed(format!(
            "batch response contained {} blobs, expected {}",
            parsed.blobs.len(),
            items.len()
        )));
    }

    let mut remaining = HashMap::new();
    for item in items {
        *remaining.entry(item.hash.as_str()).or_insert(0usize) += 1;
    }
    if parsed.uploaded > remaining.len() {
        return Err(BlossomError::UploadFailed(
            "batch response reported more insertions than distinct requested blobs".to_string(),
        ));
    }
    for blob in &parsed.blobs {
        match remaining.get_mut(blob.sha256.as_str()) {
            Some(count) if *count > 0 => *count -= 1,
            _ => {
                return Err(BlossomError::UploadFailed(
                    "batch response did not acknowledge each requested blob".to_string(),
                ))
            }
        }
    }

    Ok(Some(BatchUploadResult {
        accepted: parsed.blobs.len(),
        uploaded: parsed.uploaded,
    }))
}

impl UploadAttemptError {
    fn retryable(detail: String) -> Self {
        Self {
            detail,
            retryable: true,
        }
    }

    fn fatal(detail: String) -> Self {
        Self {
            detail,
            retryable: false,
        }
    }
}

impl BlossomClient {
    /// Create a new client with the given keys
    /// Automatically loads server config from ~/.hashtree/config.toml
    /// and prioritizes local daemon if running
    #[cfg(feature = "config")]
    pub fn new(keys: Keys) -> Self {
        let config = hashtree_config::Config::load_or_default();
        let mut read_servers = config.blossom.all_read_servers();

        // Prioritize local daemon if running
        if let Some(local_url) =
            hashtree_config::detect_local_daemon_url(Some(&config.server.bind_address))
        {
            if !read_servers.iter().any(|s| s == &local_url) {
                debug!(
                    "Local daemon detected at {}, prioritizing for reads",
                    local_url
                );
                read_servers.insert(0, local_url);
            }
        }

        Self {
            keys,
            read_servers,
            write_servers: config.blossom.all_write_servers(),
            upload_confirmation: UploadConfirmation::Legacy,
            max_batch_download_bytes: batch_download::DEFAULT_MAX_BYTES,
            http: default_http_client(Duration::from_secs(30), &[], false),
            upload_http: upload_http_client(Duration::from_secs(30), true, &[], false),
            upload_http1_only: true,
            dns_overrides: Vec::new(),
            danger_accept_invalid_certs: false,
            timeout: Duration::from_secs(30),
        }
    }

    /// Create a new client with the given keys (no config loading)
    #[cfg(not(feature = "config"))]
    pub fn new(keys: Keys) -> Self {
        Self::new_empty(keys)
    }

    /// Create a new client without loading config (empty servers)
    pub fn new_empty(keys: Keys) -> Self {
        Self {
            keys,
            upload_confirmation: UploadConfirmation::Legacy,
            max_batch_download_bytes: batch_download::DEFAULT_MAX_BYTES,
            read_servers: vec![],
            write_servers: vec![],
            http: default_http_client(Duration::from_secs(30), &[], false),
            upload_http: upload_http_client(Duration::from_secs(30), true, &[], false),
            upload_http1_only: true,
            dns_overrides: Vec::new(),
            danger_accept_invalid_certs: false,
            timeout: Duration::from_secs(30),
        }
    }

    /// Set the Blossom servers to use (for both read and write)
    pub fn with_servers(mut self, servers: Vec<String>) -> Self {
        self.read_servers = servers.clone();
        self.write_servers = servers;
        self
    }

    /// Set read-only servers (for downloads)
    pub fn with_read_servers(mut self, servers: Vec<String>) -> Self {
        self.read_servers = servers;
        self
    }

    /// Limit each binary batch response, including frame headers. The default
    /// is 64 MiB and the maximum is 512 MiB, matching the daemon. Single-blob
    /// GETs use their own path.
    pub fn with_max_batch_download_bytes(mut self, bytes: usize) -> Self {
        self.max_batch_download_bytes = bytes.min(batch_download::MAX_BYTES);
        self
    }

    /// Set write servers (for uploads)
    pub fn with_write_servers(mut self, servers: Vec<String>) -> Self {
        self.write_servers = servers;
        self
    }

    /// Require the server to confirm completion of a signed upload. This skips
    /// unsigned presence shortcuts and excludes queued (202) or conflicting
    /// (409) writes from successful acknowledgements.
    pub fn with_confirmed_uploads(mut self) -> Self {
        if self.upload_confirmation == UploadConfirmation::Legacy {
            self.upload_confirmation = UploadConfirmation::Completed;
        }
        self
    }

    /// Require a completed write and a matching hash/size descriptor on individual uploads.
    /// Batch responses also have to acknowledge every submitted hash. Uploads
    /// and root checks in this mode contact the selected writer directly.
    pub fn with_confirmed_upload_receipts(mut self) -> Self {
        self.upload_confirmation = UploadConfirmation::Descriptor;
        self
    }

    /// Set request timeout
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self.http = default_http_client(
            timeout,
            &self.dns_overrides,
            self.danger_accept_invalid_certs,
        );
        self.upload_http = upload_http_client(
            timeout,
            self.upload_http1_only,
            &self.dns_overrides,
            self.danger_accept_invalid_certs,
        );
        self
    }

    /// Force upload requests to use HTTP/1.1 while leaving read requests unchanged.
    pub fn with_upload_http1_only(mut self) -> Self {
        self.upload_http1_only = true;
        self.upload_http = upload_http_client(
            self.timeout,
            true,
            &self.dns_overrides,
            self.danger_accept_invalid_certs,
        );
        self
    }

    /// Allow the HTTP client to negotiate HTTP/2 for uploads.
    pub fn with_upload_http2_auto(mut self) -> Self {
        self.upload_http1_only = false;
        self.upload_http = upload_http_client(
            self.timeout,
            false,
            &self.dns_overrides,
            self.danger_accept_invalid_certs,
        );
        self
    }

    /// Override DNS resolution for a host on both read and upload clients.
    pub fn with_dns_override(mut self, host: impl Into<String>, addrs: Vec<SocketAddr>) -> Self {
        let host = host.into();
        self.dns_overrides.retain(|(existing, _)| existing != &host);
        if !addrs.is_empty() {
            self.dns_overrides.push((host, addrs));
        }
        self.http = default_http_client(
            self.timeout,
            &self.dns_overrides,
            self.danger_accept_invalid_certs,
        );
        self.upload_http = upload_http_client(
            self.timeout,
            self.upload_http1_only,
            &self.dns_overrides,
            self.danger_accept_invalid_certs,
        );
        self
    }

    /// Disable TLS certificate validation for diagnostics against controlled targets.
    ///
    /// This is intentionally named with `danger`: do not use it for normal clients.
    pub fn danger_accept_invalid_certs(mut self, accept: bool) -> Self {
        self.danger_accept_invalid_certs = accept;
        self.http = default_http_client(
            self.timeout,
            &self.dns_overrides,
            self.danger_accept_invalid_certs,
        );
        self.upload_http = upload_http_client(
            self.timeout,
            self.upload_http1_only,
            &self.dns_overrides,
            self.danger_accept_invalid_certs,
        );
        self
    }

    /// Set local daemon URL (prioritized for reads)
    /// The local daemon is prepended to read_servers if not already present
    pub fn with_local_daemon(mut self, url: String) -> Self {
        // Don't add if already present
        if !self.read_servers.iter().any(|s| s == &url) {
            self.read_servers.insert(0, url);
        }
        self
    }

    /// Get configured read servers
    pub fn read_servers(&self) -> &[String] {
        &self.read_servers
    }

    /// Get configured write servers
    pub fn write_servers(&self) -> &[String] {
        &self.write_servers
    }

    /// Get configured servers (returns read servers for backwards compatibility)
    pub fn servers(&self) -> &[String] {
        &self.read_servers
    }

    /// Upload data to Blossom servers
    /// Returns the SHA256 hash of the uploaded data
    pub async fn upload(&self, data: &[u8]) -> Result<String, BlossomError> {
        if self.write_servers.is_empty() {
            return Err(BlossomError::NoServers);
        }

        let hash = compute_sha256(data);
        let auth_header = self.create_upload_auth(&hash).await?;

        for server in &self.write_servers {
            match self
                .upload_to_server(server, data, &hash, &auth_header)
                .await
            {
                Ok(_) => {
                    debug!("Uploaded {} to {}", &hash[..12], server);
                    return Ok(hash);
                }
                Err(e) => {
                    warn!("Upload to {} failed: {}", server, e.detail);
                    continue;
                }
            }
        }

        Err(BlossomError::UploadFailed("all servers failed".to_string()))
    }

    /// Upload data only if it doesn't already exist
    /// Returns (hash, was_uploaded) tuple
    ///
    /// For small files (<256KB), skips existence check and uses the upload response status.
    /// For large files (>=256KB), checks presence first unless confirmed
    /// uploads are required. Transient failures are retried with backoff.
    pub async fn upload_if_missing(&self, data: &[u8]) -> Result<(String, bool), BlossomError> {
        if self.write_servers.is_empty() {
            return Err(BlossomError::NoServers);
        }

        let hash = compute_sha256(data);

        // Warn if uploading empty data
        if data.is_empty() {
            warn!("Attempting to upload empty blob with hash {}", hash);
        }

        // For large files, check existence first to save bandwidth
        const HEAD_CHECK_THRESHOLD: usize = 256 * 1024; // 256KB
        if self.upload_confirmation == UploadConfirmation::Legacy
            && data.len() >= HEAD_CHECK_THRESHOLD
            && self.exists(&hash).await
        {
            debug!("Large blob {} already exists (skipped upload)", &hash[..12]);
            return Ok((hash, false));
        }

        let mut last_error = String::new();

        for attempt in 0..Self::max_upload_retries() {
            if attempt > 0 {
                let delay = Self::upload_retry_delay(attempt - 1);
                debug!(
                    "Retrying upload {} (attempt {}/{}), waiting {:?}",
                    &hash[..12],
                    attempt + 1,
                    Self::max_upload_retries(),
                    delay
                );
                tokio::time::sleep(delay).await;
            }

            // Regenerate auth header for each retry (in case of expiration)
            let auth_header = self.create_upload_auth(&hash).await?;
            let mut saw_retryable_error = false;

            for server in &self.write_servers {
                match self
                    .upload_to_server(server, data, &hash, &auth_header)
                    .await
                {
                    Ok(outcome) => {
                        if outcome.was_uploaded() {
                            debug!("Uploaded {} to {}", &hash[..12], server);
                        } else {
                            debug!("Blob {} already exists on {}", &hash[..12], server);
                        }
                        return Ok((hash, outcome.was_uploaded()));
                    }
                    Err(error) => {
                        last_error = format!("{}: {}", server, error.detail);
                        warn!("Upload to {} failed: {}", server, error.detail);
                        saw_retryable_error |= error.retryable;
                        continue;
                    }
                }
            }

            if !saw_retryable_error {
                break;
            }
        }

        Err(BlossomError::UploadFailed(format!(
            "all servers failed after {} retries (last: {})",
            Self::max_upload_retries(),
            last_error
        )))
    }

    /// Check if a blob exists on any write server
    pub async fn exists(&self, hash: &str) -> bool {
        for server in &self.write_servers {
            if self.check_on_server(hash, server).await == BlobAvailability::Present {
                return true;
            }
        }
        false
    }

    /// Check if a blob exists on a specific server
    pub async fn exists_on_server(&self, hash: &str, server: &str) -> bool {
        self.check_on_server(hash, server).await == BlobAvailability::Present
    }

    /// Batch-check upload targets on one server. Returns `None` when the server
    /// does not support the endpoint or the response is inconclusive.
    pub async fn check_uploads_on_server(
        &self,
        hashes: &[String],
        server: &str,
    ) -> Option<HashSet<String>> {
        if hashes.is_empty() {
            return Some(HashSet::new());
        }

        let mut present = HashSet::new();
        for chunk in hashes.chunks(UPLOAD_CHECK_BATCH_SIZE) {
            let chunk_present = self.check_uploads_on_server_chunk(chunk, server).await?;
            present.extend(chunk_present);
        }
        Some(present)
    }

    async fn check_uploads_on_server_chunk(
        &self,
        hashes: &[String],
        server: &str,
    ) -> Option<HashSet<String>> {
        let url = format!("{}/upload/check", server.trim_end_matches('/'));
        let body = match serde_json::to_vec(&UploadCheckRequest { hashes }) {
            Ok(body) => body,
            Err(err) => {
                debug!("Could not encode upload check request: {}", err);
                return None;
            }
        };

        let resp = match self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                debug!("Upload check request to {} failed: {}", server, err);
                return None;
            }
        };

        let status = resp.status();
        if status == StatusCode::NOT_FOUND
            || status == StatusCode::METHOD_NOT_ALLOWED
            || status == StatusCode::NOT_IMPLEMENTED
            || status == StatusCode::TOO_MANY_REQUESTS
        {
            return None;
        }
        if !status.is_success() {
            debug!("Upload check request to {} returned {}", server, status);
            return None;
        }

        let parsed: UploadCheckResponse = match resp.json().await {
            Ok(parsed) => parsed,
            Err(err) => {
                debug!(
                    "Could not parse upload check response from {}: {}",
                    server, err
                );
                return None;
            }
        };
        if parsed.count != hashes.len() {
            debug!(
                "Upload check response from {} had count {}, expected {}",
                server,
                parsed.count,
                hashes.len()
            );
            return None;
        }

        let present_bits = match decode_upload_check_bitset(&parsed.present, parsed.count) {
            Some(bits) => bits,
            None => {
                debug!("Upload check response from {} had invalid bitset", server);
                return None;
            }
        };

        Some(
            hashes
                .iter()
                .zip(present_bits)
                .filter_map(|(hash, present)| present.then_some(hash.clone()))
                .collect(),
        )
    }

    /// Upload a bounded batch to one server. Returns `Ok(None)` when the server
    /// does not support the hashtree batch extension.
    pub async fn upload_batch_to_server(
        &self,
        server: &str,
        items: &[BatchUploadItem],
    ) -> Result<Option<BatchUploadResult>, BlossomError> {
        if let Some(result) = self.upload_binary_batch_to_server(server, items).await? {
            return Ok(Some(result));
        }
        self.upload_json_batch_to_server(server, items).await
    }

    pub async fn upload_binary_batch_to_server(
        &self,
        server: &str,
        items: &[BatchUploadItem],
    ) -> Result<Option<BatchUploadResult>, BlossomError> {
        validate_batch_upload_items(items)?;
        if items.is_empty() {
            return Ok(Some(BatchUploadResult {
                accepted: 0,
                uploaded: 0,
            }));
        }

        let auth_header = self
            .create_upload_auth_for_hashes(items.iter().map(|item| item.hash.as_str()))
            .await?;
        let body = encode_binary_batch_upload(items)?;
        let url = format!("{}/upload/batch-binary", server.trim_end_matches('/'));

        let resp = self
            .send_upload_body_request(UploadBodyRequest {
                method: Method::POST,
                url,
                auth_header,
                content_type: BATCH_UPLOAD_BINARY_CONTENT_TYPE.to_string(),
                extra_headers: upload_redirect_extra_headers(self.upload_confirmation),
                body,
            })
            .await?;

        parse_batch_upload_response(resp, items, self.upload_confirmation).await
    }

    pub async fn upload_json_batch_to_server(
        &self,
        server: &str,
        items: &[BatchUploadItem],
    ) -> Result<Option<BatchUploadResult>, BlossomError> {
        validate_batch_upload_items(items)?;
        if items.is_empty() {
            return Ok(Some(BatchUploadResult {
                accepted: 0,
                uploaded: 0,
            }));
        }

        let auth_header = self
            .create_upload_auth_for_hashes(items.iter().map(|item| item.hash.as_str()))
            .await?;
        let blobs = items
            .iter()
            .map(|item| BatchUploadBlobRequest {
                sha256: item.hash.clone(),
                content_type: item.content_type.clone(),
                data: base64::engine::general_purpose::STANDARD.encode(&item.data),
            })
            .collect();
        let body = serde_json::to_vec(&BatchUploadRequest { blobs })
            .map_err(|err| BlossomError::UploadFailed(err.to_string()))?;
        let url = format!("{}/upload/batch", server.trim_end_matches('/'));

        let resp = self
            .send_upload_body_request(UploadBodyRequest {
                method: Method::POST,
                url,
                auth_header,
                content_type: "application/json".to_string(),
                extra_headers: upload_redirect_extra_headers(self.upload_confirmation),
                body,
            })
            .await?;

        parse_batch_upload_response(resp, items, self.upload_confirmation).await
    }

    /// Probe a blob on a specific server, distinguishing explicit misses from
    /// inconclusive network/server failures.
    pub async fn check_on_server(&self, hash: &str, server: &str) -> BlobAvailability {
        let url = format!("{}/{}.bin", server.trim_end_matches('/'), hash);
        debug!("Checking exists: {}", url);
        let client = if self.upload_confirmation == UploadConfirmation::Descriptor {
            &self.upload_http // Keep the final root check on the writer that issued the receipt.
        } else {
            &self.http
        };
        match client.head(&url).send().await {
            Ok(resp) => {
                let status = resp.status();
                debug!("  -> status: {}", status);
                if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
                    return BlobAvailability::Missing;
                }
                if !status.is_success()
                    || (self.upload_confirmation == UploadConfirmation::Descriptor
                        && status != StatusCode::OK)
                {
                    return BlobAvailability::Unknown;
                }

                // Verify content-type is binary, not HTML error page
                if let Some(ct) = resp.headers().get("content-type") {
                    if let Ok(ct_str) = ct.to_str() {
                        if ct_str.starts_with("text/html") {
                            return BlobAvailability::Unknown;
                        }
                    }
                }
                // Verify content-length > 0
                if let Some(cl) = resp.headers().get("content-length") {
                    if let Ok(cl_str) = cl.to_str() {
                        if cl_str == "0" {
                            return BlobAvailability::Unknown;
                        }
                    }
                }
                BlobAvailability::Present
            }
            Err(err) => {
                debug!("  -> probe failed: {}", err);
                BlobAvailability::Unknown
            }
        }
    }

    /// Check if server has a tree by sampling hashes (parallel checks)
    pub async fn server_has_tree_samples(
        &self,
        server: &str,
        hashes: &[&str],
        sample_size: usize,
    ) -> bool {
        self.server_tree_sample_coverage(server, hashes, sample_size)
            .await
            == BlobAvailability::Present
    }

    /// Probe sampled tree coverage on one server.
    pub async fn server_tree_sample_coverage(
        &self,
        server: &str,
        hashes: &[&str],
        sample_size: usize,
    ) -> BlobAvailability {
        use futures::future::join_all;
        if hashes.is_empty() {
            return BlobAvailability::Missing;
        }
        // Spread samples across the hash list
        let step = (hashes.len() / sample_size.min(hashes.len())).max(1);
        let samples: Vec<_> = hashes.iter().step_by(step).take(sample_size).collect();
        let checks: Vec<_> = samples
            .iter()
            .map(|h| self.check_on_server(h, server))
            .collect();
        let results = join_all(checks).await;
        if results.contains(&BlobAvailability::Missing) {
            BlobAvailability::Missing
        } else if results
            .iter()
            .all(|result| *result == BlobAvailability::Present)
        {
            BlobAvailability::Present
        } else {
            BlobAvailability::Unknown
        }
    }

    /// Upload to all write servers in parallel, returns (hash, success_count)
    pub async fn upload_to_all_servers(
        &self,
        data: &[u8],
    ) -> Result<(String, usize), BlossomError> {
        self.upload_to_selected_servers(data, &self.write_servers)
            .await
    }

    /// Upload to selected servers in parallel and return after the first success.
    ///
    /// This is useful when servers are redundant replication targets and a slow
    /// or broken secondary should not block publishing a root that is already
    /// available from another source.
    pub async fn upload_to_any_selected_server(
        &self,
        data: &[u8],
        servers: &[String],
    ) -> Result<(String, bool), BlossomError> {
        use futures::stream::{FuturesUnordered, StreamExt};
        if servers.is_empty() {
            return Err(BlossomError::NoServers);
        }

        let hash = compute_sha256(data);
        let mut pending: Vec<String> = servers.to_vec();
        let mut last_error = String::new();

        for attempt in 0..Self::max_upload_retries() {
            if pending.is_empty() {
                break;
            }
            if attempt > 0 {
                tokio::time::sleep(Self::upload_retry_delay(attempt - 1)).await;
            }

            let auth = self.create_upload_auth(&hash).await?;
            let mut uploads = FuturesUnordered::new();
            for server in pending.drain(..) {
                let hash = hash.clone();
                let auth = auth.clone();
                uploads.push(async move {
                    let result = self.upload_to_server(&server, data, &hash, &auth).await;
                    (server, result)
                });
            }

            let mut retryable_servers = Vec::new();
            while let Some((server, result)) = uploads.next().await {
                match result {
                    Ok(outcome) => return Ok((hash, outcome.was_uploaded())),
                    Err(error) => {
                        last_error = format!("{server}: {}", error.detail);
                        warn!("Upload to {} failed: {}", server, error.detail);
                        if error.retryable {
                            retryable_servers.push(server);
                        }
                    }
                }
            }

            pending = retryable_servers;
        }

        Err(BlossomError::UploadFailed(format!(
            "all selected servers failed after {} retries{}",
            Self::max_upload_retries(),
            if last_error.is_empty() {
                String::new()
            } else {
                format!(" (last: {last_error})")
            }
        )))
    }

    /// Upload to the selected servers in parallel, returns (hash, success_count)
    pub async fn upload_to_selected_servers(
        &self,
        data: &[u8],
        servers: &[String],
    ) -> Result<(String, usize), BlossomError> {
        use futures::future::join_all;
        if servers.is_empty() {
            return Err(BlossomError::NoServers);
        }
        let hash = compute_sha256(data);
        let mut succeeded = 0usize;
        let mut pending: Vec<String> = servers.to_vec();
        let mut last_error = String::new();

        for attempt in 0..Self::max_upload_retries() {
            if pending.is_empty() {
                break;
            }
            if attempt > 0 {
                tokio::time::sleep(Self::upload_retry_delay(attempt - 1)).await;
            }

            let auth = self.create_upload_auth(&hash).await?;
            let uploads: Vec<_> = pending
                .iter()
                .map(|server| {
                    let server = server.clone();
                    let hash = hash.clone();
                    let auth = auth.clone();
                    async move {
                        (
                            server.clone(),
                            self.upload_to_server(&server, data, &hash, &auth).await,
                        )
                    }
                })
                .collect();
            let results = join_all(uploads).await;
            let mut retryable_servers = Vec::new();

            for (server, result) in results {
                match result {
                    Ok(_) => {
                        succeeded += 1;
                    }
                    Err(error) => {
                        last_error = format!("{server}: {}", error.detail);
                        warn!("Upload to {} failed: {}", server, error.detail);
                        if error.retryable {
                            retryable_servers.push(server);
                        }
                    }
                }
            }

            pending = retryable_servers;
        }

        if succeeded == 0 {
            return Err(BlossomError::UploadFailed(format!(
                "all selected servers failed after {} retries{}",
                Self::max_upload_retries(),
                if last_error.is_empty() {
                    String::new()
                } else {
                    format!(" (last: {last_error})")
                }
            )));
        }
        Ok((hash, succeeded))
    }

    /// Download data from Blossom servers with multi-server hedging and transient retries.
    /// Verifies the SHA-256 hash matches before returning.
    pub async fn download(&self, hash: &str) -> Result<Vec<u8>, BlossomError> {
        match self.try_download_result(hash).await? {
            Some(bytes) => Ok(bytes),
            None => Err(BlossomError::DownloadFailed(
                "not found on any read server".to_string(),
            )),
        }
    }

    /// Download data while distinguishing explicit misses (`Ok(None)`) from
    /// transport, timeout, server, or integrity failures (`Err`).
    ///
    /// Probes the primary read server immediately and hedges to additional
    /// configured read servers if earlier probes stay pending; the first
    /// hash-verified response wins.
    pub async fn try_download_result(&self, hash: &str) -> Result<Option<Vec<u8>>, BlossomError> {
        if self.read_servers.is_empty() {
            return Err(BlossomError::NoServers);
        }

        match self
            .hedge_read_servers(|server, lease| async move {
                self.download_from_server_with_retry(&server, hash, lease)
                    .await
            })
            .await
        {
            Ok(bytes) => Ok(Some(bytes)),
            Err(misses) => match misses.into_iter().flatten().last() {
                Some(err) => Err(BlossomError::DownloadFailed(err)),
                None => Ok(None),
            },
        }
    }

    /// Download if available, returns None if not found or unreachable.
    pub async fn try_download(&self, hash: &str) -> Option<Vec<u8>> {
        self.try_download_result(hash).await.ok().flatten()
    }

    /// Fetch multiple blobs from one server via `POST /blob/batch`.
    /// Returns `Ok(None)` when the server does not support the batch endpoint.
    pub async fn download_batch_from_server(
        &self,
        server: &str,
        hashes: &[String],
    ) -> Result<Option<Vec<([u8; 32], Vec<u8>)>>, BlossomError> {
        if hashes.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let (requested, body) = prepare_batch_download_request(hashes)?;
        let mut lease =
            HedgeStreamingLease::new(Arc::new(AtomicUsize::new(0)), Arc::new(Notify::new()));
        self.download_batch_from_server_prepared(server, &requested, &body, &mut lease)
            .await
    }

    async fn download_batch_from_server_prepared(
        &self,
        server: &str,
        requested: &HashSet<[u8; 32]>,
        body: &[u8],
        lease: &mut HedgeStreamingLease,
    ) -> Result<Option<Vec<([u8; 32], Vec<u8>)>>, BlossomError> {
        let url = format!("{}/blob/batch", server.trim_end_matches('/'));

        let mut last_error = String::new();
        for attempt in 0..2 {
            lease.release();
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            let resp = match self
                .http
                .post(&url)
                .header(CONTENT_TYPE, "application/json")
                .header("Accept", BLOB_BATCH_DOWNLOAD_CONTENT_TYPE)
                .body(body.to_vec())
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    last_error = format!("{server}: {err}");
                    if Self::is_retryable_reqwest_error(&err) {
                        continue;
                    }
                    return Err(BlossomError::DownloadFailed(last_error));
                }
            };

            let status = resp.status();
            if status == StatusCode::NOT_FOUND
                || status == StatusCode::METHOD_NOT_ALLOWED
                || status == StatusCode::NOT_IMPLEMENTED
            {
                return Ok(None);
            }
            if !status.is_success() {
                last_error = format!("{server} returned {status}");
                if Self::is_retryable_status(status) {
                    continue;
                }
                return Err(BlossomError::DownloadFailed(last_error));
            }

            match batch_download::read_response(
                resp,
                requested,
                self.max_batch_download_bytes,
                lease.sublease(),
            )
            .await
            {
                Ok(items) => return Ok(Some(items)),
                Err(BlossomError::Http(err)) => {
                    last_error = format!("{server}: {err}");
                }
                Err(error) => return Err(error),
            }
        }

        Err(BlossomError::DownloadFailed(last_error))
    }

    /// Fetch multiple blobs across configured read servers via `POST /blob/batch`,
    /// hedging to secondary read servers if earlier servers stall.
    /// Returns `Ok(None)` if no read server supports the batch endpoint.
    pub async fn download_batch(
        &self,
        hashes: &[String],
    ) -> Result<Option<Vec<([u8; 32], Vec<u8>)>>, BlossomError> {
        if self.read_servers.is_empty() {
            return Err(BlossomError::NoServers);
        }
        if hashes.is_empty() {
            return Ok(Some(Vec::new()));
        }

        let (requested, body) = prepare_batch_download_request(hashes)?;
        let requested = Arc::new(requested);
        let body = Arc::new(body);

        match self
            .hedge_read_servers(|server, mut lease| {
                let requested = Arc::clone(&requested);
                let body = Arc::clone(&body);
                async move {
                    match self
                        .download_batch_from_server_prepared(&server, &requested, &body, &mut lease)
                        .await
                    {
                        Ok(Some(items)) if !items.is_empty() => HedgeOutcome::Win(items),
                        Ok(Some(_)) => HedgeOutcome::Continue(Ok(true)),
                        Ok(None) => HedgeOutcome::Continue(Ok(false)),
                        Err(err) => HedgeOutcome::Continue(Err(err)),
                    }
                }
            })
            .await
        {
            Ok(items) => Ok(Some(items)),
            Err(results) => {
                let mut saw_supported_empty = false;
                let mut last_error = None;
                for result in results {
                    match result {
                        Ok(true) => saw_supported_empty = true,
                        Ok(false) => {}
                        Err(err) => last_error = Some(err),
                    }
                }
                if saw_supported_empty {
                    Ok(Some(Vec::new()))
                } else if let Some(err) = last_error {
                    Err(err)
                } else {
                    Ok(None)
                }
            }
        }
    }

    async fn read_response_bytes_with_lease(
        resp: &mut reqwest::Response,
        lease: &mut HedgeStreamingLease,
    ) -> Result<Vec<u8>, reqwest::Error> {
        let mut bytes = resp
            .content_length()
            .and_then(|len| usize::try_from(len).ok())
            .map(|len| Vec::with_capacity(len.min(16 * 1024 * 1024)))
            .unwrap_or_default();
        loop {
            let next_chunk =
                match tokio::time::timeout(DOWNLOAD_BODY_STALL_HEDGE_DELAY, resp.chunk()).await {
                    Ok(chunk) => chunk?,
                    Err(_) => {
                        lease.release();
                        resp.chunk().await?
                    }
                };
            let Some(chunk) = next_chunk else {
                break;
            };
            lease.acquire();
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn hedge_read_servers<T, M, F, Fut>(&self, probe: F) -> Result<T, Vec<M>>
    where
        F: Fn(String, HedgeStreamingLease) -> Fut,
        Fut: std::future::Future<Output = HedgeOutcome<T, M>>,
    {
        use futures::stream::{FuturesUnordered, StreamExt};

        let active_streams = Arc::new(AtomicUsize::new(0));
        let stream_changed = Arc::new(Notify::new());
        let mut in_flight = FuturesUnordered::new();
        let mut next = 0usize;
        let mut misses = Vec::new();
        let mut hedge_deadline: Option<tokio::time::Instant> = None;

        macro_rules! launch_next {
            () => {{
                in_flight.push(probe(
                    self.read_servers[next].clone(),
                    HedgeStreamingLease::new(active_streams.clone(), stream_changed.clone()),
                ));
                next += 1;
                hedge_deadline = (next < self.read_servers.len())
                    .then(|| tokio::time::Instant::now() + DOWNLOAD_HEDGE_DELAY);
            }};
        }

        while !in_flight.is_empty() || next < self.read_servers.len() {
            if in_flight.is_empty() {
                launch_next!();
                continue;
            }

            let notified = stream_changed.notified();
            tokio::pin!(notified);
            let outcome =
                if next < self.read_servers.len() && active_streams.load(Ordering::Acquire) == 0 {
                    let deadline = *hedge_deadline
                        .get_or_insert_with(|| tokio::time::Instant::now() + DOWNLOAD_HEDGE_DELAY);
                    tokio::select! {
                        outcome = in_flight.next() => outcome,
                        _ = tokio::time::sleep_until(deadline) => {
                            if active_streams.load(Ordering::Acquire) == 0 {
                                launch_next!();
                            }
                            continue;
                        }
                        _ = &mut notified => {
                            if active_streams.load(Ordering::Acquire) > 0 {
                                hedge_deadline = None;
                            }
                            continue;
                        }
                    }
                } else {
                    hedge_deadline = None;
                    tokio::select! {
                        outcome = in_flight.next() => outcome,
                        _ = &mut notified, if next < self.read_servers.len() => continue,
                    }
                };
            match outcome {
                Some(HedgeOutcome::Win(value)) => return Ok(value),
                Some(HedgeOutcome::Continue(miss)) => {
                    misses.push(miss);
                    if active_streams.load(Ordering::Acquire) == 0 && next < self.read_servers.len()
                    {
                        launch_next!();
                    }
                }
                None => break,
            }
        }

        Err(misses)
    }

    fn is_retryable_reqwest_error(err: &reqwest::Error) -> bool {
        err.is_timeout() || err.is_connect() || err.is_request() || err.is_body()
    }

    async fn download_from_server_with_retry(
        &self,
        server: &str,
        hash: &str,
        mut lease: HedgeStreamingLease,
    ) -> HedgeOutcome<Vec<u8>, Option<String>> {
        let url = format!("{}/{}.bin", server.trim_end_matches('/'), hash);
        let mut last_error = String::new();

        for attempt in 0..DOWNLOAD_MAX_ATTEMPTS {
            lease.release();
            if attempt > 0 {
                let delay_ms = if attempt == 1 { 150 } else { 400 };
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }

            match self.http.get(&url).send().await {
                Ok(mut resp) if resp.status().is_success() => {
                    let x_source = resp
                        .headers()
                        .get("x-source")
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_string());

                    lease.acquire();
                    match Self::read_response_bytes_with_lease(&mut resp, &mut lease).await {
                        Ok(bytes) => {
                            let digest: [u8; 32] = Sha256::digest(&bytes).into();
                            let matches = {
                                let mut expected = [0u8; 32];
                                hex::decode_to_slice(hash, &mut expected)
                                    .is_ok_and(|()| digest == expected)
                            };
                            if matches {
                                if let Some(source) = x_source {
                                    debug!(
                                        "Downloaded {} ({} bytes) via {} [source: {}]",
                                        &hash[..12.min(hash.len())],
                                        bytes.len(),
                                        server,
                                        source
                                    );
                                } else {
                                    debug!(
                                        "Downloaded {} ({} bytes) from {}",
                                        &hash[..12.min(hash.len())],
                                        bytes.len(),
                                        server
                                    );
                                }
                                return HedgeOutcome::Win(bytes);
                            }
                            let computed = hex::encode(digest);
                            last_error = format!(
                                "hash mismatch from {}: expected {}, got {} ({} bytes received)",
                                server,
                                hash,
                                computed,
                                bytes.len()
                            );
                            warn!(
                                "Hash mismatch downloading {} from {}: got {} ({} bytes)",
                                hash,
                                server,
                                &computed[..12.min(computed.len())],
                                bytes.len()
                            );
                            return HedgeOutcome::Continue(Some(last_error));
                        }
                        Err(e) => {
                            lease.release();
                            last_error = format!("{server}: {e}");
                        }
                    }
                }
                Ok(resp)
                    if resp.status() == StatusCode::NOT_FOUND
                        || resp.status() == StatusCode::GONE =>
                {
                    debug!(
                        "Download {} from {} returned status {}",
                        hash,
                        server,
                        resp.status()
                    );
                    return HedgeOutcome::Continue(None);
                }
                Ok(resp) => {
                    let status = resp.status();
                    last_error = format!("{server} returned {status}");
                    debug!(
                        "Download {} from {} returned status {}",
                        hash, server, status
                    );
                    if !Self::is_retryable_status(status) {
                        return HedgeOutcome::Continue(Some(last_error));
                    }
                }
                Err(e) => {
                    last_error = format!("{server}: {e}");
                    if !Self::is_retryable_reqwest_error(&e) {
                        return HedgeOutcome::Continue(Some(last_error));
                    }
                }
            }
        }

        HedgeOutcome::Continue(Some(last_error))
    }

    async fn send_upload_body_request(
        &self,
        request: UploadBodyRequest,
    ) -> Result<reqwest::Response, BlossomError> {
        let UploadBodyRequest {
            method,
            url,
            auth_header,
            content_type,
            extra_headers,
            body,
        } = request;
        if self.upload_confirmation == UploadConfirmation::Descriptor {
            // The upload transport disables automatic redirects. A strict write
            // and its receipt must come from the originally selected writer.
            // Move `body` directly without cloning.
            return self
                .send_upload_body_once(
                    &url,
                    &method,
                    &auth_header,
                    &content_type,
                    &extra_headers,
                    body,
                )
                .await;
        }
        let mut current_url = Url::parse(&url)
            .map_err(|err| BlossomError::UploadFailed(format!("invalid upload URL: {err}")))?;

        let mut remaining_body = Some(body);
        for redirect_count in 0..=MAX_UPLOAD_REDIRECTS {
            let attempt_body = if redirect_count == MAX_UPLOAD_REDIRECTS {
                remaining_body.take().unwrap_or_default()
            } else {
                remaining_body.as_ref().cloned().unwrap_or_default()
            };
            let response = self
                .send_upload_body_once(
                    current_url.as_str(),
                    &method,
                    &auth_header,
                    &content_type,
                    &extra_headers,
                    attempt_body,
                )
                .await?;
            let status = response.status();
            if status != StatusCode::TEMPORARY_REDIRECT && status != StatusCode::PERMANENT_REDIRECT
            {
                return Ok(response);
            }

            if redirect_count == MAX_UPLOAD_REDIRECTS {
                return Err(BlossomError::UploadFailed(format!(
                    "upload redirected more than {MAX_UPLOAD_REDIRECTS} times"
                )));
            }

            let location = response
                .headers()
                .get(LOCATION)
                .ok_or_else(|| {
                    BlossomError::UploadFailed("upload redirect missing Location".to_string())
                })?
                .to_str()
                .map_err(|err| {
                    BlossomError::UploadFailed(format!("invalid upload redirect Location: {err}"))
                })?;
            let next_url = current_url.join(location).map_err(|err| {
                BlossomError::UploadFailed(format!("invalid upload redirect URL: {err}"))
            })?;

            if !trusted_upload_redirect(&current_url, &next_url) {
                return Err(BlossomError::UploadFailed(format!(
                    "refusing upload redirect from {} to {}",
                    current_url, next_url
                )));
            }

            debug!("Following trusted upload redirect to {}", next_url);
            current_url = next_url;
        }

        Err(BlossomError::UploadFailed(
            "unreachable upload redirect loop".to_string(),
        ))
    }

    async fn send_upload_body_once(
        &self,
        url: &str,
        method: &Method,
        auth_header: &str,
        content_type: &str,
        extra_headers: &[(&'static str, String)],
        body: Vec<u8>,
    ) -> Result<reqwest::Response, BlossomError> {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(auth_header).map_err(|err| {
                BlossomError::UploadFailed(format!("invalid Authorization header: {err}"))
            })?,
        );
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_str(content_type).map_err(|err| {
                BlossomError::UploadFailed(format!("invalid Content-Type header: {err}"))
            })?,
        );
        for (name, value) in extra_headers {
            headers.insert(
                *name,
                HeaderValue::from_str(value).map_err(|err| {
                    BlossomError::UploadFailed(format!("invalid {name} header: {err}"))
                })?,
            );
        }

        Ok(self
            .upload_http
            .request(method.clone(), url)
            .headers(headers)
            .body(body)
            .send()
            .await?)
    }

    /// Probe a blob's existence and byte length via HTTP `HEAD` across read servers
    /// (falling back to write servers when no read servers are configured).
    /// Returns `Some(Some(size))` if present with valid `Content-Length`,
    /// `Some(None)` if present without `Content-Length`, or `None` if absent/unknown.
    pub async fn head_readable(&self, hash: &str) -> Option<Option<u64>> {
        use futures::stream::{FuturesUnordered, StreamExt};

        let servers: &[String] = if !self.read_servers.is_empty() {
            &self.read_servers
        } else if !self.write_servers.is_empty() {
            &self.write_servers
        } else {
            return None;
        };

        let mut probes = FuturesUnordered::new();
        for server in servers {
            let url = format!("{}/{}.bin", server.trim_end_matches('/'), hash);
            let http = self.http.clone();
            probes.push(async move {
                let resp = http.head(&url).send().await.ok()?;
                let status = resp.status();
                if !status.is_success() {
                    return None;
                }
                if let Some(ct) = resp.headers().get("content-type") {
                    if ct
                        .to_str()
                        .is_ok_and(|ct_str| ct_str.starts_with("text/html"))
                    {
                        return None;
                    }
                }
                let content_length = resp
                    .headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok().and_then(|s| s.trim().parse::<u64>().ok()));
                if content_length == Some(0) {
                    return None;
                }
                Some(content_length)
            });
        }

        while let Some(outcome) = probes.next().await {
            if let Some(size_opt) = outcome {
                return Some(size_opt);
            }
        }
        None
    }

    fn upload_request_error(error: BlossomError) -> UploadAttemptError {
        match error {
            BlossomError::Http(error) => {
                if error.is_timeout() || error.is_connect() || error.is_request() || error.is_body()
                {
                    UploadAttemptError::retryable(error.to_string())
                } else {
                    UploadAttemptError::fatal(error.to_string())
                }
            }
            error => UploadAttemptError::fatal(error.to_string()),
        }
    }

    /// Upload to a single server
    /// Returns Ok(Uploaded) if uploaded, Ok(AlreadyExists) if already exists.
    async fn upload_to_server(
        &self,
        server: &str,
        data: &[u8],
        hash: &str,
        auth_header: &str,
    ) -> Result<UploadOutcome, UploadAttemptError> {
        let url = format!("{}/upload", server.trim_end_matches('/'));

        let resp = self
            .send_upload_body_request(UploadBodyRequest {
                method: Method::PUT,
                url,
                auth_header: auth_header.to_string(),
                content_type: "application/octet-stream".to_string(),
                extra_headers: vec![("x-sha-256", hash.to_string())],
                body: data.to_vec(),
            })
            .await
            .map_err(Self::upload_request_error)?;

        let status = resp.status();
        if self.upload_confirmation == UploadConfirmation::Descriptor && status.is_success() {
            if !matches!(status, StatusCode::OK | StatusCode::CREATED) {
                return Err(UploadAttemptError::fatal(format!(
                    "signed upload was not confirmed: {status}"
                )));
            }
            #[derive(Deserialize)]
            struct Receipt {
                sha256: String,
                size: u64,
            }
            let receipt: Receipt =
                bounded_descriptor_json(resp, UPLOAD_RECEIPT_MAX_BYTES, "upload receipt")
                    .await
                    .map_err(|err| UploadAttemptError::fatal(err.to_string()))?;
            if !receipt.sha256.eq_ignore_ascii_case(hash) || receipt.size != data.len() as u64 {
                return Err(UploadAttemptError::fatal(
                    "upload receipt did not match the submitted hash and size".into(),
                ));
            }
            return Ok(if status == StatusCode::CREATED {
                UploadOutcome::Uploaded
            } else {
                UploadOutcome::AlreadyExists
            });
        }
        if self.upload_confirmation != UploadConfirmation::Legacy
            && matches!(status, StatusCode::ACCEPTED | StatusCode::CONFLICT)
        {
            Err(UploadAttemptError::fatal(format!(
                "signed upload was not confirmed: {status}"
            )))
        } else if status == StatusCode::OK || status == StatusCode::CONFLICT {
            Ok(UploadOutcome::AlreadyExists)
        } else if status.is_success() {
            Ok(UploadOutcome::Uploaded)
        } else {
            let text = upload_error_text(resp, self.upload_confirmation).await;
            let detail = format!("{}: {}", status, text);
            if Self::is_retryable_status(status) {
                Err(UploadAttemptError::retryable(detail))
            } else {
                Err(UploadAttemptError::fatal(detail))
            }
        }
    }

    fn is_retryable_status(status: StatusCode) -> bool {
        status == StatusCode::REQUEST_TIMEOUT
            || status == StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error()
    }

    fn max_upload_retries() -> u32 {
        8
    }

    fn upload_retry_delay(attempt: u32) -> Duration {
        Duration::from_secs(1 << attempt.min(3))
    }

    async fn create_upload_auth(&self, hash: &str) -> Result<String, BlossomError> {
        self.create_upload_auth_for_hashes(std::iter::once(hash))
            .await
    }

    async fn create_upload_auth_for_hashes<'a, I>(&self, hashes: I) -> Result<String, BlossomError>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let hashes: Vec<String> = hashes.into_iter().map(|hash| hash.to_lowercase()).collect();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let expiration = now + 300; // 5 minutes

        let mut tags = vec![Tag::custom(
            TagKind::custom("t"),
            vec!["upload".to_string()],
        )];
        if hashes.len() <= 1 {
            tags.extend(
                hashes
                    .iter()
                    .map(|hash| Tag::custom(TagKind::custom("x"), vec![hash.to_string()])),
            );
        } else {
            tags.push(Tag::custom(
                TagKind::custom(BATCH_UPLOAD_HASH_LIST_AUTH_TAG),
                vec![batch_upload_hash_list_digest(
                    hashes.iter().map(String::as_str),
                )?],
            ));
        }
        tags.push(Tag::custom(
            TagKind::custom("expiration"),
            vec![expiration.to_string()],
        ));
        let event = EventBuilder::new(Kind::Custom(24242), "Upload")
            .tags(tags)
            .sign_with_keys(&self.keys)
            .map_err(|e| BlossomError::Signing(e.to_string()))?;

        let json = event.as_json();
        let encoded = base64::engine::general_purpose::STANDARD.encode(json);
        Ok(format!("Nostr {}", encoded))
    }
}

fn decode_upload_check_bitset(encoded: &str, count: usize) -> Option<Vec<bool>> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    if bytes.len() < count.div_ceil(8) {
        return None;
    }
    Some(
        (0..count)
            .map(|index| bytes[index / 8] & (1 << (index % 8)) != 0)
            .collect(),
    )
}

/// Compute SHA256 hash of data, returning hex string
pub fn compute_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn prepare_batch_download_request(
    hashes: &[String],
) -> Result<(HashSet<[u8; 32]>, Vec<u8>), BlossomError> {
    let mut requested = HashSet::with_capacity(hashes.len());
    for hash_hex in hashes {
        let mut hash = [0u8; 32];
        hex::decode_to_slice(hash_hex, &mut hash)
            .map_err(|_| BlossomError::DownloadFailed(format!("invalid batch hash: {hash_hex}")))?;
        requested.insert(hash);
    }
    let body = serde_json::to_vec(&UploadCheckRequest { hashes })
        .map_err(|err| BlossomError::DownloadFailed(err.to_string()))?;
    Ok((requested, body))
}

/// Decode a binary `POST /blob/batch` response (`HTBDV1\0\0`).
pub fn decode_binary_batch_download(
    bytes: &[u8],
) -> Result<Vec<([u8; 32], Vec<u8>)>, BlossomError> {
    if bytes.len() < 12 {
        return Err(BlossomError::DownloadFailed(
            "batch response too short".to_string(),
        ));
    }
    if &bytes[..8] != BLOB_BATCH_DOWNLOAD_MAGIC {
        return Err(BlossomError::DownloadFailed(
            "invalid batch response magic".to_string(),
        ));
    }

    let count = u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let mut offset = 12usize;
    let mut items = Vec::with_capacity(count.min(4096));

    for _ in 0..count {
        if bytes.len().saturating_sub(offset) < 40 {
            return Err(BlossomError::DownloadFailed(
                "truncated batch response entry header".to_string(),
            ));
        }
        let hash: [u8; 32] = bytes[offset..offset + 32].try_into().unwrap();
        offset += 32;
        let len = u64::from_be_bytes(bytes[offset..offset + 8].try_into().unwrap());
        offset += 8;
        let len = usize::try_from(len).map_err(|_| {
            BlossomError::DownloadFailed("batch response entry length too large".to_string())
        })?;
        if bytes.len().saturating_sub(offset) < len {
            return Err(BlossomError::DownloadFailed(
                "truncated batch response entry body".to_string(),
            ));
        }
        items.push((hash, bytes[offset..offset + len].to_vec()));
        offset += len;
    }

    if offset != bytes.len() {
        return Err(BlossomError::DownloadFailed(
            "batch response has trailing bytes".to_string(),
        ));
    }

    Ok(items)
}

enum HedgeOutcome<T, M> {
    Win(T),
    Continue(M),
}

/// Store implementation for Blossom (read-only, fetches from servers on demand)
#[cfg(feature = "store")]
mod store_impl {
    use super::*;
    use async_trait::async_trait;
    use futures::stream::{self, StreamExt};
    use hashtree_core::{store::slice_blob_range, to_hex, Hash, Store, StoreError};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::{Mutex, RwLock};
    use tokio::sync::watch;

    const DEFAULT_STORE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
    const STORE_BATCH_DOWNLOAD_CHUNK: usize = 256;
    const STORE_CONCURRENT_FETCHES: usize = 16;
    const LRU_TOUCH_STRIDE: u64 = 32;

    type InFlightGetOutcome = Result<Option<Arc<Vec<u8>>>, String>;
    type InFlightGetMap = Mutex<HashMap<Hash, watch::Receiver<Option<InFlightGetOutcome>>>>;

    struct InFlightGuard {
        map: Arc<InFlightGetMap>,
        hash: Hash,
    }

    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            if let Ok(mut guard) = self.map.lock() {
                guard.remove(&self.hash);
            }
        }
    }

    struct BoundedBlobCache {
        max_bytes: usize,
        total_bytes: usize,
        tick: u64,
        entries: HashMap<Hash, (Arc<Vec<u8>>, u64)>,
        order: BTreeMap<u64, Hash>,
    }

    impl BoundedBlobCache {
        fn new(max_bytes: usize) -> Self {
            Self {
                max_bytes,
                total_bytes: 0,
                tick: 0,
                entries: HashMap::new(),
                order: BTreeMap::new(),
            }
        }

        fn next_tick(&mut self) -> u64 {
            self.tick = self.tick.wrapping_add(1);
            self.tick
        }

        /// Fast shared-read lookup returning an `Arc<Vec<u8>>` plus whether the entry's
        /// LRU position is stale enough to merit a write-lock touch.
        fn get_arc(&self, hash: &Hash) -> Option<(Arc<Vec<u8>>, bool)> {
            if self.max_bytes == 0 {
                return None;
            }
            let (data, old_tick) = self.entries.get(hash)?;
            let needs_touch = self.total_bytes >= self.max_bytes / 2
                && self.tick.wrapping_sub(*old_tick) >= LRU_TOUCH_STRIDE;
            Some((Arc::clone(data), needs_touch))
        }

        fn touch(&mut self, hash: &Hash) {
            if self.max_bytes == 0 {
                return;
            }
            let new_tick = self.next_tick();
            if let Some((_, old_tick)) = self.entries.get_mut(hash) {
                let prev = std::mem::replace(old_tick, new_tick);
                self.order.remove(&prev);
                self.order.insert(new_tick, *hash);
            }
        }

        fn len_of(&self, hash: &Hash) -> Option<u64> {
            if self.max_bytes == 0 {
                return None;
            }
            self.entries.get(hash).map(|(d, _)| d.len() as u64)
        }

        fn contains(&self, hash: &Hash) -> bool {
            self.max_bytes > 0 && self.entries.contains_key(hash)
        }

        fn can_retain(&self, len: usize) -> bool {
            self.max_bytes != 0 && len <= self.max_bytes
        }

        fn insert_arc(&mut self, hash: Hash, data: Arc<Vec<u8>>) -> bool {
            debug_assert!(self.can_retain(data.len()));
            if self.entries.contains_key(&hash) {
                return false;
            }
            while self.total_bytes.saturating_add(data.len()) > self.max_bytes {
                let Some((&oldest_tick, &oldest_hash)) = self.order.iter().next() else {
                    break;
                };
                self.order.remove(&oldest_tick);
                if let Some((removed, _)) = self.entries.remove(&oldest_hash) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.len());
                }
            }
            let tick = self.next_tick();
            self.total_bytes += data.len();
            self.entries.insert(hash, (data, tick));
            self.order.insert(tick, hash);
            true
        }

        fn remove(&mut self, hash: &Hash) -> bool {
            if let Some((data, tick)) = self.entries.remove(hash) {
                self.order.remove(&tick);
                self.total_bytes = self.total_bytes.saturating_sub(data.len());
                true
            } else {
                false
            }
        }
    }

    /// Blossom-backed store (read-only with bounded in-memory LRU cache)
    ///
    /// Fetches data from Blossom servers on demand and caches recently read blobs
    /// up to `max_cache_bytes` (64 MiB by default).
    /// Writes use memory only and fail if the cache is disabled or the blob
    /// exceeds its capacity. Upload separately for remote persistence.
    pub struct BlossomStore {
        client: BlossomClient,
        cache: RwLock<BoundedBlobCache>,
        in_flight_gets: Arc<InFlightGetMap>,
    }

    impl BlossomStore {
        pub fn new(client: BlossomClient) -> Self {
            Self {
                client,
                cache: RwLock::new(BoundedBlobCache::new(DEFAULT_STORE_CACHE_MAX_BYTES)),
                in_flight_gets: Arc::new(Mutex::new(HashMap::new())),
            }
        }

        /// Create with servers (convenience constructor)
        pub fn with_servers(keys: nostr::Keys, servers: Vec<String>) -> Self {
            let client = BlossomClient::new(keys).with_servers(servers);
            Self::new(client)
        }

        /// Cap the in-memory blob cache in bytes (`0` disables in-memory caching).
        pub fn with_max_cache_bytes(self, max_bytes: usize) -> Self {
            Self {
                client: self.client,
                cache: RwLock::new(BoundedBlobCache::new(max_bytes)),
                in_flight_gets: Arc::new(Mutex::new(HashMap::new())),
            }
        }

        /// Current bytes held in the in-memory blob cache.
        pub fn cached_bytes(&self) -> usize {
            self.cache.read().unwrap().total_bytes
        }

        /// Get underlying client
        pub fn client(&self) -> &BlossomClient {
            &self.client
        }

        fn get_cached_arc(&self, hash: &Hash) -> Option<Arc<Vec<u8>>> {
            let (arc, needs_touch) = self.cache.read().unwrap().get_arc(hash)?;
            if needs_touch {
                self.cache.write().unwrap().touch(hash);
            }
            Some(arc)
        }

        async fn download_coalesced(&self, hash: Hash) -> Result<Option<Arc<Vec<u8>>>, StoreError> {
            enum Role {
                Leader(watch::Sender<Option<InFlightGetOutcome>>),
                Waiter(watch::Receiver<Option<InFlightGetOutcome>>),
            }

            let role = {
                let mut map = self.in_flight_gets.lock().unwrap();
                if let Some(rx) = map.get(&hash) {
                    Role::Waiter(rx.clone())
                } else {
                    let (tx, rx) = watch::channel(None);
                    map.insert(hash, rx);
                    Role::Leader(tx)
                }
            };

            match role {
                Role::Leader(tx) => {
                    let _guard = InFlightGuard {
                        map: Arc::clone(&self.in_flight_gets),
                        hash,
                    };
                    let key = to_hex(&hash);
                    let shared: InFlightGetOutcome =
                        match self.client.try_download_result(&key).await {
                            Ok(Some(data)) => {
                                let arc = Arc::new(data);
                                {
                                    let mut cache = self.cache.write().unwrap();
                                    if cache.can_retain(arc.len()) && !cache.contains(&hash) {
                                        cache.insert_arc(hash, Arc::clone(&arc));
                                    }
                                }
                                Ok(Some(arc))
                            }
                            Ok(None) => Ok(None),
                            Err(err) => Err(err.to_string()),
                        };
                    let _ = tx.send(Some(shared.clone()));
                    shared.map_err(StoreError::Other)
                }
                Role::Waiter(mut rx) => {
                    let waited = match rx.wait_for(|v| v.is_some()).await {
                        Ok(guard) => guard.as_ref().cloned(),
                        Err(_) => None,
                    };
                    match waited {
                        Some(outcome) => outcome.map_err(StoreError::Other),
                        None => {
                            let key = to_hex(&hash);
                            match self.client.try_download_result(&key).await {
                                Ok(Some(data)) => Ok(Some(Arc::new(data))),
                                Ok(None) => Ok(None),
                                Err(err) => Err(StoreError::Other(err.to_string())),
                            }
                        }
                    }
                }
            }
        }
    }

    #[async_trait]
    impl Store for BlossomStore {
        async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
            let mut cache = self.cache.write().unwrap();
            if !cache.can_retain(data.len()) {
                return Err(StoreError::Other(format!(
                    "cannot cache {} bytes with a {}-byte limit",
                    data.len(),
                    cache.max_bytes
                )));
            }
            Ok(cache.insert_arc(hash, Arc::new(data)))
        }

        async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
            if items.is_empty() {
                return Ok(0);
            }
            let mut cache = self.cache.write().unwrap();
            let mut inserted = 0usize;
            for (hash, data) in items {
                if !cache.can_retain(data.len()) {
                    return Err(StoreError::Other(format!(
                        "cannot cache {} bytes with a {}-byte limit",
                        data.len(),
                        cache.max_bytes
                    )));
                }
                if cache.insert_arc(hash, Arc::new(data)) {
                    inserted += 1;
                }
            }
            Ok(inserted)
        }

        async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
            if let Some(arc) = self.get_cached_arc(hash) {
                return Ok(Some((*arc).clone()));
            }
            Ok(self
                .download_coalesced(*hash)
                .await?
                .map(|arc| Arc::try_unwrap(arc).unwrap_or_else(|shared| (*shared).clone())))
        }

        fn supports_batch_get(&self) -> bool {
            true
        }

        async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
            if hashes.is_empty() {
                return Ok(Vec::new());
            }

            let mut results: Vec<Option<Vec<u8>>> = vec![None; hashes.len()];
            let mut missing_by_hash: HashMap<Hash, Vec<usize>> = HashMap::new();
            let mut cached_arcs: Vec<(usize, Arc<Vec<u8>>)> = Vec::new();
            {
                let cache = self.cache.read().unwrap();
                for (idx, hash) in hashes.iter().enumerate() {
                    if let Some((arc, _)) = cache.get_arc(hash) {
                        cached_arcs.push((idx, arc));
                    } else {
                        missing_by_hash.entry(*hash).or_default().push(idx);
                    }
                }
            }
            for (idx, arc) in cached_arcs {
                results[idx] = Some((*arc).clone());
            }
            if missing_by_hash.is_empty() {
                return Ok(results);
            }

            let unique_missing: Vec<Hash> = missing_by_hash.keys().copied().collect();
            let mut fetched: HashMap<Hash, Arc<Vec<u8>>> =
                HashMap::with_capacity(unique_missing.len());

            // Prefer `POST /blob/batch` in bounded chunks; fall back to concurrent
            // single GETs if servers do not support the batch endpoint.
            let mut batch_supported = !self.client.read_servers.is_empty();
            let mut fallback_hashes: Vec<Hash> = Vec::new();
            if batch_supported {
                for chunk in unique_missing.chunks(STORE_BATCH_DOWNLOAD_CHUNK) {
                    if !batch_supported {
                        fallback_hashes.extend_from_slice(chunk);
                        continue;
                    }
                    let hex_hashes: Vec<String> = chunk.iter().map(to_hex).collect();
                    match self.client.download_batch(&hex_hashes).await {
                        Ok(Some(items)) => {
                            let mut cache = self.cache.write().unwrap();
                            for (hash, data) in items {
                                let arc = Arc::new(data);
                                if cache.can_retain(arc.len()) && !cache.contains(&hash) {
                                    cache.insert_arc(hash, Arc::clone(&arc));
                                }
                                fetched.insert(hash, arc);
                            }
                        }
                        Ok(None) => {
                            batch_supported = false;
                            fallback_hashes.extend_from_slice(chunk);
                        }
                        Err(_) => {
                            // Fall back to individual coalesced GETs for this chunk.
                            fallback_hashes.extend_from_slice(chunk);
                        }
                    }
                }
            } else {
                fallback_hashes = unique_missing;
            }

            if !fallback_hashes.is_empty() {
                let mut stream = stream::iter(
                    fallback_hashes
                        .into_iter()
                        .map(|hash| async move { (hash, self.download_coalesced(hash).await) }),
                )
                .buffer_unordered(STORE_CONCURRENT_FETCHES);
                while let Some((hash, outcome)) = stream.next().await {
                    if let Some(arc) = outcome? {
                        fetched.insert(hash, arc);
                    }
                }
            }

            for (hash, indices) in missing_by_hash {
                if let Some(arc) = fetched.remove(&hash) {
                    let mut idx_iter = indices.into_iter().peekable();
                    while let Some(idx) = idx_iter.next() {
                        if idx_iter.peek().is_none() {
                            results[idx] = Some(
                                Arc::try_unwrap(arc).unwrap_or_else(|shared| (*shared).clone()),
                            );
                            break;
                        } else {
                            results[idx] = Some((*arc).clone());
                        }
                    }
                }
            }

            Ok(results)
        }

        async fn get_range(
            &self,
            hash: &Hash,
            start: u64,
            end_inclusive: u64,
        ) -> Result<Option<Vec<u8>>, StoreError> {
            if let Some(arc) = self.get_cached_arc(hash) {
                return Ok(Some(slice_blob_range(&arc, start, end_inclusive)?));
            }
            let Some(arc) = self.download_coalesced(*hash).await? else {
                return Ok(None);
            };
            Ok(Some(slice_blob_range(&arc, start, end_inclusive)?))
        }

        async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
            if let Some(len) = self.cache.read().unwrap().len_of(hash) {
                return Ok(Some(len));
            }
            let key = to_hex(hash);
            match self.client.head_readable(&key).await {
                Some(Some(size)) => Ok(Some(size)),
                Some(None) => Ok(self
                    .download_coalesced(*hash)
                    .await?
                    .map(|d| d.len() as u64)),
                None => Ok(None),
            }
        }

        async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
            if self.cache.read().unwrap().contains(hash) {
                return Ok(true);
            }
            let key = to_hex(hash);
            Ok(self.client.head_readable(&key).await.is_some())
        }

        async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
            if hashes.is_empty() {
                return Ok(Vec::new());
            }
            let mut results = vec![false; hashes.len()];
            let mut missing_by_hash: HashMap<Hash, Vec<usize>> = HashMap::new();
            {
                let cache = self.cache.read().unwrap();
                for (idx, hash) in hashes.iter().enumerate() {
                    if cache.contains(hash) {
                        results[idx] = true;
                    } else {
                        missing_by_hash.entry(*hash).or_default().push(idx);
                    }
                }
            }
            if missing_by_hash.is_empty() {
                return Ok(results);
            }

            let unique_missing: Vec<Hash> = missing_by_hash.keys().copied().collect();
            let mut stream = stream::iter(unique_missing.into_iter().map(|hash| async move {
                let key = to_hex(&hash);
                (hash, self.client.head_readable(&key).await.is_some())
            }))
            .buffer_unordered(STORE_CONCURRENT_FETCHES);
            while let Some((hash, present)) = stream.next().await {
                if present {
                    if let Some(indices) = missing_by_hash.get(&hash) {
                        for &idx in indices {
                            results[idx] = true;
                        }
                    }
                }
            }
            Ok(results)
        }

        async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
            Ok(self.cache.write().unwrap().remove(hash))
        }

        async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
            if hashes.is_empty() {
                return Ok(0);
            }
            let mut cache = self.cache.write().unwrap();
            let mut deleted = 0usize;
            for hash in hashes {
                if cache.remove(&hash) {
                    deleted += 1;
                }
            }
            Ok(deleted)
        }
    }
}

#[cfg(feature = "store")]
pub use store_impl::BlossomStore;

#[cfg(test)]
mod tests {
    mod batch_download;

    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    struct TestUploadServer {
        url: String,
        request_count: Arc<AtomicUsize>,
        done: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    struct TestBodyServer {
        url: String,
        done: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    struct TestRedirectBodyServer {
        url: String,
        saw_redirect_opt_in: Arc<std::sync::atomic::AtomicBool>,
        saw_authorization: Arc<std::sync::atomic::AtomicBool>,
        done: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    #[test]
    fn upload_transport_preference_survives_timeout_rebuild() {
        let default_client = BlossomClient::new_empty(Keys::generate());
        assert!(default_client.upload_http1_only);

        let client = BlossomClient::new_empty(Keys::generate())
            .with_upload_http1_only()
            .with_timeout(Duration::from_secs(60));

        assert!(client.upload_http1_only);

        let client = BlossomClient::new_empty(Keys::generate())
            .with_upload_http2_auto()
            .with_timeout(Duration::from_secs(60));

        assert!(!client.upload_http1_only);
    }

    #[test]
    fn dns_override_survives_timeout_and_transport_rebuilds() {
        let addr = "127.0.0.1:443".parse().unwrap();
        let client = BlossomClient::new_empty(Keys::generate())
            .with_dns_override("upload.example", vec![addr])
            .danger_accept_invalid_certs(true)
            .with_upload_http2_auto()
            .with_timeout(Duration::from_secs(60))
            .with_upload_http1_only();

        assert_eq!(
            client.dns_overrides,
            vec![("upload.example".to_string(), vec![addr])]
        );
        assert!(client.upload_http1_only);
        assert!(client.danger_accept_invalid_certs);
    }

    impl TestUploadServer {
        fn new(statuses: Vec<u16>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            let addr = listener.local_addr().expect("local addr");
            let request_count = Arc::new(AtomicUsize::new(0));
            let request_count_for_thread = Arc::clone(&request_count);
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();

            thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                for status in statuses {
                    let (mut stream, _) = listener.accept().expect("accept request");
                    request_count_for_thread.fetch_add(1, Ordering::SeqCst);
                    let mut request = Vec::new();
                    let header_end = loop {
                        let bytes = stream.read(&mut buffer).expect("read request");
                        if bytes == 0 {
                            break None;
                        }
                        request.extend_from_slice(&buffer[..bytes]);
                        if let Some(pos) =
                            request.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            break Some(pos + 4);
                        }
                    };

                    if let Some(header_end) = header_end {
                        let headers = String::from_utf8_lossy(&request[..header_end]);
                        let content_length = headers.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        });
                        if let Some(content_length) = content_length {
                            let mut remaining = content_length
                                .saturating_sub(request.len().saturating_sub(header_end));
                            while remaining > 0 {
                                let bytes = stream.read(&mut buffer).expect("drain body");
                                if bytes == 0 {
                                    break;
                                }
                                remaining = remaining.saturating_sub(bytes);
                            }
                        }
                    }

                    let reason = match status {
                        200 => "OK",
                        403 => "Forbidden",
                        201 => "Created",
                        202 => "Accepted",
                        409 => "Conflict",
                        429 => "Too Many Requests",
                        500 => "Internal Server Error",
                        503 => "Service Unavailable",
                        _ => "Test Status",
                    };
                    let body = format!("status {status}");
                    write!(
                        stream,
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .expect("write response");
                    stream.flush().expect("flush response");
                }

                let _ = done_tx.send(());
            });

            Self {
                url: format!("http://{}", addr),
                request_count,
                done: Some(done_rx),
            }
        }

        async fn wait_for_requests(&mut self) {
            if let Some(done) = self.done.take() {
                let _ = done.await;
            }
        }

        fn request_count(&self) -> usize {
            self.request_count.load(Ordering::SeqCst)
        }
    }

    impl TestBodyServer {
        fn new<T>(responses: Vec<(u16, T)>) -> Self
        where
            T: Into<String>,
        {
            Self::with_headers(responses, String::new())
        }

        fn with_headers<T: Into<String>>(responses: Vec<(u16, T)>, headers: String) -> Self {
            let responses: Vec<(u16, String)> = responses
                .into_iter()
                .map(|(status, body)| (status, body.into()))
                .collect();
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            let addr = listener.local_addr().expect("local addr");
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();

            thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                for (status, body) in responses {
                    let (mut stream, _) = listener.accept().expect("accept request");
                    drain_http_request(&mut stream, &mut buffer);
                    let reason = match status {
                        200 => "OK",
                        404 => "Not Found",
                        405 => "Method Not Allowed",
                        429 => "Too Many Requests",
                        500 => "Internal Server Error",
                        _ => "Test Status",
                    };
                    let write_result = write!(
                        stream,
                        "HTTP/1.1 {status} {reason}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .and_then(|()| stream.flush());
                    if let Err(error) = write_result {
                        assert!(
                            matches!(
                                error.kind(),
                                std::io::ErrorKind::BrokenPipe
                                    | std::io::ErrorKind::ConnectionReset
                            ),
                            "write response: {error}"
                        );
                    }
                }

                let _ = done_tx.send(());
            });

            Self {
                url: format!("http://{}", addr),
                done: Some(done_rx),
            }
        }

        async fn wait_for_requests(&mut self) {
            if let Some(done) = self.done.take() {
                let _ = done.await;
            }
        }
    }

    impl TestRedirectBodyServer {
        fn new(success_body: String) -> Self {
            let redirect_listener =
                TcpListener::bind("127.0.0.1:0").expect("bind redirect test server");
            let redirect_addr = redirect_listener.local_addr().expect("redirect local addr");
            let target_listener =
                TcpListener::bind("127.0.0.1:0").expect("bind redirect target server");
            let target_addr = target_listener.local_addr().expect("target local addr");
            let saw_redirect_opt_in = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let saw_authorization = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let saw_redirect_opt_in_for_thread = Arc::clone(&saw_redirect_opt_in);
            let saw_authorization_for_thread = Arc::clone(&saw_authorization);
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();

            thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                let target_url = format!("http://{target_addr}/upload/batch-binary");

                let (mut redirect_stream, _) =
                    redirect_listener.accept().expect("accept redirect request");
                let redirect_request = read_http_request(&mut redirect_stream, &mut buffer);
                let redirect_header_end = redirect_request
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|index| index + 4)
                    .unwrap_or(redirect_request.len());
                let redirect_headers =
                    String::from_utf8_lossy(&redirect_request[..redirect_header_end]);
                let has_redirect_opt_in = redirect_headers.lines().any(|line| {
                    line.to_ascii_lowercase()
                        .starts_with("x-hashtree-upload-redirect:")
                });
                saw_redirect_opt_in_for_thread
                    .store(has_redirect_opt_in, std::sync::atomic::Ordering::SeqCst);
                write!(
                    redirect_stream,
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .expect("write redirect response");
                redirect_stream.flush().expect("flush redirect response");

                let (mut target_stream, _) =
                    target_listener.accept().expect("accept redirected request");
                let request = read_http_request(&mut target_stream, &mut buffer);
                let header_end = request
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|index| index + 4)
                    .unwrap_or(request.len());
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let has_authorization = headers
                    .lines()
                    .any(|line| line.to_ascii_lowercase().starts_with("authorization:"));
                saw_authorization_for_thread
                    .store(has_authorization, std::sync::atomic::Ordering::SeqCst);

                if has_authorization {
                    write!(
                        target_stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        success_body.len(),
                        success_body
                    )
                    .expect("write redirected success response");
                } else {
                    let body = r#"{"error":"missing authorization"}"#;
                    write!(
                        target_stream,
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .expect("write redirected failure response");
                }
                target_stream.flush().expect("flush target response");

                let _ = done_tx.send(());
            });

            Self {
                url: format!("http://{redirect_addr}"),
                saw_redirect_opt_in,
                saw_authorization,
                done: Some(done_rx),
            }
        }

        async fn wait_for_requests(&mut self) {
            if let Some(done) = self.done.take() {
                let _ = done.await;
            }
        }

        fn saw_authorization(&self) -> bool {
            self.saw_authorization
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        fn saw_redirect_opt_in(&self) -> bool {
            self.saw_redirect_opt_in
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn read_http_request(stream: &mut std::net::TcpStream, buffer: &mut [u8; 8192]) -> Vec<u8> {
        let mut request = Vec::new();
        let header_end = loop {
            let bytes = stream.read(buffer).expect("read request");
            if bytes == 0 {
                break None;
            }
            request.extend_from_slice(&buffer[..bytes]);
            if let Some(pos) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break Some(pos + 4);
            }
        };

        if let Some(header_end) = header_end {
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            });
            if let Some(content_length) = content_length {
                let mut remaining =
                    content_length.saturating_sub(request.len().saturating_sub(header_end));
                while remaining > 0 {
                    let bytes = stream.read(buffer).expect("drain body");
                    if bytes == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..bytes]);
                    remaining = remaining.saturating_sub(bytes);
                }
            }
        }

        request
    }

    fn drain_http_request(stream: &mut std::net::TcpStream, buffer: &mut [u8; 8192]) {
        let _ = read_http_request(stream, buffer);
    }

    #[test]
    fn test_compute_sha256() {
        let hash = compute_sha256(b"hello world");
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[test]
    fn test_client_builder() {
        let keys = Keys::generate();
        let client = BlossomClient::new(keys)
            .with_servers(vec!["https://example.com".to_string()])
            .with_timeout(Duration::from_secs(60));

        assert_eq!(client.servers().len(), 1);
    }

    #[tokio::test]
    async fn test_exists_on_server() {
        let keys = Keys::generate();
        let client = BlossomClient::new(keys).with_servers(vec!["https://example.com".to_string()]);

        // Method should exist and return bool
        let result = client
            .exists_on_server("abc123", "https://example.com")
            .await;
        assert!(!result); // Non-existent hash
    }

    #[tokio::test]
    async fn test_check_on_server_distinguishes_missing_from_unknown() {
        let mut missing_server = TestUploadServer::new(vec![404]);
        let mut unknown_server = TestUploadServer::new(vec![503]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);

        assert_eq!(
            client.check_on_server("abc123", &missing_server.url).await,
            BlobAvailability::Missing
        );
        assert_eq!(
            client.check_on_server("abc123", &unknown_server.url).await,
            BlobAvailability::Unknown
        );

        missing_server.wait_for_requests().await;
        unknown_server.wait_for_requests().await;
    }

    #[tokio::test]
    async fn test_check_uploads_on_server_decodes_present_hashes() {
        let mut server = TestBodyServer::new(vec![(200, r#"{"count":3,"present":"Ag=="}"#)]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);
        let hashes = vec!["00".repeat(32), "11".repeat(32), "22".repeat(32)];

        let present = client
            .check_uploads_on_server(&hashes, &server.url)
            .await
            .expect("upload check response");

        assert_eq!(present.len(), 1);
        assert!(present.contains(&hashes[1]));
        server.wait_for_requests().await;
    }

    #[tokio::test]
    async fn test_check_uploads_on_server_returns_none_when_unsupported() {
        let mut server = TestBodyServer::new(vec![(404, r#"{"error":"not found"}"#)]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);
        let hashes = vec!["00".repeat(32)];

        assert!(client
            .check_uploads_on_server(&hashes, &server.url)
            .await
            .is_none());
        server.wait_for_requests().await;
    }

    #[tokio::test]
    async fn test_batch_receipt_covers_each_requested_hash_and_bounds_uploaded() {
        let client = BlossomClient::new_empty(Keys::generate());
        let first = BatchUploadItem::new(compute_sha256(b"first"), b"first".to_vec());
        let second = BatchUploadItem::new(compute_sha256(b"second"), b"second".to_vec());
        let requested = [first.clone(), second.clone(), first.clone()];
        for (uploaded, receipts, valid) in [
            (2, [&first.hash, &first.hash, &second.hash], true),
            (2, [&first.hash, &second.hash, &second.hash], false),
            (3, [&first.hash, &first.hash, &second.hash], false),
            (4, [&first.hash, &first.hash, &second.hash], false),
        ] {
            let descriptors: Vec<_> = receipts
                .iter()
                .map(|hash| serde_json::json!({"sha256": hash}))
                .collect();
            let response =
                serde_json::json!({"uploaded": uploaded, "blobs": descriptors}).to_string();
            let mut server = TestBodyServer::new(vec![(200, response)]);
            let result = client.upload_batch_to_server(&server.url, &requested).await;
            assert_eq!(
                result.is_ok(),
                valid,
                "invalid batch receipt handling: {result:?}"
            );
            server.wait_for_requests().await;
        }
    }

    #[tokio::test]
    async fn test_upload_batch_to_server_accepts_batch_response() {
        let first = b"first batch blob".to_vec();
        let second = b"second batch blob".to_vec();
        let first_hash = compute_sha256(&first);
        let second_hash = compute_sha256(&second);
        let response = format!(
            r#"{{"uploaded":2,"blobs":[{{"sha256":"{}"}},{{"sha256":"{}"}}]}}"#,
            first_hash, second_hash
        );
        let mut server = TestBodyServer::new(vec![(200, response)]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);
        let items = vec![
            BatchUploadItem::new(first_hash, first),
            BatchUploadItem::new(second_hash, second),
        ];

        let result = client
            .upload_batch_to_server(&server.url, &items)
            .await
            .expect("batch upload")
            .expect("batch endpoint supported");

        assert_eq!(result.accepted, 2);
        assert_eq!(result.uploaded, 2);
        server.wait_for_requests().await;
    }

    #[tokio::test]
    async fn test_upload_binary_batch_to_server_accepts_batch_response() {
        let first = b"first binary batch blob".to_vec();
        let second = b"second binary batch blob".to_vec();
        let first_hash = compute_sha256(&first);
        let second_hash = compute_sha256(&second);
        let response = format!(
            r#"{{"uploaded":2,"blobs":[{{"sha256":"{}"}},{{"sha256":"{}"}}]}}"#,
            first_hash, second_hash
        );
        let mut server = TestBodyServer::new(vec![(200, response)]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);
        let items = vec![
            BatchUploadItem::new(first_hash, first),
            BatchUploadItem::new(second_hash, second),
        ];

        let result = client
            .upload_binary_batch_to_server(&server.url, &items)
            .await
            .expect("binary batch upload")
            .expect("binary batch endpoint supported");

        assert_eq!(result.accepted, 2);
        assert_eq!(result.uploaded, 2);
        server.wait_for_requests().await;
    }

    #[tokio::test]
    async fn test_upload_binary_batch_to_server_preserves_auth_on_trusted_redirect() {
        let data = b"redirected binary batch blob".to_vec();
        let hash = compute_sha256(&data);
        let response = format!(r#"{{"uploaded":1,"blobs":[{{"sha256":"{}"}}]}}"#, hash);
        let mut server = TestRedirectBodyServer::new(response);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);

        let result = client
            .upload_binary_batch_to_server(&server.url, &[BatchUploadItem::new(hash, data)])
            .await
            .expect("redirected binary batch upload")
            .expect("binary batch endpoint supported");

        assert_eq!(result.accepted, 1);
        assert_eq!(result.uploaded, 1);
        server.wait_for_requests().await;
        assert!(!server.saw_redirect_opt_in());
        assert!(server.saw_authorization());
    }

    #[tokio::test]
    async fn strict_receipts_do_not_follow_writer_or_root_redirects() {
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut server = TestBodyServer::with_headers(
            vec![(307, ""), (307, ""), (307, ""), (202, "queued")],
            format!(
                "Location: http://{}/storage\r\n",
                other.local_addr().unwrap()
            ),
        );
        let client = BlossomClient::new_empty(Keys::generate())
            .with_write_servers(vec![server.url.clone()])
            .with_timeout(Duration::from_secs(1))
            .with_confirmed_upload_receipts();
        let data = b"signed fixture upload";
        let hash = compute_sha256(data);
        let items = [BatchUploadItem::new(hash.clone(), data.to_vec())];
        let requests = async {
            assert!(client.upload_if_missing(data).await.is_err());
            assert!(client
                .upload_binary_batch_to_server(&server.url, &items)
                .await
                .is_err());
            assert_eq!(
                client.check_on_server(&hash, &server.url).await,
                BlobAvailability::Unknown
            );
            assert_eq!(
                client.check_on_server(&hash, &server.url).await,
                BlobAvailability::Unknown,
                "queued root reads cannot confirm availability"
            );
            server.wait_for_requests().await;
        };
        tokio::select! {
            biased;
            _ = other.accept() => panic!("another origin received a connection for the confirmed upload or root check"),
            () = requests => {}
        }
    }

    #[tokio::test]
    async fn strict_receipts_bound_batch_json_and_error_details() {
        let data = b"archived fixture";
        let hash = compute_sha256(data);
        let receipt = serde_json::json!({"uploaded": 1, "blobs": [{"sha256": hash}], "metadata": " ".repeat(128 * 1024)}).to_string();
        let diagnostic = format!("storage error {} tail-sentinel", "x".repeat(16 * 1024));
        let mut server = TestBodyServer::new(vec![
            (200, receipt),
            (400, diagnostic.clone()),
            (400, diagnostic),
        ]);
        let client = BlossomClient::new_empty(Keys::generate())
            .with_write_servers(vec![server.url.clone()])
            .with_confirmed_upload_receipts();
        let items = [BatchUploadItem::new(hash, data.to_vec())];
        let oversized = client
            .upload_binary_batch_to_server(&server.url, &items)
            .await
            .unwrap_err();
        assert!(oversized.to_string().contains("byte limit"), "{oversized}");
        let batch_error = client
            .upload_json_batch_to_server(&server.url, &items)
            .await
            .unwrap_err()
            .to_string();
        let single_error = client
            .upload_if_missing(data)
            .await
            .unwrap_err()
            .to_string();
        for error in [batch_error, single_error] {
            assert!(error.contains("400") && error.contains("storage error"));
            assert!(!error.contains("tail-sentinel") && error.len() < 8 * 1024);
        }
        server.wait_for_requests().await;
    }

    #[test]
    fn test_upload_redirect_trust_rejects_cross_host_https() {
        let from = Url::parse("https://upload.example/upload").unwrap();
        let to = Url::parse("https://upload-direct.example/upload").unwrap();

        assert!(!trusted_upload_redirect(&from, &to));
    }

    #[test]
    fn test_upload_redirect_trust_allows_same_host_https_upgrade() {
        let from = Url::parse("http://upload.example/upload").unwrap();
        let to = Url::parse("https://upload.example/upload").unwrap();

        assert!(trusted_upload_redirect(&from, &to));
    }

    #[test]
    fn test_encode_binary_batch_upload_body_shape() {
        let data = b"binary body shape".to_vec();
        let hash = compute_sha256(&data);
        let mut item = BatchUploadItem::new(hash.clone(), data.clone());
        item.content_type = Some("application/octet-stream".to_string());

        let body = encode_binary_batch_upload(&[item]).expect("binary batch body");
        let expected_hash = hex::decode(hash).expect("hash bytes");
        let content_type = b"application/octet-stream";
        let header_len = BINARY_BATCH_UPLOAD_MAGIC.len() + 4;

        assert_eq!(
            &body[..BINARY_BATCH_UPLOAD_MAGIC.len()],
            BINARY_BATCH_UPLOAD_MAGIC
        );
        assert_eq!(
            u32::from_be_bytes(
                body[BINARY_BATCH_UPLOAD_MAGIC.len()..header_len]
                    .try_into()
                    .unwrap()
            ),
            1
        );
        assert_eq!(&body[header_len..header_len + 32], expected_hash.as_slice());
        assert_eq!(
            u16::from_be_bytes(body[header_len + 32..header_len + 34].try_into().unwrap()),
            content_type.len() as u16
        );
        assert_eq!(
            u64::from_be_bytes(body[header_len + 34..header_len + 42].try_into().unwrap()),
            data.len() as u64
        );
        assert_eq!(
            &body[header_len + 42..header_len + 42 + content_type.len()],
            content_type
        );
        assert_eq!(
            &body[header_len + 42 + content_type.len()..],
            data.as_slice()
        );
    }

    #[tokio::test]
    async fn test_batch_upload_auth_uses_compact_hash_list_digest() {
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);
        let hashes = (0..128)
            .map(|index| {
                let mut data = vec![0u8; 32];
                data[0] = index as u8;
                hex::encode(data)
            })
            .collect::<Vec<_>>();

        let auth = client
            .create_upload_auth_for_hashes(hashes.iter().map(String::as_str))
            .await
            .expect("compact upload auth");
        let encoded = auth.strip_prefix("Nostr ").expect("nostr auth scheme");
        let event_bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("decode auth event");
        let event: serde_json::Value =
            serde_json::from_slice(&event_bytes).expect("parse auth event");
        let tags = event["tags"].as_array().expect("event tags");
        let x_tags = tags
            .iter()
            .filter(|tag| tag.get(0).and_then(|value| value.as_str()) == Some("x"))
            .count();
        let batch_tags = tags
            .iter()
            .filter(|tag| {
                tag.get(0).and_then(|value| value.as_str()) == Some(BATCH_UPLOAD_HASH_LIST_AUTH_TAG)
            })
            .collect::<Vec<_>>();
        let expected_digest = batch_upload_hash_list_digest(hashes.iter().map(String::as_str))
            .expect("expected digest");

        assert_eq!(x_tags, 0);
        assert_eq!(batch_tags.len(), 1);
        assert_eq!(
            batch_tags[0].get(1).and_then(|value| value.as_str()),
            Some(expected_digest.as_str())
        );
        assert!(
            auth.len() < 1_500,
            "compact auth header should stay small, got {} bytes",
            auth.len()
        );
    }

    #[tokio::test]
    async fn test_single_upload_auth_keeps_legacy_x_tag() {
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);
        let hash = "11".repeat(32);

        let auth = client
            .create_upload_auth_for_hashes(std::iter::once(hash.as_str()))
            .await
            .expect("single upload auth");
        let encoded = auth.strip_prefix("Nostr ").expect("nostr auth scheme");
        let event_bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("decode auth event");
        let event: serde_json::Value =
            serde_json::from_slice(&event_bytes).expect("parse auth event");
        let tags = event["tags"].as_array().expect("event tags");
        let x_tags = tags
            .iter()
            .filter(|tag| tag.get(0).and_then(|value| value.as_str()) == Some("x"))
            .collect::<Vec<_>>();
        let batch_tags = tags
            .iter()
            .filter(|tag| {
                tag.get(0).and_then(|value| value.as_str()) == Some(BATCH_UPLOAD_HASH_LIST_AUTH_TAG)
            })
            .count();

        assert_eq!(x_tags.len(), 1);
        assert_eq!(
            x_tags[0].get(1).and_then(|value| value.as_str()),
            Some(hash.as_str())
        );
        assert_eq!(batch_tags, 0);
    }

    #[tokio::test]
    async fn test_upload_batch_to_server_returns_none_when_unsupported() {
        let mut server = TestBodyServer::new(vec![
            (404, r#"{"error":"not found"}"#),
            (404, r#"{"error":"not found"}"#),
        ]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);
        let data = b"batch blob".to_vec();
        let hash = compute_sha256(&data);

        assert!(client
            .upload_batch_to_server(&server.url, &[BatchUploadItem::new(hash, data)])
            .await
            .expect("unsupported batch probe")
            .is_none());
        server.wait_for_requests().await;
    }

    #[tokio::test]
    async fn test_server_has_tree_samples() {
        let keys = Keys::generate();
        let client = BlossomClient::new(keys).with_servers(vec!["https://example.com".to_string()]);

        let hashes = vec!["hash1", "hash2", "hash3"];
        // Method should exist and check samples
        let result = client
            .server_has_tree_samples("https://example.com", &hashes, 3)
            .await;
        assert!(!result); // Non-existent hashes
    }

    #[tokio::test]
    async fn test_server_tree_sample_coverage_keeps_unknown_separate_from_missing() {
        let mut server = TestUploadServer::new(vec![200, 503]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);
        let hashes = vec!["hash1", "hash2"];

        let result = client
            .server_tree_sample_coverage(&server.url, &hashes, 2)
            .await;

        assert_eq!(result, BlobAvailability::Unknown);
        server.wait_for_requests().await;
    }

    #[tokio::test]
    async fn test_upload_to_all_servers() {
        let keys = Keys::generate();
        let client = BlossomClient::new(keys).with_servers(vec![
            "https://example1.com".to_string(),
            "https://example2.com".to_string(),
        ]);

        // Method should exist and return (hash, server_count)
        // Will fail since servers don't exist, but should compile
        let result = client.upload_to_all_servers(b"test data").await;
        assert!(result.is_err()); // Expected to fail - servers don't exist
    }

    #[tokio::test]
    async fn confirmed_single_upload_requires_the_submitted_hash_and_size() {
        let data = b"archive note";
        let hash = compute_sha256(data);
        let descriptor = serde_json::json!({"sha256": hash, "size": data.len()});
        for (status, body, expected) in [
            (200, serde_json::json!({"sha256": hash}), None),
            (201, serde_json::json!({"sha256": hash, "size": 0}), None),
            (
                200,
                serde_json::json!({"sha256": compute_sha256(b"other"), "size": data.len()}),
                None,
            ),
            (202, descriptor.clone(), None),
            (200, descriptor.clone(), Some(false)),
            (201, descriptor, Some(true)),
        ] {
            let mut server = TestBodyServer::new(vec![(status, body.to_string())]);
            let client = BlossomClient::new_empty(Keys::generate())
                .with_write_servers(vec![server.url.clone()])
                .with_confirmed_upload_receipts();
            let result = client.upload_if_missing(data).await;
            match expected {
                Some(inserted) => assert_eq!(result.unwrap(), (hash.clone(), inserted)),
                None => assert!(result.is_err(), "incomplete receipt returned success"),
            }
            server.wait_for_requests().await;
        }
    }

    #[tokio::test]
    async fn test_upload_if_missing_retries_transient_server_errors() {
        let mut server = TestUploadServer::new(vec![500, 500, 201]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys).with_write_servers(vec![server.url.clone()]);

        let (hash, uploaded) = client
            .upload_if_missing(b"test data")
            .await
            .expect("upload");
        assert!(uploaded);
        assert_eq!(hash, compute_sha256(b"test data"));

        server.wait_for_requests().await;
        assert_eq!(server.request_count(), 3);
    }

    #[tokio::test]
    async fn test_upload_if_missing_treats_200_as_already_exists() {
        let mut server = TestUploadServer::new(vec![200]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys).with_write_servers(vec![server.url.clone()]);

        let (hash, uploaded) = client
            .upload_if_missing(b"test data")
            .await
            .expect("upload");
        assert!(!uploaded);
        assert_eq!(hash, compute_sha256(b"test data"));

        server.wait_for_requests().await;
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test]
    async fn test_upload_if_missing_accepts_legacy_409_as_already_exists() {
        let mut server = TestUploadServer::new(vec![409]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys).with_write_servers(vec![server.url.clone()]);

        let (hash, uploaded) = client
            .upload_if_missing(b"test data")
            .await
            .expect("upload");
        assert!(!uploaded);
        assert_eq!(hash, compute_sha256(b"test data"));

        server.wait_for_requests().await;
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test]
    async fn test_upload_if_missing_stops_retrying_on_non_retryable_error() {
        let mut server = TestUploadServer::new(vec![403]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys).with_write_servers(vec![server.url.clone()]);

        let err = client
            .upload_if_missing(b"test data")
            .await
            .expect_err("upload should fail");
        assert!(err.to_string().contains("403"));

        server.wait_for_requests().await;
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test]
    async fn test_upload_to_selected_servers_retries_transient_failures() {
        let mut server = TestUploadServer::new(vec![503, 201]);
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys);
        let servers = vec![server.url.clone()];

        let (_hash, success_count) = client
            .upload_to_selected_servers(b"test data", &servers)
            .await
            .expect("selected upload");
        assert_eq!(success_count, 1);

        server.wait_for_requests().await;
        assert_eq!(server.request_count(), 2);
    }

    #[test]
    fn test_local_daemon_priority() {
        let keys = Keys::generate();
        let client = BlossomClient::new_empty(keys)
            .with_servers(vec![
                "https://remote1.com".to_string(),
                "https://remote2.com".to_string(),
            ])
            .with_local_daemon("http://127.0.0.1:8080".to_string());

        // Local daemon should be first in read_servers
        assert_eq!(client.read_servers().len(), 3);
        assert_eq!(client.read_servers()[0], "http://127.0.0.1:8080");
        assert_eq!(client.read_servers()[1], "https://remote1.com");
        assert_eq!(client.read_servers()[2], "https://remote2.com");
    }

    #[test]
    fn test_local_daemon_not_duplicated() {
        let keys = Keys::generate();
        // If local daemon is already in servers, don't add it again
        let client = BlossomClient::new_empty(keys)
            .with_servers(vec![
                "http://127.0.0.1:8080".to_string(),
                "https://remote.com".to_string(),
            ])
            .with_local_daemon("http://127.0.0.1:8080".to_string());

        // Should not duplicate
        assert_eq!(client.read_servers().len(), 2);
        assert_eq!(client.read_servers()[0], "http://127.0.0.1:8080");
    }

    fn spawn_download_server(
        responses: Vec<(u16, Duration, Vec<u8>)>,
    ) -> (String, Arc<AtomicUsize>, tokio::sync::oneshot::Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let count = Arc::new(AtomicUsize::new(0));
        let count_thread = Arc::clone(&count);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            for (status, delay, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                count_thread.fetch_add(1, Ordering::SeqCst);
                drain_http_request(&mut stream, &mut buffer);
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    503 => "Service Unavailable",
                    _ => "Test",
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
            let _ = done_tx.send(());
        });
        (format!("http://{addr}"), count, done_rx)
    }

    #[tokio::test]
    async fn test_download_hedges_past_stalled_primary_server() {
        let payload = b"hedged blossom payload".to_vec();
        let hash = compute_sha256(&payload);
        let (slow_url, _, _) =
            spawn_download_server(vec![(200, Duration::from_secs(3), payload.clone())]);
        let (fast_url, fast_reqs, fast_done) =
            spawn_download_server(vec![(200, Duration::ZERO, payload.clone())]);

        let client = BlossomClient::new_empty(Keys::generate())
            .with_read_servers(vec![slow_url, fast_url])
            .with_timeout(Duration::from_secs(5));

        let started = std::time::Instant::now();
        let got = client.download(&hash).await.expect("hedged hit");
        let elapsed = started.elapsed();

        assert_eq!(got, payload);
        assert!(
            elapsed < Duration::from_secs(1),
            "expected hedge to win well before 3s stall, took {elapsed:?}"
        );
        let _ = fast_done.await;
        assert_eq!(fast_reqs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_download_does_not_hedge_while_primary_is_streaming_200_body() {
        let payload = b"actively streaming blossom payload".to_vec();
        let hash = compute_sha256(&payload);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind streaming server");
        let addr = listener.local_addr().expect("addr");
        let primary_reqs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let primary_reqs_thread = primary_reqs.clone();
        let body = payload.clone();
        let (primary_done_tx, primary_done_rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                primary_reqs_thread.fetch_add(1, Ordering::SeqCst);
                let mut buffer = [0u8; 8192];
                drain_http_request(&mut stream, &mut buffer);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.flush();
                for chunk in body.chunks(6) {
                    let _ = stream.write_all(chunk);
                    let _ = stream.flush();
                    std::thread::sleep(Duration::from_millis(60));
                }
            }
            let _ = primary_done_tx.send(());
        });

        let (secondary_url, secondary_reqs, _secondary_done) =
            spawn_download_server(vec![(200, Duration::ZERO, payload.clone())]);

        let client = BlossomClient::new_empty(Keys::generate())
            .with_read_servers(vec![format!("http://{addr}"), secondary_url])
            .with_timeout(Duration::from_secs(5));

        let got = client.download(&hash).await.expect("primary hit");
        let _ = primary_done_rx.await;
        assert_eq!(got, payload);
        assert_eq!(primary_reqs.load(Ordering::SeqCst), 1);
        assert_eq!(
            secondary_reqs.load(Ordering::SeqCst),
            0,
            "actively streaming 200 OK primary must not trigger redundant secondary request"
        );
    }

    #[tokio::test]
    async fn test_download_retries_transient_503_and_distinguishes_404_from_error() {
        let payload = b"recovered after 503".to_vec();
        let hash = compute_sha256(&payload);
        let (flaky_url, flaky_reqs, flaky_done) = spawn_download_server(vec![
            (503, Duration::ZERO, b"busy".to_vec()),
            (200, Duration::ZERO, payload.clone()),
        ]);
        let client = BlossomClient::new_empty(Keys::generate()).with_read_servers(vec![flaky_url]);
        let got = client.download(&hash).await.expect("recovered");
        assert_eq!(got, payload);
        let _ = flaky_done.await;
        assert_eq!(flaky_reqs.load(Ordering::SeqCst), 2);

        let (miss_url, miss_reqs, miss_done) =
            spawn_download_server(vec![(404, Duration::ZERO, b"missing".to_vec())]);
        let miss_client =
            BlossomClient::new_empty(Keys::generate()).with_read_servers(vec![miss_url]);
        assert_eq!(
            miss_client
                .try_download_result(&hash)
                .await
                .expect("explicit 404 is Ok(None)"),
            None
        );
        let _ = miss_done.await;
        assert_eq!(miss_reqs.load(Ordering::SeqCst), 1, "404 must not retry");

        let (err_url, _, err_done) = spawn_download_server(vec![
            (503, Duration::ZERO, b"err".to_vec()),
            (503, Duration::ZERO, b"err".to_vec()),
            (503, Duration::ZERO, b"err".to_vec()),
        ]);
        let err_client =
            BlossomClient::new_empty(Keys::generate()).with_read_servers(vec![err_url]);
        assert!(
            err_client.try_download_result(&hash).await.is_err(),
            "persistent 503 must return Err, not fake Ok(None)"
        );
        let _ = err_done.await;
    }

    #[tokio::test]
    async fn batch_limit_leaves_the_single_blob_get_available() {
        let data = vec![31; 512 * 1024];
        let hash = compute_sha256(&data);
        let mut frame = BLOB_BATCH_DOWNLOAD_MAGIC.to_vec();
        frame.extend_from_slice(&1u32.to_be_bytes());
        frame.extend_from_slice(&hex::decode(&hash).unwrap());
        frame.extend_from_slice(&(data.len() as u64).to_be_bytes());
        frame.extend_from_slice(&data);
        let (url, requests, done) = spawn_download_server(vec![
            (200, Duration::ZERO, frame),
            (200, Duration::ZERO, data.clone()),
        ]);
        let client = BlossomClient::new_empty(Keys::generate())
            .with_read_servers(vec![url])
            .with_max_batch_download_bytes(data.len());
        assert!(client
            .download_batch(std::slice::from_ref(&hash))
            .await
            .is_err());
        assert_eq!(client.download(&hash).await.unwrap(), data);
        let _ = done.await;
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_download_batch_verifies_hashes_and_detects_unsupported() {
        let a = b"batch-alpha".to_vec();
        let b = b"batch-beta".to_vec();
        let ha: [u8; 32] = Sha256::digest(&a).into();
        let hb: [u8; 32] = Sha256::digest(&b).into();

        let mut frame = Vec::new();
        frame.extend_from_slice(BLOB_BATCH_DOWNLOAD_MAGIC);
        frame.extend_from_slice(&2u32.to_be_bytes());
        for (h, d) in [(ha, &a), (hb, &b)] {
            frame.extend_from_slice(&h);
            frame.extend_from_slice(&(d.len() as u64).to_be_bytes());
            frame.extend_from_slice(d);
        }

        let (batch_url, _, done) = spawn_download_server(vec![(200, Duration::ZERO, frame)]);
        let client = BlossomClient::new_empty(Keys::generate()).with_read_servers(vec![batch_url]);
        let items = client
            .download_batch(&[hex::encode(ha), hex::encode(hb)])
            .await
            .expect("batch ok")
            .expect("batch supported");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], (ha, a));
        assert_eq!(items[1], (hb, b));
        let _ = done.await;

        let (plain_url, _, plain_done) =
            spawn_download_server(vec![(404, Duration::ZERO, b"no batch".to_vec())]);
        let plain_client =
            BlossomClient::new_empty(Keys::generate()).with_read_servers(vec![plain_url]);
        assert!(plain_client
            .download_batch(&[hex::encode(ha)])
            .await
            .expect("404 is Ok(None)")
            .is_none());
        let _ = plain_done.await;
    }

    #[cfg(feature = "store")]
    #[tokio::test]
    async fn test_blossom_store_cache_is_bounded() {
        use hashtree_core::Store;

        let store =
            BlossomStore::new(BlossomClient::new_empty(Keys::generate())).with_max_cache_bytes(10);
        let h1 = [1u8; 32];
        let h2 = [2u8; 32];
        let h3 = [3u8; 32];
        store.put(h1, vec![1; 6]).await.unwrap();
        store.put(h2, vec![2; 6]).await.unwrap();
        assert!(store.cached_bytes() <= 10);
        assert!(!store.has(&h1).await.unwrap(), "oldest entry evicted");
        assert!(store.has(&h2).await.unwrap());

        let uncached =
            BlossomStore::new(BlossomClient::new_empty(Keys::generate())).with_max_cache_bytes(0);
        assert!(uncached.put(h3, vec![3; 6]).await.is_err());
        assert!(uncached.put_many(vec![(h3, vec![3; 6])]).await.is_err());
        assert_eq!(uncached.cached_bytes(), 0);
        assert!(store.put(h3, vec![3; 11]).await.is_err());
        assert_eq!(store.get(&h2).await.unwrap(), Some(vec![2; 6]));
        assert!(!store.put(h2, vec![2; 6]).await.unwrap());
        assert_eq!(store.cached_bytes(), 6);
    }

    #[cfg(feature = "store")]
    #[tokio::test]
    #[ignore = "benchmark for BlossomStore batch get, coalescing, and cache hit concurrency"]
    async fn bench_blossom_store_batch_and_coalesce() {
        use hashtree_core::{sha256, Store};
        use std::collections::HashMap;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let n = 32usize;
        let blobs: Vec<([u8; 32], Vec<u8>)> = (0..n)
            .map(|i| {
                let mut data = vec![(i & 0xff) as u8; 16 * 1024];
                data[..8].copy_from_slice(&(i as u64).to_le_bytes());
                (sha256(&data), data)
            })
            .collect();
        let by_hex: Arc<HashMap<String, ([u8; 32], Vec<u8>)>> = Arc::new(
            blobs
                .iter()
                .map(|(h, d)| (hex::encode(h), (*h, d.clone())))
                .collect(),
        );
        let get_reqs = Arc::new(AtomicUsize::new(0));
        let batch_reqs = Arc::new(AtomicUsize::new(0));
        let head_reqs = Arc::new(AtomicUsize::new(0));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let map_c = Arc::clone(&by_hex);
        let gc = Arc::clone(&get_reqs);
        let bc = Arc::clone(&batch_reqs);
        let hc = Arc::clone(&head_reqs);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let map_c = Arc::clone(&map_c);
                let gc = Arc::clone(&gc);
                let bc = Arc::clone(&bc);
                let hc = Arc::clone(&hc);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 4096];
                    loop {
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                            match stream.read(&mut tmp).await {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        };
                        let Some(header_end) = header_end else {
                            break;
                        };
                        let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let mut lines = header_str.lines();
                        let Some(req_line) = lines.next() else {
                            break;
                        };
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("/");
                        let mut content_len = 0usize;
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        while buf.len() < header_end + content_len {
                            match stream.read(&mut tmp).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        }
                        let body = buf[header_end..header_end + content_len].to_vec();
                        buf.drain(..header_end + content_len);
                        tokio::time::sleep(Duration::from_millis(3)).await;

                        let resp = if method == "POST" && path == "/blob/batch" {
                            bc.fetch_add(1, Ordering::SeqCst);
                            let req_json: serde_json::Value =
                                serde_json::from_slice(&body).unwrap_or_default();
                            let req_hashes =
                                req_json["hashes"].as_array().cloned().unwrap_or_default();
                            let mut found = Vec::new();
                            for h in req_hashes {
                                if let Some(s) = h.as_str() {
                                    if let Some(entry) = map_c.get(s) {
                                        found.push(entry);
                                    }
                                }
                            }
                            let mut payload = BLOB_BATCH_DOWNLOAD_MAGIC.to_vec();
                            payload.extend_from_slice(&(found.len() as u32).to_be_bytes());
                            for (h, d) in found {
                                payload.extend_from_slice(h);
                                payload.extend_from_slice(&(d.len() as u64).to_be_bytes());
                                payload.extend_from_slice(d);
                            }
                            let mut r = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {BLOB_BATCH_DOWNLOAD_CONTENT_TYPE}\r\nContent-Length: {}\r\n\r\n",
                                payload.len()
                            )
                            .into_bytes();
                            r.extend_from_slice(&payload);
                            r
                        } else if method == "HEAD" {
                            hc.fetch_add(1, Ordering::SeqCst);
                            let hex_key = path.trim_start_matches('/').trim_end_matches(".bin");
                            if let Some((_, d)) = map_c.get(hex_key) {
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                                    d.len()
                                )
                                .into_bytes()
                            } else {
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()
                            }
                        } else {
                            gc.fetch_add(1, Ordering::SeqCst);
                            let hex_key = path.trim_start_matches('/').trim_end_matches(".bin");
                            if let Some((_, d)) = map_c.get(hex_key) {
                                let mut r = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                                    d.len()
                                )
                                .into_bytes();
                                r.extend_from_slice(d);
                                r
                            } else {
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()
                            }
                        };
                        if stream.write_all(&resp).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let client = BlossomClient::new_empty(Keys::generate()).with_read_servers(vec![url]);
        let store = Arc::new(BlossomStore::new(client));
        let hashes: Vec<[u8; 32]> = blobs.iter().map(|(h, _)| *h).collect();

        // 1. Cold get_many of 32 blobs
        let t0 = std::time::Instant::now();
        let got = store.get_many(&hashes).await.unwrap();
        let get_many_32_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(got.iter().filter(|v| v.is_some()).count(), n);
        let gm_gets = get_reqs.load(Ordering::SeqCst);
        let gm_batches = batch_reqs.load(Ordering::SeqCst);

        // 2. Coalesced 16 concurrent gets on a cold blob
        let store2 = Arc::new(BlossomStore::new(
            BlossomClient::new_empty(Keys::generate())
                .with_read_servers(store.client().read_servers().to_vec()),
        ));
        get_reqs.store(0, Ordering::SeqCst);
        let target = hashes[0];
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let s = Arc::clone(&store2);
            tasks.push(tokio::spawn(async move { s.get(&target).await.unwrap() }));
        }
        for t in tasks {
            assert!(t.await.unwrap().is_some());
        }
        let coalesced_16_gets = get_reqs.load(Ordering::SeqCst);

        // 3. Cold blob_size + has on read-only BlossomStore
        get_reqs.store(0, Ordering::SeqCst);
        head_reqs.store(0, Ordering::SeqCst);
        let sz = store2.blob_size(&hashes[1]).await.unwrap();
        let size_gets = get_reqs.load(Ordering::SeqCst);
        let size_heads = head_reqs.load(Ordering::SeqCst);
        let has_ro = store2.has(&hashes[2]).await.unwrap();

        server.abort();
        println!(
            "BENCH_BLOSSOM get_many_32_ms={get_many_32_ms:.2} (gets={gm_gets},batches={gm_batches}) \
             coalesced_16_gets={coalesced_16_gets} blob_size={sz:?} (gets={size_gets},heads={size_heads}) has_ro={has_ro}"
        );
    }
}
