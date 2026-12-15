//! End-to-end real `git` + `git-remote-htree` + `htree` daemon full-P2P WebRTC test.
//!
//! Proves real `git push`, `git clone`, and `git pull` (plus cloning a repo whose
//! root lives ONLY inside a peer's `nostr-event-index` B-tree) work over strict
//! 2-hop WebRTC (`Daemon A <-> Transit B <-> Daemon C`) with:
//!  - ZERO Nostr relays (`event_transport = "fips-local-only"`, `relays = []`, `fips_relays = []`)
//!  - ZERO Blossom servers (`read_servers = []`, `write_servers = []`)
//!  - ZERO UDP and ZERO LAN discovery
//!  - `HTREE_LOCAL_DAEMON_ONLY=1` on every `git` invocation
//!  - Both bootstrap WebSocket seeds shut down before any Git traffic begins.

#![cfg(all(feature = "fips-webrtc", feature = "git-remote-wrapper"))]

use anyhow::{Context, Result};
use hashtree_cli::config::{Config, ConfiguredFipsPeer, NostrEventTransport};
use hashtree_cli::fips_transport::{
    new_daemon_nostr_cache, start_daemon_fips_transport, start_daemon_nostr_provider,
};
use hashtree_cli::server::HashtreeServer;
use hashtree_cli::storage::HashtreeStore;
use hashtree_fips_transport::{
    bind_fips_endpoint, BoundFipsEndpoint, FipsEndpoint, FipsEndpointOptions, PeerIdentity,
    WebSocketConfig, DEFAULT_FIPS_WEBRTC_MAX_CONNECTIONS,
};
use hashtree_nostr::{stored_event_from_nostr_sdk_event, NostrEventStore};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp, ToBech32};
use nostr_pubsub::{EventBus, EventSource, VerifiedEvent};
use std::collections::HashSet;
use std::net::{SocketAddr, SocketAddrV4, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::time::timeout;

fn reserve_tcp_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral tcp port");
    listener.local_addr().expect("local tcp addr")
}

fn reserve_local_rendezvous_addr() -> SocketAddrV4 {
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral udp port");
    match socket.local_addr().expect("local udp addr") {
        SocketAddr::V4(addr) => addr,
        SocketAddr::V6(_) => unreachable!("bound ipv4 loopback"),
    }
}

fn webrtc_peer_addr(npub: &str) -> String {
    let identity = PeerIdentity::from_npub(npub).expect("valid peer npub");
    format!("webrtc:{}", hex::encode(identity.pubkey_full().serialize()))
}

async fn start_ws_bootstrap_seed(scope: &str) -> Result<(BoundFipsEndpoint, String)> {
    let keys = Keys::generate();
    let addr = reserve_tcp_addr();
    let mut options = FipsEndpointOptions::new(keys.secret_key().to_bech32()?);
    options.discovery_scope = scope.to_string();
    options.relays.clear();
    options.enable_udp = false;
    options.enable_webrtc = false;
    options.enable_lan_discovery = false;
    options.enable_local_rendezvous = false;
    options.open_discovery_max_pending = 16;
    options.websocket = Some(WebSocketConfig {
        bind_addr: Some(addr.to_string()),
        path: Some("/fips".to_string()),
        ..Default::default()
    });
    let endpoint = bind_fips_endpoint(options).await?;
    Ok((endpoint, format!("ws://{addr}/fips")))
}

fn webrtc_daemon_config(
    scope: &str,
    bind_addr: SocketAddr,
    seed_urls: Vec<String>,
    direct_peers: &[String],
    pubsub_peers: &[String],
) -> Config {
    let mut config = Config::default();
    config.server.bind_address = bind_addr.to_string();
    config.server.enable_auth = false;
    config.server.public_writes = true;
    config.server.fips_discovery_scope = scope.to_string();
    config.server.fips_relays = Some(Vec::new());
    config.server.fips_websocket_seed_urls = Some(seed_urls);
    config.server.enable_fips_udp = false;
    config.server.enable_fips_webrtc = true;
    config.server.enable_fips_lan_discovery = false;
    config.server.fips_local_rendezvous_addr = Some(reserve_local_rendezvous_addr().to_string());
    config.server.fips_request_timeout_ms = 2_000;
    config.server.fips_peers = direct_peers
        .iter()
        .map(|npub| ConfiguredFipsPeer {
            npub: npub.clone(),
            udp_addresses: vec![webrtc_peer_addr(npub)],
        })
        .collect();
    config.nostr.relays.clear();
    config.nostr.event_transport = NostrEventTransport::FipsLocalOnly;
    config.nostr.fips_pubsub_peers = pubsub_peers.to_vec();
    config.nostr.fips_pubsub_max_inbound_routed_peers = 8;
    config.blossom.servers.clear();
    config.blossom.read_servers.clear();
    config.blossom.write_servers.clear();
    config.sync.enabled = false;
    config
}

