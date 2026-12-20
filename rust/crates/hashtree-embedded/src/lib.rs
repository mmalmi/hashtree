use anyhow::{Context, Result};
use hashtree_cli::daemon::{EmbeddedDaemonInfo, EmbeddedDaemonOptions};
use hashtree_cli::Config;
use hashtree_core::Cid;
use serde::Deserialize;
use std::path::{Path, PathBuf};

const BROWSER_STORAGE_MAX_SIZE_GB: u64 = 1;
const BROWSER_SOCIAL_GRAPH_DB_MAX_SIZE_GB: u64 = 1;
const BROWSER_SPAMBOX_DB_MAX_SIZE_GB: u64 = 0;

#[derive(Debug, Clone)]
pub struct HostDaemonOptions {
    pub state_root: PathBuf,
    pub bind_address: String,
    pub initial_tree_roots: Vec<(String, Cid)>,
}

impl HostDaemonOptions {
    pub fn new(state_root: impl Into<PathBuf>) -> Self {
        Self {
            state_root: state_root.into(),
            bind_address: "127.0.0.1:0".to_string(),
            initial_tree_roots: Vec::new(),
        }
    }

    pub fn with_initial_tree_roots(mut self, roots: Vec<(String, Cid)>) -> Self {
        self.initial_tree_roots = roots;
        self
    }
}

#[derive(Debug, Clone)]
pub struct HostDaemonStatus {
    pub base_url: String,
    pub self_npub: String,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

pub struct HostDaemonRuntime {
    runtime: tokio::runtime::Runtime,
    info: Option<EmbeddedDaemonInfo>,
    bind_address: String,
    initial_tree_roots: Vec<(String, Cid)>,
    config_dir: PathBuf,
    data_dir: PathBuf,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
#[serde(rename_all = "camelCase")]
struct BrowserSettings {
    storage_max_size_gb: Option<u64>,
    social_graph_db_max_size_gb: Option<u64>,
    spambox_db_max_size_gb: Option<u64>,
    nostr_relays: Option<Vec<String>>,
    public_root_read_relays: std::collections::BTreeMap<String, String>,
    blossom_read_servers: Option<Vec<String>>,
    blossom_write_servers: Option<Vec<String>>,
    enable_fips: Option<bool>,
    enable_fips_udp: Option<bool>,
    enable_fips_webrtc: Option<bool>,
    enable_fips_lan_discovery: Option<bool>,
    fips_relays: Option<Vec<String>>,
    fips_websocket_seed_urls: Option<Vec<String>>,
    fips_peers: Option<Vec<hashtree_cli::config::ConfiguredFipsPeer>>,
    fips_open_discovery_max_pending: Option<usize>,
    fips_webrtc_max_connections: Option<usize>,
    fips_local_rendezvous_addr: Option<String>,
    fips_request_timeout_ms: Option<u64>,
    fetch_from_fips_peers: Option<bool>,
    decentralized_pubsub: Option<bool>,
    nostr_event_transport: Option<hashtree_cli::config::NostrEventTransport>,
    fips_pubsub_peers: Option<Vec<String>>,
    fips_pubsub_max_inbound_routed_peers: Option<usize>,
    peer_budget: Option<hashtree_cli::config::PeerResourcePolicyConfig>,
    paid_retrieval: Option<hashtree_cli::paid_retrieval::PaidRetrievalConfig>,
    cashu_accepted_mints: Option<Vec<String>>,
    torrent_seeder: Option<hashtree_cli::torrent_seeder::TorrentSeederConfig>,
    social_graph_crawl_depth: Option<u32>,
    sync_enabled: Option<bool>,
    sync_own: Option<bool>,
    sync_followed: Option<bool>,
    sync_max_concurrent: Option<usize>,
    public_writes: Option<bool>,
    allowed_npubs: Option<Vec<String>>,
    socialgraph_root: Option<String>,
}

impl HostDaemonRuntime {
    pub fn start(options: HostDaemonOptions) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("build embedded host runtime")?;

        let config_dir = options.state_root.join("config");
        let data_dir = options.state_root.join("data");
        std::fs::create_dir_all(&config_dir).context("create embedded config dir")?;
        std::fs::create_dir_all(&data_dir).context("create embedded data dir")?;

        let config = browser_config(&data_dir, &config_dir);
        let info = runtime
            .block_on(hashtree_cli::daemon::start_embedded(
                EmbeddedDaemonOptions {
                    config,
                    data_dir: data_dir.clone(),
                    config_dir: Some(config_dir.clone()),
                    bind_address: options.bind_address,
                    relays: None,
                    initial_tree_roots: options.initial_tree_roots.clone(),
                    extra_routes: None,
                    cors: None,
                },
            ))
            .context("start embedded hashtree daemon")?;

