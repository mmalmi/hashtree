//! Pure WebRTC full-P2P + 2-hop multihop + `nostr-event-index` daemon tests.
//!
//! Proves `htree` daemons operate with ZERO Nostr relays, ZERO Blossom servers,
//! ZERO UDP, and ZERO LAN discovery — strictly over direct WebRTC DataChannels
//! (including 2-hop `A <-> B <-> C` after shutting down bootstrap WS seeds),
//! covering:
//!  - `nostr-pubsub` live subscribing and querying
//!  - `hashtree-nostr` index (`nostr-event-index`) B-tree resolution over WebRTC
//!  - `hashtree` Git tree / blob seeding over 2-hop WebRTC
//!  - Resource and latency budgets (bounded connections, fast queries, idle stability).

use super::*;
use crate::config::ConfiguredFipsPeer;
use crate::server::HashtreeServer;
use hashtree_core::{HashTree, HashTreeConfig, LinkType};
use hashtree_nostr::{stored_event_from_nostr_sdk_event, NostrEventStore};
use nostr::{EventBuilder, Filter, Kind, Tag, Timestamp};
use nostr_pubsub::{EventBus, QueryOptions, VerifiedEvent};
use std::time::Instant;

fn reserve_tcp_addr() -> std::net::SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral tcp port");
    listener.local_addr().expect("local tcp addr")
}

fn webrtc_peer_addr(npub: &str) -> String {
    let identity = PeerIdentity::from_npub(npub).expect("valid peer npub");
    format!("webrtc:{}", hex::encode(identity.pubkey_full().serialize()))
}