async fn wait_for_webrtc_peer(endpoint: &FipsEndpoint, target_npub: &str) -> Result<()> {
    timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(peers) = endpoint.peers().await {
                if peers.iter().any(|peer| {
                    peer.npub == target_npub
                        && peer.connected
                        && peer.transport_type.as_deref() == Some("webrtc")
                }) {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for direct WebRTC peer {target_npub}"))
}

async fn connected_webrtc_peers(endpoint: &FipsEndpoint) -> Result<Vec<String>> {
    let mut npubs = endpoint
        .peers()
        .await?
        .into_iter()
        .filter(|peer| peer.connected && peer.transport_type.as_deref() == Some("webrtc"))
        .map(|peer| peer.npub)
        .collect::<Vec<_>>();
    npubs.sort();
    npubs.dedup();
    Ok(npubs)
}

fn write_git_client_home(home: &Path, keys: &Keys, daemon_addr: SocketAddr) -> Result<()> {
    let config_dir = home.join(".hashtree");
    std::fs::create_dir_all(&config_dir)?;
    let nsec = keys.secret_key().to_bech32()?;
    std::fs::write(config_dir.join("keys"), format!("{nsec} self\n"))?;
    let toml = format!(
        r#"
[server]
bind_address = "{daemon_addr}"
enable_auth = false
public_writes = true

[nostr]
relays = []
event_transport = "fips-local-only"

[blossom]
servers = []
read_servers = []
write_servers = []
discover_author_servers = false
"#
    );
    std::fs::write(config_dir.join("config.toml"), toml)?;
    Ok(())
}

fn git_remote_bin_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_git-remote-htree"))
        .parent()
        .expect("git-remote-htree parent dir")
        .to_path_buf()
}

fn run_git_local_only(home: &Path, cwd: &Path, args: &[&str]) -> Result<String> {
    let bin_dir = git_remote_bin_dir();
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("PATH", path_env)
        .env("HTREE_LOCAL_DAEMON_ONLY", "1")
        .env("HTREE_ROOT_QUERY_WINDOW_MS", "300")
        .output()
        .with_context(|| format!("failed to spawn git {}", args.join(" ")))?;
    if !output.status.success() {
        anyhow::bail!(
            "git {} failed (status={}):\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn wait_for_health(addr: SocketAddr) -> Result<()> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    timeout(Duration::from_secs(5), async {
        loop {
            if http
                .get(format!("http://{addr}/health"))
                .send()
                .await
                .is_ok_and(|resp| resp.status().is_success())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("daemon HTTP server failed to start")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_push_clone_pull_and_nostr_event_index_over_2hop_webrtc_without_relays_or_blossom(
) -> Result<()> {
    let scope = format!("htree-git-webrtc-2hop-{}", uuid::Uuid::new_v4());
    let (seed_ab, seed_ab_url) = start_ws_bootstrap_seed(&scope).await?;
    let (seed_bc, seed_bc_url) = start_ws_bootstrap_seed(&scope).await?;

    let keys_a = Keys::generate();
    let keys_b = Keys::generate();
    let keys_c = Keys::generate();
    let npub_a = keys_a.public_key().to_bech32()?;
    let npub_b = keys_b.public_key().to_bech32()?;
    let npub_c = keys_c.public_key().to_bech32()?;

    let addr_a = reserve_tcp_addr();
    let addr_b = reserve_tcp_addr();
    let addr_c = reserve_tcp_addr();

    let dir_a = TempDir::new()?;
    let dir_b = TempDir::new()?;
    let dir_c = TempDir::new()?;
    let store_a = Arc::new(HashtreeStore::new(dir_a.path().join("blobs"))?);
    let store_b = Arc::new(HashtreeStore::new(dir_b.path().join("blobs"))?);
    let store_c = Arc::new(HashtreeStore::new(dir_c.path().join("blobs"))?);

    let config_a = webrtc_daemon_config(
        &scope,
        addr_a,
        vec![seed_ab_url.clone()],
        std::slice::from_ref(&npub_b),
        std::slice::from_ref(&npub_c),
    );
    let config_b = webrtc_daemon_config(
        &scope,
        addr_b,
        vec![seed_ab_url, seed_bc_url.clone()],
        &[npub_a.clone(), npub_c.clone()],
        &[],
    );
    let config_c = webrtc_daemon_config(
        &scope,
        addr_c,
        vec![seed_bc_url],
        std::slice::from_ref(&npub_b),
        std::slice::from_ref(&npub_a),
    );

    let daemon_a = start_daemon_fips_transport(&config_a, &keys_a, store_a.clone(), Vec::new())
        .await?
        .expect("daemon A FIPS");
    let daemon_b = start_daemon_fips_transport(&config_b, &keys_b, store_b.clone(), Vec::new())
        .await?
        .expect("daemon B FIPS");
    let daemon_c = start_daemon_fips_transport(&config_c, &keys_c, store_c.clone(), Vec::new())
        .await?
        .expect("daemon C FIPS");

    let cache_a = new_daemon_nostr_cache(store_a.store_arc());
    let cache_c = new_daemon_nostr_cache(store_c.store_arc());
    let provider_a =
        start_daemon_nostr_provider(&config_a, Some(&daemon_a), Some(cache_a.clone()), None)
            .await?
            .expect("provider A");
    let provider_c =
        start_daemon_nostr_provider(&config_c, Some(&daemon_c), Some(cache_c.clone()), None)
            .await?
            .expect("provider C");

    let allowed = HashSet::from([keys_a.public_key().to_hex(), keys_c.public_key().to_hex()]);
    let server_a = HashtreeServer::new(store_a.clone(), addr_a.to_string())
        .with_public_writes(true)
        .with_allowed_pubkeys(allowed.clone())
        .with_fips_blob_resolver(daemon_a.blob_resolver.clone())
        .with_nostr_provider(provider_a.clone())
        .with_nostr_event_transport(NostrEventTransport::FipsLocalOnly)
        .with_nostr_relay_urls(Vec::new());
    let server_c = HashtreeServer::new(store_c.clone(), addr_c.to_string())
        .with_public_writes(true)
        .with_allowed_pubkeys(allowed)
        .with_fips_blob_resolver(daemon_c.blob_resolver.clone())
        .with_nostr_provider(provider_c.clone())
        .with_nostr_event_transport(NostrEventTransport::FipsLocalOnly)
        .with_nostr_relay_urls(Vec::new());
    let task_a = tokio::spawn(async move {
        let _ = server_a.run().await;
    });
    let task_c = tokio::spawn(async move {
        let _ = server_c.run().await;
    });

    let run = async {
        tokio::try_join!(
            wait_for_health(addr_a),
            wait_for_health(addr_c),
            wait_for_webrtc_peer(&daemon_a.endpoint, &npub_b),
            wait_for_webrtc_peer(&daemon_b.endpoint, &npub_a),
            wait_for_webrtc_peer(&daemon_b.endpoint, &npub_c),
            wait_for_webrtc_peer(&daemon_c.endpoint, &npub_b),
        )?;

        // Shut down BOTH bootstrap WS seeds before any git operations begin.
        seed_ab.native_endpoint.shutdown().await?;
        seed_bc.native_endpoint.shutdown().await?;

        assert_eq!(
            connected_webrtc_peers(&daemon_a.endpoint).await?,
            vec![npub_b.clone()]
        );
        assert_eq!(
            connected_webrtc_peers(&daemon_c.endpoint).await?,
            vec![npub_b.clone()]
        );

        let home_a = TempDir::new()?;
        let home_c = TempDir::new()?;
        write_git_client_home(home_a.path(), &keys_a, addr_a)?;
        write_git_client_home(home_c.path(), &keys_c, addr_c)?;

        // 1. Peer A creates a real Git repo and pushes via `git-remote-htree` with HTREE_LOCAL_DAEMON_ONLY=1.
        let repo_a_dir = TempDir::new()?;
        let home_a_path = home_a.path().to_path_buf();
        let home_c_path = home_c.path().to_path_buf();
        let repo_a_path = repo_a_dir.path().to_path_buf();
        let clone_c_dir = TempDir::new()?;
        let clone_c_parent = clone_c_dir.path().to_path_buf();
        let remote_url = format!("htree://{npub_a}/webrtc-git-repo");

        let git_started = Instant::now();
        let repo_a_for_push = repo_a_path.clone();
        let home_a_for_push = home_a_path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            run_git_local_only(&home_a_for_push, &repo_a_for_push, &["init", "-b", "main"])?;
            run_git_local_only(
                &home_a_for_push,
                &repo_a_for_push,
                &["config", "user.name", "Peer A"],
            )?;
            run_git_local_only(
                &home_a_for_push,
                &repo_a_for_push,
                &["config", "user.email", "peera@example.invalid"],
            )?;
            std::fs::write(
                repo_a_for_push.join("README.md"),
                "# 2-hop WebRTC Git\nv1\n",
            )?;
            run_git_local_only(&home_a_for_push, &repo_a_for_push, &["add", "."])?;
            run_git_local_only(
                &home_a_for_push,
                &repo_a_for_push,
                &["commit", "-m", "Commit 1 over WebRTC"],
            )?;
            run_git_local_only(
                &home_a_for_push,
                &repo_a_for_push,
                &["remote", "add", "origin", "htree://self/webrtc-git-repo"],
            )?;
            // Initial creation in local-daemon-only mode requires --force because a
            // quiet P2P lookup cannot prove remote absence; subsequent pushes stay non-forced.
            run_git_local_only(
                &home_a_for_push,
                &repo_a_for_push,
                &["push", "-u", "--force", "origin", "main"],
            )?;
            Ok(())
        })
        .await??;

        // 2. Peer C (strictly 2 hops away over pure WebRTC!) clones with HTREE_LOCAL_DAEMON_ONLY=1.
        let home_c_for_clone = home_c_path.clone();
        let clone_parent_1 = clone_c_parent.clone();
        let remote_url_clone = remote_url.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            run_git_local_only(
                &home_c_for_clone,
                &clone_parent_1,
                &["clone", &remote_url_clone, "cloned"],
            )?;
            Ok(())
        })
        .await??;

        let cloned_repo_path = clone_c_parent.join("cloned");
        assert_eq!(
            std::fs::read_to_string(cloned_repo_path.join("README.md"))?,
            "# 2-hop WebRTC Git\nv1\n"
        );

        // 3. Peer A pushes Commit 2 -> Peer C runs `git pull` with HTREE_LOCAL_DAEMON_ONLY=1!
        let repo_a_for_v2 = repo_a_path.clone();
        let home_a_for_v2 = home_a_path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            std::fs::write(repo_a_for_v2.join("README.md"), "# 2-hop WebRTC Git\nv2\n")?;
            std::fs::write(
                repo_a_for_v2.join("update.txt"),
                "pulled over 2-hop WebRTC\n",
            )?;
            run_git_local_only(&home_a_for_v2, &repo_a_for_v2, &["add", "."])?;
            run_git_local_only(
                &home_a_for_v2,
                &repo_a_for_v2,
                &["commit", "-m", "Commit 2 over WebRTC"],
            )?;
            run_git_local_only(&home_a_for_v2, &repo_a_for_v2, &["push", "origin", "main"])?;
            Ok(())
        })
        .await??;

        let home_c_for_pull = home_c_path.clone();
        let cloned_for_pull = cloned_repo_path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            run_git_local_only(
                &home_c_for_pull,
                &cloned_for_pull,
                &["pull", "origin", "main"],
            )?;
            Ok(())
        })
        .await??;

        assert_eq!(
            std::fs::read_to_string(cloned_repo_path.join("README.md"))?,
            "# 2-hop WebRTC Git\nv2\n"
        );
        assert_eq!(
            std::fs::read_to_string(cloned_repo_path.join("update.txt"))?,
            "pulled over 2-hop WebRTC\n"
        );

        // 4. `hashtree-nostr` index (`nostr-event-index`):
        // Create an alias signed root event for `indexed-git-repo` pointing to the EXACT Git tree
        // pushed above, store it ONLY inside Daemon A's `nostr-event-index` B-tree (never publish
        // `indexed-git-repo` directly to pubsub!), and publish ONLY the `nostr-event-index` root!
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;
        let resolved_a: serde_json::Value = http
            .get(format!(
                "http://{addr_a}/api/nostr/resolve/{npub_a}/webrtc-git-repo"
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let repo_hash = resolved_a["hash"]
            .as_str()
            .context("missing pushed repo hash on Daemon A")?;
        let mut indexed_repo_tags = vec![
            Tag::identifier("indexed-git-repo"),
            Tag::parse(["l", "hashtree"])?,
            Tag::parse(["l", "git"])?,
            Tag::parse(["hash", repo_hash])?,
        ];
        if let Some(key_hex) = resolved_a["key_tag"].as_str() {
            indexed_repo_tags.push(Tag::parse(["key", key_hex])?);
        }
        let indexed_repo_event = EventBuilder::new(Kind::Custom(30_064), "")
            .tags(indexed_repo_tags)
            .custom_created_at(Timestamp::now())
            .sign_with_keys(&keys_a)?;

        let event_store_a = NostrEventStore::new(store_a.store_arc());
        let index_root = event_store_a
            .build(
                None,
                [stored_event_from_nostr_sdk_event(&indexed_repo_event)],
            )
            .await?
            .context("nostr-event-index build returned empty root")?;
        let mut index_tags = vec![
            Tag::identifier("nostr-event-index"),
            Tag::parse(["l", "hashtree"])?,
            Tag::parse(["hash", &hex::encode(index_root.hash)])?,
        ];
        if let Some(key) = index_root.key {
            index_tags.push(Tag::parse(["key", &hex::encode(key)])?);
        }
        let index_pointer = EventBuilder::new(Kind::Custom(30_064), "")
            .tags(index_tags)
            .custom_created_at(Timestamp::now())
            .sign_with_keys(&keys_a)?;
        provider_a
            .publish(
                VerifiedEvent::try_from(index_pointer)?,
                EventSource::local_index("daemon-a-git-index"),
            )
            .await?;

        // Peer C clones `indexed-git-repo` strictly via `nostr-event-index` over 2-hop WebRTC!
        let indexed_url = format!("htree://{npub_a}/indexed-git-repo");
        let home_c_for_idx = home_c_path.clone();
        let clone_parent_idx = clone_c_parent.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            run_git_local_only(
                &home_c_for_idx,
                &clone_parent_idx,
                &["clone", &indexed_url, "cloned-from-index"],
            )?;
            Ok(())
        })
        .await??;

        let indexed_clone_path = clone_c_parent.join("cloned-from-index");
        assert_eq!(
            std::fs::read_to_string(indexed_clone_path.join("update.txt"))?,
            "pulled over 2-hop WebRTC\n"
        );

        let git_elapsed = git_started.elapsed();
        assert!(
            git_elapsed < Duration::from_secs(30),
            "full 2-hop WebRTC git push+clone+pull+indexed-clone took too long: {git_elapsed:?}"
        );
        assert_eq!(
            connected_webrtc_peers(&daemon_a.endpoint).await?,
            vec![npub_b.clone()]
        );
        assert_eq!(
            connected_webrtc_peers(&daemon_c.endpoint).await?,
            vec![npub_b.clone()]
        );
        assert!(daemon_b.endpoint.peers().await?.len() <= DEFAULT_FIPS_WEBRTC_MAX_CONNECTIONS);

        Ok::<(), anyhow::Error>(())
    }
    .await;

    task_a.abort();
    task_c.abort();
    provider_a.shutdown().await;
    provider_c.shutdown().await;
    daemon_a.shutdown().await;
    daemon_b.shutdown().await;
    daemon_c.shutdown().await;
    run
}