        let bind_address = info.addr.clone();

        Ok(Self {
            runtime,
            info: Some(info),
            bind_address,
            initial_tree_roots: options.initial_tree_roots,
            config_dir,
            data_dir,
        })
    }

    pub fn status(&self) -> HostDaemonStatus {
        let info = self
            .info
            .as_ref()
            .expect("host daemon status requested after shutdown");
        HostDaemonStatus {
            base_url: format!("http://{}", info.addr),
            self_npub: info.npub.clone(),
            config_dir: self.config_dir.clone(),
            data_dir: self.data_dir.clone(),
        }
    }

    pub fn base_url(&self) -> String {
        self.status().base_url
    }

    pub fn try_base_url(&self) -> Option<String> {
        self.info
            .as_ref()
            .map(|info| format!("http://{}", info.addr))
    }

    pub fn self_npub(&self) -> &str {
        &self
            .info
            .as_ref()
            .expect("host daemon identity requested after shutdown")
            .npub
    }

    pub fn try_self_npub(&self) -> Option<&str> {
        self.info.as_ref().map(|info| info.npub.as_str())
    }

    pub fn reload(&mut self) -> Result<HostDaemonStatus> {
        self.shutdown_current();

        let config = browser_config(&self.data_dir, &self.config_dir);
        let info = self
            .runtime
            .block_on(hashtree_cli::daemon::start_embedded(
                EmbeddedDaemonOptions {
                    config,
                    data_dir: self.data_dir.clone(),
                    config_dir: Some(self.config_dir.clone()),
                    bind_address: self.bind_address.clone(),
                    relays: None,
                    initial_tree_roots: self.initial_tree_roots.clone(),
                    extra_routes: None,
                    cors: None,
                },
            ))
            .context("reload embedded hashtree daemon")?;
        self.bind_address = info.addr.clone();
        self.info = Some(info);
        Ok(self.status())
    }

    pub fn shutdown(&mut self) {
        self.shutdown_current();
    }

    fn shutdown_current(&mut self) {
        let Some(info) = self.info.take() else {
            return;
        };
        let controller = info.daemon_controller.clone();
        self.runtime.block_on(async move {
            controller.shutdown().await;
            drop(info);
            tokio::task::yield_now().await;
        });
    }
}

impl Drop for HostDaemonRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn browser_config(data_dir: &Path, config_dir: &Path) -> Config {
    let mut config = Config::default();
    let settings = load_browser_settings(config_dir).unwrap_or_else(default_browser_settings);

    config.storage.max_size_gb = settings
        .storage_max_size_gb
        .unwrap_or(BROWSER_STORAGE_MAX_SIZE_GB)
        .max(1);
    config.nostr.db_max_size_gb = settings
        .social_graph_db_max_size_gb
        .unwrap_or(BROWSER_SOCIAL_GRAPH_DB_MAX_SIZE_GB)
        .max(1);
    config.nostr.spambox_max_size_gb = settings
        .spambox_db_max_size_gb
        .unwrap_or(BROWSER_SPAMBOX_DB_MAX_SIZE_GB);

    if let Some(nostr_relays) = settings.nostr_relays {
        config.nostr.relays = normalize_server_list(nostr_relays);
    }

    config.nostr.public_root_read_relays = settings.public_root_read_relays;

    if let Some(blossom_read_servers) = settings.blossom_read_servers {
        config.blossom.read_servers = normalize_server_list(blossom_read_servers);
        config.blossom.servers.clear();
    }
    if let Some(blossom_write_servers) = settings.blossom_write_servers {
        config.blossom.write_servers = normalize_server_list(blossom_write_servers);
        config.blossom.servers.clear();
    }
    config.blossom.enabled =
        !config.blossom.read_servers.is_empty() || !config.blossom.write_servers.is_empty();