async fn start_ws_bootstrap_seed(scope: &str) -> Result<(BoundFipsEndpoint, String)> {
    let keys = nostr::Keys::generate();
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

fn webrtc_only_daemon_config(
    scope: &str,
    seed_urls: Vec<String>,
    direct_peer_npubs: &[String],
    pubsub_peer_npubs: &[String],
) -> Config {
    let mut config = Config::default();
    config.server.enable_auth = false;
    config.server.fips_discovery_scope = scope.to_string();
    config.server.fips_relays = Some(Vec::new());
    config.server.fips_websocket_seed_urls = Some(seed_urls);
    config.server.enable_fips_udp = false;
    config.server.enable_fips_webrtc = true;
    config.server.enable_fips_lan_discovery = false;
    // Isolate local loopback rendezvous per daemon so peers cannot link over loopback rendezvous.
    config.server.fips_local_rendezvous_addr = Some(reserve_local_rendezvous_addr().to_string());
    config.server.fips_request_timeout_ms = 2_000;
    config.server.fips_peers = direct_peer_npubs
        .iter()
        .map(|npub| ConfiguredFipsPeer {
            npub: npub.clone(),
            udp_addresses: vec![webrtc_peer_addr(npub)],
        })
        .collect();
    config.nostr.relays.clear();
    config.nostr.event_transport = NostrEventTransport::FipsLocalOnly;
    config.nostr.fips_pubsub_peers = pubsub_peer_npubs.to_vec();
    config.nostr.fips_pubsub_max_inbound_routed_peers = 8;
    config.blossom.servers.clear();
    config.blossom.read_servers.clear();
    config.blossom.write_servers.clear();
    config.sync.enabled = false;
    config
}

async fn wait_for_webrtc_peer(endpoint: &FipsEndpoint, target_npub: &str) -> Result<()> {
    let result = timeout(Duration::from_secs(20), async {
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
    .await;
    if result.is_err() {
        let peers = endpoint.peers().await.unwrap_or_default();
        anyhow::bail!(
            "timed out waiting for direct WebRTC peer {target_npub}; peers={:?}",
            peers
                .iter()
                .map(|p| (&p.npub, p.connected, &p.transport_type, &p.transport_addr))
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}

async fn connected_webrtc_peer_npubs(endpoint: &FipsEndpoint) -> Result<Vec<String>> {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webrtc_multihop_full_p2p_pubsub_nostr_event_index_and_git_seeding() -> Result<()> {
    let scope = format!("htree-webrtc-multihop-{}", uuid::Uuid::new_v4());
    let (seed_ab, seed_ab_url) = start_ws_bootstrap_seed(&scope).await?;
    let (seed_bc, seed_bc_url) = start_ws_bootstrap_seed(&scope).await?;

    let keys_a = nostr::Keys::generate();
    let keys_b = nostr::Keys::generate();
    let keys_c = nostr::Keys::generate();
    let npub_a = keys_a.public_key().to_bech32()?;
    let npub_b = keys_b.public_key().to_bech32()?;
    let npub_c = keys_c.public_key().to_bech32()?;

    let dir_a = tempfile::tempdir()?;
    let dir_b = tempfile::tempdir()?;
    let dir_c = tempfile::tempdir()?;
    let store_a = Arc::new(HashtreeStore::new(dir_a.path().join("blobs"))?);
    let store_b = Arc::new(HashtreeStore::new(dir_b.path().join("blobs"))?);
    let store_c = Arc::new(HashtreeStore::new(dir_c.path().join("blobs"))?);

    // Strict 2-hop topology: A <-> B <-> C. A and C only peer with B over WebRTC.
    let config_a = webrtc_only_daemon_config(
        &scope,
        vec![seed_ab_url.clone()],
        std::slice::from_ref(&npub_b),
        std::slice::from_ref(&npub_c),
    );
    let config_b = webrtc_only_daemon_config(
        &scope,
        vec![seed_ab_url, seed_bc_url.clone()],
        &[npub_a.clone(), npub_c.clone()],
        &[],
    );
    let config_c = webrtc_only_daemon_config(
        &scope,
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

    let run = async {
        // Wait for direct WebRTC links A <-> B and B <-> C.
        tokio::try_join!(
            wait_for_webrtc_peer(&daemon_a.endpoint, &npub_b),
            wait_for_webrtc_peer(&daemon_b.endpoint, &npub_a),
            wait_for_webrtc_peer(&daemon_b.endpoint, &npub_c),
            wait_for_webrtc_peer(&daemon_c.endpoint, &npub_b),
        )?;

        // Shut down BOTH WebSocket bootstrap seeds completely before any application traffic.
        seed_ab.native_endpoint.shutdown().await?;
        seed_bc.native_endpoint.shutdown().await?;

        // Verify strict 2-hop WebRTC topology (no direct A <-> C link).
        let webrtc_a = connected_webrtc_peer_npubs(&daemon_a.endpoint).await?;
        let webrtc_b = connected_webrtc_peer_npubs(&daemon_b.endpoint).await?;
        let webrtc_c = connected_webrtc_peer_npubs(&daemon_c.endpoint).await?;
        assert_eq!(webrtc_a, vec![npub_b.clone()]);
        let mut expected_b = vec![npub_a.clone(), npub_c.clone()];
        expected_b.sort();
        assert_eq!(webrtc_b, expected_b);
        assert_eq!(webrtc_c, vec![npub_b.clone()]);

        // 1. Multihop nostr-pubsub LIVE SUBSCRIBE and QUERY over pure WebRTC (A -> B -> C).
        let author = nostr::Keys::generate();
        let author_npub = author.public_key().to_bech32()?;
        let pubsub_c = daemon_c
            .pubsub_client
            .as_ref()
            .expect("daemon C pubsub client");

        let live_note = EventBuilder::new(Kind::TextNote, "webrtc-2hop-live-note")
            .tag(Tag::parse(["t", "webrtc-2hop"])?)
            .sign_with_keys(&author)?;
        let mut live_rx = pubsub_c
            .subscribe(vec![Filter::new().id(live_note.id)])
            .await?;
        let pubsub_start = Instant::now();
        provider_a
            .publish(
                VerifiedEvent::try_from(live_note.clone())?,
                EventSource::local_index("daemon-a"),
            )
            .await?;
        let delivered = timeout(Duration::from_secs(10), live_rx.recv())
            .await
            .context("timed out waiting for 2-hop WebRTC live subscribe event")?
            .context("live subscription closed early")?;
        assert_eq!(delivered.event.as_event().id, live_note.id);
        let live_elapsed = pubsub_start.elapsed();
        assert!(
            live_elapsed < Duration::from_secs(8),
            "2-hop WebRTC live subscribe took too long: {live_elapsed:?}"
        );
        drop(live_rx);

        // Historical query for a fresh unsubscribed event over 2-hop WebRTC.
        let query_note = EventBuilder::new(Kind::Custom(1621), "webrtc-2hop-nip34-issue")
            .tag(Tag::parse(["subject", "2-hop WebRTC NIP-34 issue"])?)
            .sign_with_keys(&author)?;
        provider_a
            .publish(
                VerifiedEvent::try_from(query_note.clone())?,
                EventSource::local_index("daemon-a"),
            )
            .await?;
        let queried = provider_c
            .query(
                vec![Filter::new().id(query_note.id)],
                QueryOptions { limit: Some(1) },
            )
            .await?;
        assert_eq!(queried.events.len(), 1);
        assert_eq!(queried.events[0].event.as_event().id, query_note.id);

        // 2. Multihop `hashtree-nostr` index (`nostr-event-index`) + Git repo seeding over pure WebRTC!
        // Build a CHK-encrypted Git-like hashtree on Daemon A (matching real `git-remote-htree`).
        let tree_a = HashTree::new(HashTreeConfig::new(store_a.store_arc()));
        let commit_sha = "42".repeat(20);
        let readme_bytes = b"# WebRTC Multihop Indexed Repo\n\nResolved strictly via nostr-event-index over 2-hop WebRTC.\n".to_vec();
        let (readme_cid, readme_size) = tree_a.put(&readme_bytes).await?;
        let (head_cid, head_size) = tree_a.put(format!("{commit_sha}\n").as_bytes()).await?;
        let empty = tree_a.put_directory(vec![]).await?;
        let heads = tree_a
            .set_entry(&empty, &[], "main", &head_cid, head_size, LinkType::Blob)
            .await?;
        let refs = tree_a
            .set_entry(&empty, &[], "heads", &heads, 0, LinkType::Dir)
            .await?;
        let git_dir = tree_a
            .set_entry(&empty, &[], "refs", &refs, 0, LinkType::Dir)
            .await?;
        let with_git = tree_a
            .set_entry(&empty, &[], ".git", &git_dir, 0, LinkType::Dir)
            .await?;
        let repo_root = tree_a
            .set_entry(
                &with_git,
                &[],
                "README.md",
                &readme_cid,
                readme_size,
                LinkType::Blob,
            )
            .await?;

        // Sign the historical repo root and profile — store them ONLY inside Daemon A's
        // `nostr-event-index` B-tree (never publish them directly over nostr-pubsub!).
        let repo_name = "webrtc-indexed-repo";
        let mut repo_tags = vec![
            Tag::identifier(repo_name),
            Tag::parse(["l", "hashtree"])?,
            Tag::parse(["l", "git"])?,
            Tag::parse(["hash", &hex::encode(repo_root.hash)])?,
        ];
        if let Some(key) = repo_root.key {
            repo_tags.push(Tag::parse(["key", &hex::encode(key)])?);
        }
        let repo_root_event = EventBuilder::new(Kind::Custom(30_064), "")
            .tags(repo_tags)
            .custom_created_at(Timestamp::from(1_700_000_100))
            .sign_with_keys(&author)?;
        let profile_event = EventBuilder::new(
            Kind::Metadata,
            serde_json::json!({ "name": "webrtc-index-dev", "display_name": "WebRTC Index Dev" })
                .to_string(),
        )
        .custom_created_at(Timestamp::from(1_700_000_200))
        .sign_with_keys(&author)?;

        let event_store_a = NostrEventStore::new(store_a.store_arc());
        let index_root = event_store_a
            .build(
                None,
                [
                    stored_event_from_nostr_sdk_event(&repo_root_event),
                    stored_event_from_nostr_sdk_event(&profile_event),
                ],
            )
            .await?
            .context("nostr-event-index build returned empty root")?;

        // Publish ONLY the tiny `nostr-event-index` pointer event on Daemon A.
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
            .custom_created_at(Timestamp::from(1_700_000_300))
            .sign_with_keys(&keys_a)?;
        provider_a
            .publish(
                VerifiedEvent::try_from(index_pointer)?,
                EventSource::local_index("daemon-a-index"),
            )
            .await?;

        // Start Daemon C's HTTP server (with 0 relays, 0 Blossom, FipsLocalOnly + 2-hop WebRTC blob resolver).
        let server_c_addr = reserve_tcp_addr();
        let server_c = HashtreeServer::new(store_c.clone(), server_c_addr.to_string())
            .with_allowed_pubkeys(HashSet::from([author.public_key().to_hex()]))
            .with_fips_blob_resolver(daemon_c.blob_resolver.clone())
            .with_nostr_provider(provider_c.clone())
            .with_nostr_event_transport(NostrEventTransport::FipsLocalOnly)
            .with_nostr_relay_urls(Vec::new());
        let server_task = tokio::spawn(async move {
            let _ = server_c.run().await;
        });

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()?;
        let base_c = format!("http://{server_c_addr}");
        timeout(Duration::from_secs(5), async {
            loop {
                if http
                    .get(format!("{base_c}/health"))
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
        .context("Daemon C HTTP server failed to start")?;

        let index_start = Instant::now();
        // Resolve the repo root on Daemon C — it exists ONLY in Daemon A's `nostr-event-index`!
        let resolve_resp: serde_json::Value = http
            .get(format!(
                "{base_c}/api/nostr/resolve/{author_npub}/{repo_name}"
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(
            resolve_resp["hash"].as_str(),
            Some(hex::encode(repo_root.hash).as_str()),
            "Daemon C did not resolve repo root from 2-hop WebRTC nostr-event-index: {resolve_resp}"
        );

        // Resolve the profile on Daemon C — also exists ONLY in Daemon A's `nostr-event-index`!
        let profile_resp: serde_json::Value = http
            .get(format!(
                "{base_c}/api/nostr/profile/{}",
                author.public_key().to_hex()
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(
            profile_resp["profile"]["display_name"].as_str(),
            Some("WebRTC Index Dev"),
            "Daemon C did not resolve profile from 2-hop WebRTC nostr-event-index: {profile_resp}"
        );

        // Fetch the Git repo's README.md through Daemon C's HTTP server over 2-hop WebRTC!
        let blob_start = Instant::now();
        let readme_resp = http
            .get(format!("{base_c}/htree/{author_npub}/{repo_name}/README.md"))
            .send()
            .await?;
        let readme_status = readme_resp.status();
        let fetched_readme = readme_resp.bytes().await?;
        anyhow::ensure!(
            readme_status.is_success(),
            "GET /htree/.../README.md failed with {readme_status}: {}",
            String::from_utf8_lossy(&fetched_readme)
        );
        assert_eq!(fetched_readme.as_ref(), readme_bytes.as_slice());
        let blob_elapsed = blob_start.elapsed();
        assert!(
            blob_elapsed < Duration::from_secs(3),
            "2-hop WebRTC Git tree/blob transfer exceeded latency budget: {blob_elapsed:?}"
        );

        // Publish a newer commit root (v2) directly on Daemon A and verify Daemon C's
        // non-refresh `/api/nostr/resolve` (used by `HTREE_LOCAL_DAEMON_ONLY=1 git pull`)
        // resolves v2 instead of returning a stale cached v1 root.
        let readme_v2_bytes = b"# WebRTC Multihop Indexed Repo v2\n\nUpdated over 2-hop WebRTC.\n".to_vec();
        let (readme_v2_cid, readme_v2_size) = tree_a.put(&readme_v2_bytes).await?;
        let repo_root_v2 = tree_a
            .set_entry(
                &repo_root,
                &[],
                "README.md",
                &readme_v2_cid,
                readme_v2_size,
                LinkType::Blob,
            )
            .await?;
        let mut repo_v2_tags = vec![
            Tag::identifier(repo_name),
            Tag::parse(["l", "hashtree"])?,
            Tag::parse(["l", "git"])?,
            Tag::parse(["hash", &hex::encode(repo_root_v2.hash)])?,
        ];
        if let Some(key) = repo_root_v2.key {
            repo_v2_tags.push(Tag::parse(["key", &hex::encode(key)])?);
        }
        let repo_root_v2_event = EventBuilder::new(Kind::Custom(30_064), "")
            .tags(repo_v2_tags)
            .custom_created_at(Timestamp::from(1_700_000_500))
            .sign_with_keys(&author)?;
        provider_a
            .publish(
                VerifiedEvent::try_from(repo_root_v2_event)?,
                EventSource::local_index("daemon-a-v2"),
            )
            .await?;
        let resolve_v2_resp: serde_json::Value = http
            .get(format!(
                "{base_c}/api/nostr/resolve/{author_npub}/{repo_name}"
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(
            resolve_v2_resp["hash"].as_str(),
            Some(hex::encode(repo_root_v2.hash).as_str()),
            "FipsLocalOnly /api/nostr/resolve without ?refresh=1 must pick up newer root: {resolve_v2_resp}"
        );
        let index_elapsed = index_start.elapsed();
        assert!(
            index_elapsed < Duration::from_secs(12),
            "2-hop WebRTC nostr-event-index + tree fetch exceeded latency budget: {index_elapsed:?}"
        );

        // 3. Resource & idle hygiene checks.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let final_a = connected_webrtc_peer_npubs(&daemon_a.endpoint).await?;
        let final_c = connected_webrtc_peer_npubs(&daemon_c.endpoint).await?;
        assert_eq!(final_a, vec![npub_b.clone()]);
        assert_eq!(final_c, vec![npub_b.clone()]);
        assert!(
            daemon_b.endpoint.peers().await?.len()
                <= hashtree_fips_transport::DEFAULT_FIPS_WEBRTC_MAX_CONNECTIONS
        );
        assert!(pubsub_c.connected_peer_count()? <= pubsub_c.options().max_connected_peers);

        server_task.abort();
        Ok::<(), anyhow::Error>(())
    }
    .await;

    provider_a.shutdown().await;
    provider_c.shutdown().await;
    daemon_a.shutdown().await;
    daemon_b.shutdown().await;
    daemon_c.shutdown().await;
    run
}