    if let Some(enable_fips) = settings.enable_fips {
        config.server.enable_fips = enable_fips;
    }
    if let Some(enable_fips_udp) = settings.enable_fips_udp {
        config.server.enable_fips_udp = enable_fips_udp;
    }
    if let Some(enable_fips_webrtc) = settings.enable_fips_webrtc {
        config.server.enable_fips_webrtc = enable_fips_webrtc;
    }
    if let Some(enable_fips_lan_discovery) = settings.enable_fips_lan_discovery {
        config.server.enable_fips_lan_discovery = enable_fips_lan_discovery;
    }
    if let Some(fips_relays) = settings.fips_relays {
        config.server.fips_relays = Some(normalize_server_list(fips_relays));
    }
    if let Some(fips_websocket_seed_urls) = settings.fips_websocket_seed_urls {
        config.server.fips_websocket_seed_urls =
            Some(normalize_server_list(fips_websocket_seed_urls));
    }
    if let Some(fips_peers) = settings.fips_peers {
        config.server.fips_peers = fips_peers;
    }
    if let Some(max_pending) = settings.fips_open_discovery_max_pending {
        config.server.fips_open_discovery_max_pending = max_pending;
    }
    if let Some(max_conns) = settings.fips_webrtc_max_connections {
        config.server.fips_webrtc_max_connections = max_conns.max(1);
    }
    if let Some(addr) = settings.fips_local_rendezvous_addr {
        let trimmed = addr.trim().to_string();
        config.server.fips_local_rendezvous_addr = (!trimmed.is_empty()).then_some(trimmed);
    }
    if let Some(timeout_ms) = settings.fips_request_timeout_ms {
        config.server.fips_request_timeout_ms = timeout_ms.max(1);
    }
    if let Some(fetch_from_fips_peers) = settings.fetch_from_fips_peers {
        config.server.fetch_from_fips_peers = fetch_from_fips_peers;
    }
    if let Some(decentralized_pubsub) = settings.decentralized_pubsub {
        config.nostr.decentralized_pubsub = decentralized_pubsub;
    }
    if let Some(event_transport) = settings.nostr_event_transport {
        config.nostr.event_transport = event_transport;
    }
    if let Some(peers) = settings.fips_pubsub_peers {
        config.nostr.fips_pubsub_peers = normalize_server_list(peers);
    }
    if let Some(max_inbound) = settings.fips_pubsub_max_inbound_routed_peers {
        config.nostr.fips_pubsub_max_inbound_routed_peers = max_inbound;
    }
    if let Some(peer_budget) = settings.peer_budget {
        config.server.peer_budget = peer_budget;
    }
    if let Some(paid_retrieval) = settings.paid_retrieval {
        config.paid_retrieval = paid_retrieval;
    }
    if let Some(mints) = settings.cashu_accepted_mints {
        let mints = normalize_server_list(mints);
        if config.cashu.default_mint.is_none() {
            config.cashu.default_mint = mints.first().cloned();
        }
        config.cashu.accepted_mints = mints;
    }
    if let Some(torrent_seeder) = settings.torrent_seeder {
        config.torrent_seeder = torrent_seeder;
    }
    config.nostr.enabled = !config.nostr.relays.is_empty()
        || config.nostr.decentralized_pubsub
        || config.nostr.event_transport == hashtree_cli::config::NostrEventTransport::FipsLocalOnly
        || config.nostr.fips_pubsub_max_inbound_routed_peers > 0;
    if let Some(social_graph_crawl_depth) = settings.social_graph_crawl_depth {
        config.nostr.social_graph_crawl_depth = social_graph_crawl_depth;
    }

    config.sync.enabled = settings.sync_enabled.unwrap_or(false);
    if let Some(sync_own) = settings.sync_own {
        config.sync.sync_own = sync_own;
    }
    if let Some(sync_followed) = settings.sync_followed {
        config.sync.sync_followed = sync_followed;
    }
    if let Some(sync_max_concurrent) = settings.sync_max_concurrent {
        config.sync.max_concurrent = sync_max_concurrent.max(1);
    }

    config.server.public_writes = settings.public_writes.unwrap_or(false);
    if let Some(allowed_npubs) = settings.allowed_npubs {
        config.nostr.allowed_npubs = normalize_server_list(allowed_npubs);
    }
    if let Some(socialgraph_root) = settings.socialgraph_root {
        let socialgraph_root = socialgraph_root.trim().to_string();
        config.nostr.socialgraph_root = if socialgraph_root.is_empty() {
            None
        } else {
            Some(socialgraph_root)
        };
    }
    config.storage.data_dir = data_dir.to_string_lossy().to_string();
    config.server.enable_auth = false;
    config
}

fn load_browser_settings(config_dir: &Path) -> Option<BrowserSettings> {
    let settings_path = config_dir.join("browser_settings.json");
    let raw = std::fs::read_to_string(settings_path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn default_browser_settings() -> BrowserSettings {
    BrowserSettings {
        storage_max_size_gb: Some(BROWSER_STORAGE_MAX_SIZE_GB),
        social_graph_db_max_size_gb: Some(BROWSER_SOCIAL_GRAPH_DB_MAX_SIZE_GB),
        spambox_db_max_size_gb: Some(BROWSER_SPAMBOX_DB_MAX_SIZE_GB),
        nostr_relays: None,
        public_root_read_relays: Default::default(),
        blossom_read_servers: None,
        blossom_write_servers: None,
        enable_fips: None,
        enable_fips_udp: None,
        enable_fips_webrtc: None,
        enable_fips_lan_discovery: None,
        fips_relays: None,
        fips_websocket_seed_urls: None,
        fips_peers: None,
        fips_open_discovery_max_pending: None,
        fips_webrtc_max_connections: None,
        fips_local_rendezvous_addr: None,
        fips_request_timeout_ms: None,
        fetch_from_fips_peers: None,
        decentralized_pubsub: None,
        nostr_event_transport: None,
        fips_pubsub_peers: None,
        fips_pubsub_max_inbound_routed_peers: None,
        peer_budget: None,
        paid_retrieval: None,
        cashu_accepted_mints: None,
        torrent_seeder: None,
        social_graph_crawl_depth: None,
        sync_enabled: Some(false),
        sync_own: Some(true),
        sync_followed: Some(true),
        sync_max_concurrent: Some(3),
        public_writes: Some(false),
        allowed_npubs: None,
        socialgraph_root: None,
    }
}

fn normalize_server_list(values: Vec<String>) -> Vec<String> {
    let mut normalized = values
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    normalized.sort();
    normalized.dedup();
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use hashtree_cli::socialgraph::{open_social_graph_store, SocialGraphBackend};
    use hashtree_cli::HashtreeStore;
    use hashtree_core::{from_hex, DirEntry, HashTree, HashTreeConfig, LinkType};
    use nostr::{nips::nip19::ToBech32, EventBuilder, Keys, Kind, Tag, TagKind, Timestamp};
    use reqwest::blocking::Client;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::thread;
    use tempfile::TempDir;

    fn disable_background_network(temp: &TempDir) {
        let config_dir = temp.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        std::fs::write(
            config_dir.join("browser_settings.json"),
            serde_json::to_vec(&json!({
                "enableFips": false,
                "enableFipsUdp": false,
                "enableFipsWebrtc": false,
                "socialGraphCrawlDepth": 0
            }))
            .expect("serialize browser settings"),
        )
        .expect("write browser settings");
    }

    fn create_blossom_auth(keys: &Keys, action: &str) -> String {
        let expiration = Timestamp::from(Timestamp::now().as_secs() + 300);
        let tags = vec![
            Tag::custom(TagKind::Custom("t".into()), vec![action.to_string()]),
            Tag::custom(
                TagKind::Custom("expiration".into()),
                vec![expiration.to_string()],
            ),
        ];
        let event = EventBuilder::new(Kind::Custom(24242), "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign blossom auth");
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_string(&event).expect("serialize auth event"));
        format!("Nostr {encoded}")
    }

    fn start_blob_fixture_server(store: Arc<HashtreeStore>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture blob server");
        let addr = listener.local_addr().expect("fixture blob server addr");
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let store = store.clone();
                thread::spawn(move || handle_blob_fixture_request(stream, store));
            }
        });
        format!("http://{addr}")
    }

    fn handle_blob_fixture_request(mut stream: TcpStream, store: Arc<HashtreeStore>) {
        let mut buffer = [0_u8; 2048];
        let bytes_read = match stream.read(&mut buffer) {
            Ok(bytes_read) => bytes_read,
            Err(_) => return,
        };
        let request = String::from_utf8_lossy(&buffer[..bytes_read]);
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        let Some(hash_hex) = path
            .trim_start_matches('/')
            .strip_suffix(".bin")
            .filter(|hash_hex| hash_hex.len() == 64)
        else {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        };
        let Ok(hash) = from_hex(hash_hex) else {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        };
        let data = match store.get_blob(&hash) {
            Ok(Some(data)) => data,
            _ => {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }
        };
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(&data);
    }

    #[test]
    fn host_runtime_starts_and_shuts_down() {
        let temp = TempDir::new().expect("temp dir");
        disable_background_network(&temp);
        let mut runtime =
            HostDaemonRuntime::start(HostDaemonOptions::new(temp.path())).expect("start daemon");

        let status = runtime.status();
        assert!(
            status.config_dir.join("keys").exists(),
            "expected host daemon to materialize keys in its config dir"
        );

        let response = reqwest::blocking::get(format!("{}/htree/test", status.base_url))
            .expect("fetch test endpoint");
        assert!(
            response.status().is_success(),
            "embedded daemon should answer"
        );

        runtime.shutdown();

        let stopped = reqwest::blocking::get(format!("{}/htree/test", status.base_url)).is_err();
        assert!(stopped, "expected host daemon shutdown to stop serving");

        runtime.shutdown();
    }

    #[test]
    fn host_runtime_rejects_public_blossom_uploads() {
        let temp = TempDir::new().expect("temp dir");
        disable_background_network(&temp);
        let runtime =
            HostDaemonRuntime::start(HostDaemonOptions::new(temp.path())).expect("start daemon");
        let status = runtime.status();

        let keys = Keys::generate();
        let response = Client::new()
            .put(format!("{}/upload", status.base_url))
            .header("Authorization", create_blossom_auth(&keys, "upload"))
            .header("Content-Type", "text/plain")
            .body("browser-mode upload probe")
            .send()
            .expect("upload request");

        assert_eq!(
            response.status(),
            reqwest::StatusCode::FORBIDDEN,
            "browser-mode daemon must not accept public Blossom uploads"
        );
    }

    #[test]
    fn host_runtime_keeps_default_relays_and_file_servers() {
        let temp = TempDir::new().expect("temp dir");
        disable_background_network(&temp);
        let runtime =
            HostDaemonRuntime::start(HostDaemonOptions::new(temp.path())).expect("start daemon");
        let status = runtime.status();

        let response = reqwest::blocking::get(format!("{}/api/status", status.base_url))
            .expect("fetch daemon status");
        assert!(
            response.status().is_success(),
            "status endpoint should answer"
        );
        let payload: serde_json::Value = response.json().expect("parse daemon status");

        assert!(
            payload["upstream"]["nostr_relays"]
                .as_u64()
                .unwrap_or_default()
                > 0,
            "browser mode should keep default relays for profile lookups",
        );
        assert!(
            payload["upstream"]["blossom_servers"]
                .as_u64()
                .unwrap_or_default()
                > 0,
            "browser mode should keep default file servers for content fetches",
        );
    }

    #[test]
    fn host_runtime_serves_initial_keyed_root_from_upstream_blossom() {
        let temp = TempDir::new().expect("temp dir");
        let source_dir = TempDir::new().expect("source temp dir");
        let source_store = Arc::new(
            HashtreeStore::new(source_dir.path().join("source-db")).expect("source store"),
        );
        let setup_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("setup runtime");
        let (root_cid, expected_body) = setup_runtime.block_on(async {
            let source_tree = HashTree::new(HashTreeConfig::new(source_store.store_arc()));
            let expected_body =
                b"<!doctype html><title>Iris Apps</title><main>Drive Chat Contacts</main>".to_vec();
            let (index_cid, _) = source_tree.put(&expected_body).await.expect("index cid");
            let root_cid = source_tree
                .put_directory(vec![
                    DirEntry::from_cid("index.html", &index_cid).with_link_type(LinkType::File)
                ])
                .await
                .expect("root directory cid");
            (root_cid, expected_body)
        });
        assert!(
            root_cid.key.is_some(),
            "test must cover a keyed/private site root"
        );

        let upstream = start_blob_fixture_server(source_store);
        let route_keys = Keys::generate();
        let npub = route_keys.public_key().to_bech32().expect("encode npub");
        let config_dir = temp.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        std::fs::write(
            config_dir.join("browser_settings.json"),
            serde_json::to_vec_pretty(&json!({
                "nostrRelays": [],
                "blossomReadServers": [upstream],
                "blossomWriteServers": [],
                "enableFips": false,
                "enableFipsUdp": false,
                "enableFipsWebrtc": false,
                "fetchFromFipsPeers": false,
                "socialGraphCrawlDepth": 0,
                "syncEnabled": false,
                "allowedNpubs": [npub.clone()]
            }))
            .expect("serialize browser settings"),
        )
        .expect("write browser settings");

        let options = HostDaemonOptions::new(temp.path())
            .with_initial_tree_roots(vec![(format!("{npub}/sites"), root_cid)]);
        let mut runtime = HostDaemonRuntime::start(options.clone()).expect("start daemon");
        let status = runtime.status();
        let keys_before = std::fs::read(status.config_dir.join("keys")).expect("read host keys");

        let response = Client::new()
            .get(format!("{}/htree/{npub}/sites/index.html", status.base_url))
            .send()
            .expect("fetch initial rooted site");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response.bytes().expect("site body").as_ref(),
            expected_body.as_slice()
        );

        runtime.shutdown();
        drop(runtime);

        // Keep signed list heads in the same state directory across the wrapper restart.
        let target = Keys::generate().public_key();
        let lists: Vec<_> = [Kind::ContactList, Kind::Custom(10000)]
            .into_iter()
            .map(|kind| {
                EventBuilder::new(kind, "")
                    .tag(Tag::public_key(target))
                    .sign_with_keys(&route_keys)
                    .expect("sign retained list")
            })
            .collect();
        {
            let graph = open_social_graph_store(&status.data_dir).expect("open retained graph");
            graph.ingest_events(&lists).expect("store retained lists");
        }

        // The second start must read the keyed tree and blobs from retained storage.
        let settings_path = status.config_dir.join("browser_settings.json");
        let mut settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&settings_path).expect("read browser settings"))
                .expect("parse browser settings");
        settings["blossomReadServers"] = json!([]);
        let settings_before = serde_json::to_vec(&settings).expect("serialize offline settings");
        std::fs::write(&settings_path, &settings_before).expect("save offline settings");
        let mut restarted = HostDaemonRuntime::start(options).expect("restart retained daemon");
        assert_eq!(restarted.self_npub(), status.self_npub);
        assert_eq!(
            std::fs::read(status.config_dir.join("keys")).expect("read retained host keys"),
            keys_before
        );
        assert_eq!(
            std::fs::read(&settings_path).expect("read retained settings"),
            settings_before
        );
        let response = Client::new()
            .get(format!(
                "{}/htree/{npub}/sites/index.html",
                restarted.base_url()
            ))
            .send()
            .expect("fetch retained keyed site offline");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response.bytes().expect("retained site body").as_ref(),
            expected_body
        );
        restarted.shutdown();
        drop(restarted);
        let graph = open_social_graph_store(&status.data_dir).expect("reopen retained graph");
        let mut actual: Vec<_> = graph
            .list_revision_items(&[route_keys.public_key().to_bytes()])
            .expect("read retained list heads")
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let mut expected: Vec<_> = lists.iter().map(|event| event.id).collect();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }

    #[test]
    fn host_runtime_applies_browser_settings_overrides() {
        let temp = TempDir::new().expect("temp dir");
        let config_dir = temp.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        std::fs::write(
            config_dir.join("browser_settings.json"),
            serde_json::to_vec_pretty(&json!({
                "nostrRelays": [
                    "wss://relay.example-two",
                    "wss://relay.example-one",
                    "wss://relay.example-two"
                ],
                "blossomReadServers": [
                    "https://cdn.example"
                ],
                "blossomWriteServers": [
                    "https://upload.example"
                ],
                "enableFips": false,
                "enableFipsUdp": false,
                "enableFipsWebrtc": false,
                "fetchFromFipsPeers": false,
                "socialGraphCrawlDepth": 0,
                "syncEnabled": false,
                "syncOwn": false,
                "syncFollowed": false
            }))
            .expect("serialize browser settings"),
        )
        .expect("write browser settings");

        let runtime =
            HostDaemonRuntime::start(HostDaemonOptions::new(temp.path())).expect("start daemon");
        let status = runtime.status();

        let response = reqwest::blocking::get(format!("{}/api/status", status.base_url))
            .expect("fetch daemon status");
        assert!(
            response.status().is_success(),
            "status endpoint should answer"
        );
        let payload: serde_json::Value = response.json().expect("parse daemon status");

        assert_eq!(payload["upstream"]["nostr_relays"].as_u64(), Some(2));
        assert_eq!(payload["upstream"]["blossom_servers"].as_u64(), Some(2));
    }

    #[test]
    fn browser_config_applies_background_service_overrides() {
        let temp = TempDir::new().expect("temp dir");
        let config_dir = temp.path().join("config");
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        std::fs::write(
            config_dir.join("browser_settings.json"),
            serde_json::to_vec_pretty(&json!({
                "enableFips": false,
                "enableFipsUdp": false,
                "enableFipsWebrtc": false,
                "fetchFromFipsPeers": false,
                "socialGraphCrawlDepth": 0
            }))
            .expect("serialize browser settings"),
        )
        .expect("write browser settings");

        let config = browser_config(&data_dir, &config_dir);

        assert!(!config.server.enable_fips);
        assert!(!config.server.enable_fips_udp);
        assert!(!config.server.enable_fips_webrtc);
        assert!(!config.server.fetch_from_fips_peers);
        assert_eq!(config.nostr.social_graph_crawl_depth, 0);
    }

    #[test]
    fn browser_config_uses_browser_sized_database_limits() {
        let temp = TempDir::new().expect("temp dir");
        let config_dir = temp.path().join("config");
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&config_dir).expect("create config dir");

        let config = browser_config(&data_dir, &config_dir);

        assert_eq!(config.storage.max_size_gb, BROWSER_STORAGE_MAX_SIZE_GB);
        assert_eq!(
            config.nostr.db_max_size_gb,
            BROWSER_SOCIAL_GRAPH_DB_MAX_SIZE_GB
        );
        assert_eq!(
            config.nostr.spambox_max_size_gb,
            BROWSER_SPAMBOX_DB_MAX_SIZE_GB
        );
    }

    #[test]
    fn browser_config_applies_database_limit_overrides() {
        let temp = TempDir::new().expect("temp dir");
        let config_dir = temp.path().join("config");
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        std::fs::write(
            config_dir.join("browser_settings.json"),
            serde_json::to_vec_pretty(&json!({
                "storageMaxSizeGb": 2,
                "socialGraphDbMaxSizeGb": 2,
                "spamboxDbMaxSizeGb": 1
            }))
            .expect("serialize browser settings"),
        )
        .expect("write browser settings");

        let config = browser_config(&data_dir, &config_dir);

        assert_eq!(config.storage.max_size_gb, 2);
        assert_eq!(config.nostr.db_max_size_gb, 2);
        assert_eq!(config.nostr.spambox_max_size_gb, 1);
    }

    #[test]
    fn host_runtime_reload_applies_updated_browser_settings() {
        let temp = TempDir::new().expect("temp dir");
        disable_background_network(&temp);
        let mut runtime =
            HostDaemonRuntime::start(HostDaemonOptions::new(temp.path())).expect("start daemon");
        let initial_status = runtime.status();

        let config_dir = temp.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        std::fs::write(
            config_dir.join("browser_settings.json"),
            serde_json::to_vec_pretty(&json!({
                "nostrRelays": ["wss://relay.example-one"],
                "blossomReadServers": ["https://cdn.example"],
                "blossomWriteServers": ["https://upload.example"],
                "enableFips": false,
                "enableFipsUdp": false,
                "enableFipsWebrtc": false,
                "socialGraphCrawlDepth": 0
            }))
            .expect("serialize browser settings"),
        )
        .expect("write browser settings");

        let reloaded_status = runtime.reload().expect("reload daemon");
        let response = reqwest::blocking::get(format!("{}/api/status", reloaded_status.base_url))
            .expect("fetch daemon status after reload");
        assert!(
            response.status().is_success(),
            "reloaded daemon should answer"
        );
        let payload: serde_json::Value = response.json().expect("parse daemon status");

        assert_eq!(payload["upstream"]["nostr_relays"].as_u64(), Some(1));
        assert_eq!(payload["upstream"]["blossom_servers"].as_u64(), Some(2));
        assert!(
            !reloaded_status.base_url.is_empty(),
            "reload should keep serving from some loopback endpoint"
        );
        assert_eq!(
            reloaded_status.self_npub, initial_status.self_npub,
            "reload should keep the same browser-owned identity"
        );
    }

    #[test]
    fn host_runtime_supports_serverless_p2p_blobs_and_peer_budget() {
        let temp_a = TempDir::new().expect("temp dir a");
        let temp_b = TempDir::new().expect("temp dir b");
        let rendezvous_port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("reserve rendezvous port")
            .local_addr()
            .expect("local addr")
            .port();
        let rendezvous_addr = format!("127.0.0.1:{rendezvous_port}");

        let owner_keys = Keys::generate();
        let owner_npub = owner_keys
            .public_key()
            .to_bech32()
            .expect("encode owner npub");
        let write_serverless_settings = |root: &Path| {
            let cfg_dir = root.join("config");
            std::fs::create_dir_all(&cfg_dir).expect("create config dir");
            std::fs::write(
                cfg_dir.join("browser_settings.json"),
                serde_json::to_vec_pretty(&json!({
                    "nostrRelays": [],
                    "blossomReadServers": [],
                    "blossomWriteServers": [],
                    "allowedNpubs": [owner_npub.clone()],
                    "enableFips": true,
                    "enableFipsUdp": false,
                    "enableFipsWebrtc": false,
                    "enableFipsLanDiscovery": false,
                    "fipsRelays": [],
                    "fipsWebsocketSeedUrls": [],
                    "fipsLocalRendezvousAddr": rendezvous_addr,
                    "fetchFromFipsPeers": true,
                    "decentralizedPubsub": true,
                    "nostrEventTransport": "fips-local-only",
                    "fipsPubsubMaxInboundRoutedPeers": 8,
                    "peerBudget": {
                        "enabled": true,
                        "baseline_upload_bytes_per_sec": 1048576,
                        "baseline_burst_bytes": 2097152,
                        "baseline_max_concurrent": 2,
                        "baseline_allow_forwarding": false,
                        "global_baseline_upload_bytes_per_sec": 2097152,
                        "helpful_min_received_bytes": 16
                    },
                    "socialGraphCrawlDepth": 0
                }))
                .expect("serialize settings"),
            )
            .expect("write settings");
        };

        write_serverless_settings(temp_a.path());
        write_serverless_settings(temp_b.path());

        let runtime_a =
            HostDaemonRuntime::start(HostDaemonOptions::new(temp_a.path())).expect("start a");
        let runtime_b =
            HostDaemonRuntime::start(HostDaemonOptions::new(temp_b.path())).expect("start b");
        let status_a = runtime_a.status();
        let status_b = runtime_b.status();
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .expect("http client");

        // Wait for serverless local-rendezvous FIPS convergence between A and B.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let payload: serde_json::Value = client
                .get(format!("{}/api/status", status_b.base_url))
                .send()
                .expect("status b")
                .json()
                .expect("json status b");
            assert_eq!(payload["upstream"]["nostr_relays"].as_u64(), Some(0));
            assert_eq!(payload["upstream"]["blossom_servers"].as_u64(), Some(0));
            assert_eq!(payload["fips"]["enabled"].as_bool(), Some(true));
            assert_eq!(
                payload["fips"]["peer_budget"]["enabled"].as_bool(),
                Some(true)
            );
            if payload["fips"]["connected_peers"].as_u64().unwrap_or(0) >= 1 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "embedded daemons failed to connect over serverless FIPS: {payload}"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        // Upload a CHK-like high-entropy blob into A via signed Blossom PUT /upload
        // (same path authorized local git.iris.to uses).
        let mut blob = vec![0u8; 4096];
        for (i, byte) in blob.iter_mut().enumerate() {
            *byte = ((i * 73 + 19) ^ (i >> 3)) as u8;
        }
        let hash = hashtree_core::sha256(&blob);
        let hash_hex = hashtree_core::to_hex(&hash);
        let put_resp = client
            .put(format!("{}/upload", status_a.base_url))
            .header("Authorization", create_blossom_auth(&owner_keys, "upload"))
            .header("Content-Type", "application/octet-stream")
            .body(blob.clone())
            .send()
            .expect("put blob to a");
        assert!(
            put_resp.status().is_success(),
            "put failed: {}",
            put_resp.status()
        );

        // Fetch the blob from B with 0 Blossom servers and 0 relays -> must arrive over serverless FIPS.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let fetched = loop {
            let resp = client
                .get(format!("{}/{hash_hex}", status_b.base_url))
                .send()
                .expect("get blob from b");
            if resp.status().is_success() {
                break resp.bytes().expect("blob bytes").to_vec();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "blob not fetched over serverless FIPS: {}",
                resp.status()
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        assert_eq!(fetched, blob);

        // Verify B recorded verified received bytes from A (mutually helpful reciprocity tracking)
        // and A recorded served bytes under its peer_budget.
        let status_b_after: serde_json::Value = client
            .get(format!("{}/api/status", status_b.base_url))
            .send()
            .expect("status b after")
            .json()
            .expect("json b after");
        let status_a_after: serde_json::Value = client
            .get(format!("{}/api/status", status_a.base_url))
            .send()
            .expect("status a after")
            .json()
            .expect("json a after");
        assert!(
            status_b_after["fips"]["peer_budget"]["total_verified_received_bytes"]
                .as_u64()
                .unwrap_or(0)
                >= blob.len() as u64,
            "B should credit A for verified received bytes: {status_b_after}"
        );
        assert!(
            status_b_after["fips"]["peer_budget"]["helpful_peers"]
                .as_u64()
                .unwrap_or(0)
                >= 1,
            "A should promote to helpful peer on B: {status_b_after}"
        );
        assert!(
            status_a_after["fips"]["peer_budget"]["total_served_bytes"]
                .as_u64()
                .unwrap_or(0)
                >= blob.len() as u64,
            "A should account served bytes under peer_budget: {status_a_after}"
        );
    }

    #[test]
    fn browser_config_maps_paid_cache_cashu_mints_and_ciphertext_only() {
        let temp = TempDir::new().expect("temp dir");
        let config_dir = temp.path().join("config");
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::create_dir_all(&data_dir).expect("data dir");
        std::fs::write(
            config_dir.join("browser_settings.json"),
            serde_json::to_vec(&json!({
                "storageMaxSizeGb": 25,
                "cashuAcceptedMints": ["https://mint.minibits.cash/Bitcoin", "  "],
                "paidRetrieval": {
                    "cache_ciphertext_only": true,
                    "provider": {
                        "forward": true,
                        "paying_only": false
                    }
                },
                "torrentSeeder": {
                    "enabled": true,
                    "retain_paid_hashes": true,
                    "max_disk_gb": 25,
                    "scan_interval_secs": 30
                }
            }))
            .expect("serialize settings"),
        )
        .expect("write settings");

        let cfg = browser_config(&data_dir, &config_dir);
        assert_eq!(cfg.storage.max_size_gb, 25);
        assert_eq!(
            cfg.cashu.accepted_mints,
            vec!["https://mint.minibits.cash/Bitcoin".to_string()]
        );
        assert_eq!(
            cfg.cashu.default_mint.as_deref(),
            Some("https://mint.minibits.cash/Bitcoin")
        );
        assert!(cfg.paid_retrieval.cache_ciphertext_only);
        assert!(cfg
            .paid_retrieval
            .provider
            .as_ref()
            .is_some_and(|p| p.forward));
        assert!(cfg.torrent_seeder.enabled);
        assert!(cfg.torrent_seeder.retain_paid_hashes);
        assert_eq!(cfg.torrent_seeder.max_disk_gb, 25);
        assert_eq!(cfg.torrent_seeder.scan_interval_secs, 30);
    }
}
