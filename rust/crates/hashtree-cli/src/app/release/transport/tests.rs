use super::*;
use hashtree_cli::fips_transport::{start_daemon_fips_transport, start_daemon_nostr_provider};
use hashtree_cli::{HashtreeServer, HashtreeStore, NostrToBech32};
use hashtree_core::{DirEntry, HashTree, HashTreeConfig, LinkType};
use hashtree_fips_transport::{
    bind_fips_endpoint, set_fips_peer_configs, FipsEndpointOptions, FipsPeerConfig,
};
use hashtree_updater::PubsubRootResolver;
use nostr_pubsub::{EventBus, QueryOptions};
use nostr_pubsub_fips::FipsPubsubClient;
use std::sync::Arc;

#[path = "../../../../tests/common/mod.rs"]
mod common;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_release_publication_preserves_the_exact_signed_head() -> Result<()> {
    let relay = common::test_relay::TestRelay::new();
    let keys = NostrKeys::generate();
    let event = NostrRootResolver::root_event_builder("releases/test", &Cid::public([5; 32]), None)
        .custom_created_at(Timestamp::from(1))
        .sign_with_keys(&keys)?;
    publish_legacy_head(&[relay.url()], &event).await?;
    let client = nostr_sdk::Client::default();
    client.add_relay(relay.url()).await?;
    client.connect().await;
    let events = client
        .fetch_events(nostr::Filter::new().id(event.id), Duration::from_secs(2))
        .await;
    client.shutdown().await;
    let events = events?;
    assert_eq!(events.len(), 1);
    assert_eq!(events.iter().next(), Some(&event));
    Ok(())
}

#[test]
fn release_daemon_url_stays_loopback() {
    assert_eq!(
        daemon_url("0.0.0.0:8080").unwrap().as_str(),
        "http://127.0.0.1:8080/"
    );
    assert_eq!(
        daemon_url("[::]:8080").unwrap().as_str(),
        "http://[::1]:8080/"
    );
    assert_eq!(
        daemon_url("localhost:8080").unwrap().as_str(),
        "http://127.0.0.1:8080/"
    );
    assert!(daemon_url("192.0.2.1:8080").is_err());
}

#[tokio::test]
async fn expected_root_accepts_only_explicit_empty_daemon_observations() -> Result<()> {
    use axum::{extract::Path, routing::get, Json, Router};
    let app = Router::new().route(
        "/api/nostr/resolve/:pubkey/:treename",
        get(|Path((pubkey, tree)): Path<(String, String)>| async move {
            let key = format!("{pubkey}/{tree}");
            Json(match tree.as_str() {
                "empty" => serde_json::json!({"key": key, "cid": null}),
                "failed" => serde_json::json!({"key": key, "error": "resolution failed"}),
                "malformed" => serde_json::json!({"key": key, "cid": 42}),
                _ => serde_json::json!({"key": "another/tree", "cid": null}),
            })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = reqwest::Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let publisher = ReleasePublisher::FipsDaemon {
        client: reqwest::Client::builder().no_proxy().build()?,
        base,
        keys: NostrKeys::generate(),
        relays: Vec::new(),
    };
    assert!(publisher.resolve("test/empty", false).await.is_err());
    assert_eq!(publisher.resolve("test/empty", true).await?, (None, None));
    for tree in ["failed", "malformed", "mismatched"] {
        assert!(publisher
            .resolve(&format!("test/{tree}"), true)
            .await
            .is_err());
    }
    server.abort();
    let _ = server.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_daemon_handoff_reaches_late_fips_consumer_without_relays() -> Result<()> {
    release_daemon_handoff(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_daemon_restart_replays_head_after_hot_cache_eviction() -> Result<()> {
    release_daemon_handoff(true).await
}

async fn release_daemon_handoff(restart: bool) -> Result<()> {
    let legacy_relay = restart.then(common::test_relay::TestRelay::new);
    let temp = tempfile::tempdir()?;
    let store = Arc::new(HashtreeStore::new(temp.path().join("db"))?);
    let tree = HashTree::new(HashTreeConfig::new(store.store_arc()).public());
    let old_release = tree.put_directory(Vec::new()).await?;
    let (asset, size) = tree.put_file(b"new release asset").await?;
    let new_release = tree
        .put_directory(vec![DirEntry::from_cid("release.bin", &asset)
            .with_size(size)
            .with_link_type(LinkType::File)])
        .await?;
    let old_root =
        super::super::publish_release_root(&tree, None, "v1", &old_release, false, None).await?;
    let keys = NostrKeys::generate();
    let key = format!("{}/releases/test", keys.public_key().to_bech32()?);
    let prior_timestamp = Timestamp::from_secs(Timestamp::now().as_secs() + 1);
    let prior_event = NostrRootResolver::root_event_builder("releases/test", &old_root, None)
        .custom_created_at(prior_timestamp)
        .sign_with_keys(&keys)?;

    let mut config = Config::default();
    config.nostr.event_transport = NostrEventTransport::FipsLocalOnly;
    config.nostr.relays = legacy_relay
        .as_ref()
        .map(|relay| vec![relay.url()])
        .unwrap_or_default();
    config.server.fips_relays = Some(Vec::new());
    config.server.fips_websocket_seed_urls = Some(Vec::new());
    config.server.fips_udp_bind_addr = Some("127.0.0.1:0".into());
    config.server.enable_fips_webrtc = false;
    config.server.enable_fips_lan_discovery = false;
    config.server.fips_request_timeout_ms = 300;
    let rendezvous = std::net::UdpSocket::bind("127.0.0.1:0")?;
    config.server.fips_local_rendezvous_addr = Some(rendezvous.local_addr()?.to_string());
    drop(rendezvous);
    let daemon_keys = NostrKeys::generate();
    let mut daemon = start_daemon_fips_transport(&config, &daemon_keys, store.clone(), Vec::new())
        .await?
        .context("daemon FIPS")?;
    let cache = hashtree_cli::fips_transport::open_daemon_nostr_cache(&store)?;
    let provider = start_daemon_nostr_provider(&config, Some(&daemon), None, Some(cache))
        .await?
        .context("daemon provider")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    config.server.bind_address = listener.local_addr()?.to_string();
    let base = daemon_url(&config.server.bind_address)?;
    let server = HashtreeServer::new(store.clone(), config.server.bind_address.clone())
        .with_nostr_provider(provider.clone())
        .with_nostr_event_transport(config.nostr.event_transport);
    let mut server_task = tokio::spawn(server.run_with_listener(listener));
    let http = reqwest::Client::new();
    // A migration explicitly hands the existing signed release root to the daemon.
    http.post(base.join("api/nostr/events")?)
        .json(&prior_event)
        .send()
        .await?
        .error_for_status()?;
    let mismatch = http
        .post(base.join("api/nostr/events?transport=relay")?)
        .json(&prior_event)
        .send()
        .await?;
    assert_eq!(mismatch.status(), reqwest::StatusCode::CONFLICT);

    let publisher = ReleasePublisher::connect(&config, keys.clone()).await?;
    if !restart {
        assert!(publisher
            .resolve(
                &format!("{}/unobserved", keys.public_key().to_bech32()?),
                false
            )
            .await
            .is_err());
        let unobserved = format!("{}/unobserved", keys.public_key().to_bech32()?);
        assert!(publisher.resolve(&unobserved, true).await.is_err());
    }
    let (current_root, created_at) = publisher.resolve(&key, false).await?;
    assert_eq!(current_root, Some(old_root));
    assert_eq!(created_at, Some(prior_timestamp));
    let new_root =
        super::super::publish_release_root(&tree, current_root, "v2", &new_release, false, None)
            .await?;
    publisher.publish(&key, &new_root, created_at).await?;
    drop(publisher);
    let daemon_client = daemon
        .pubsub_client
        .as_ref()
        .context("daemon pubsub client")?
        .clone();
    let cached = daemon_client
        .query(
            vec![NostrRootResolver::filter_for_key(&key)?],
            QueryOptions { limit: Some(8) },
        )
        .await?;
    assert!(cached.events.iter().any(|entry| {
        NostrRootResolver::root_from_event(&key, entry.event.as_event()).ok().flatten() == Some(new_root.clone())
    }), "the daemon's actual FIPS replay cache must retain the newly published signed root ({} matching events)", cached.events.len());

    if let Some(relay) = &legacy_relay {
        let expected = cached
            .events
            .iter()
            .find(|entry| {
                NostrRootResolver::root_from_event(&key, entry.event.as_event())
                    .ok()
                    .flatten()
                    == Some(new_root.clone())
            })
            .context("newly published FIPS head")?
            .event
            .as_event();
        let client = nostr_sdk::Client::default();
        client.add_relay(relay.url()).await?;
        client.connect().await;
        let events = client
            .fetch_events(
                NostrRootResolver::filter_for_key(&key)?,
                Duration::from_secs(2),
            )
            .await;
        client.shutdown().await;
        let events = events?;
        assert!(
            events.iter().any(|event| event == expected),
            "legacy relay and FIPS must receive the same signed head"
        );
    }

    let mut restarted_provider = None;
    if restart {
        for index in 0..12 {
            let event =
                NostrRootResolver::root_event_builder(&format!("other/{index}"), &new_root, None)
                    .sign_with_keys(&keys)?;
            http.post(base.join("api/nostr/events")?)
                .json(&event)
                .send()
                .await?
                .error_for_status()?;
        }
        server_task.abort();
        let _ = (&mut server_task).await;
        provider.shutdown().await;
        daemon.shutdown().await;
        drop(daemon_client);
        drop(daemon);
        daemon = start_daemon_fips_transport(&config, &daemon_keys, store.clone(), Vec::new())
            .await?
            .context("restarted FIPS daemon")?;
        let cache = hashtree_cli::fips_transport::open_daemon_nostr_cache(&store)?;
        restarted_provider =
            start_daemon_nostr_provider(&config, Some(&daemon), None, Some(cache)).await?;
    }
    let daemon_client = daemon
        .pubsub_client
        .as_ref()
        .context("daemon pubsub client")?;

    // Start the consumer after the publishing command has exited: the daemon
    // must still serve the signed event through the real FIPS WANT exchange.
    let mut options = FipsEndpointOptions::new(NostrKeys::generate().secret_key().to_bech32()?);
    options.enable_webrtc = false;
    options.enable_lan_discovery = false;
    options.share_local_candidates = false;
    options.udp_bind_addr = Some("127.0.0.1:0".into());
    let consumer_endpoint = bind_fips_endpoint(options).await?;
    // The production wrapper's configured-only discovery policy accepts UDP
    // handshakes only from configured peers; authorize both ends of this fixture.
    set_fips_peer_configs(
        daemon.endpoint.as_ref(),
        vec![FipsPeerConfig {
            npub: consumer_endpoint.local_peer_id.clone(),
            udp_addresses: vec![consumer_endpoint
                .native_endpoint
                .bound_udp_listen_addrs()
                .await?[0]
                .to_string()],
        }],
    )
    .await?;
    set_fips_peer_configs(
        consumer_endpoint.native_endpoint.as_ref(),
        vec![FipsPeerConfig {
            npub: daemon.endpoint_npub.clone(),
            udp_addresses: vec![daemon.endpoint.bound_udp_listen_addrs().await?[0].to_string()],
        }],
    )
    .await?;
    let consumer = Arc::new(
        FipsPubsubClient::start(
            consumer_endpoint.native_endpoint.clone(),
            Default::default(),
        )
        .await?,
    );
    // Separate endpoint/service startup from the updater's observation window.
    let ready = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let daemon_connected = daemon
                .endpoint
                .peers()
                .await?
                .iter()
                .any(|peer| peer.connected);
            let consumer_connected = consumer_endpoint
                .native_endpoint
                .peers()
                .await?
                .iter()
                .any(|peer| peer.connected);
            if daemon_connected
                && consumer_connected
                && daemon_client.connected_peer_count()? > 0
                && consumer.connected_peer_count()? > 0
            {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    if ready.is_err() {
        let daemon_links = daemon
            .endpoint
            .peers()
            .await?
            .into_iter()
            .map(|peer| {
                (
                    peer.connected,
                    peer.transport_type,
                    peer.packets_sent,
                    peer.packets_recv,
                )
            })
            .collect::<Vec<_>>();
        let consumer_links = consumer_endpoint
            .native_endpoint
            .peers()
            .await?
            .into_iter()
            .map(|peer| {
                (
                    peer.connected,
                    peer.transport_type,
                    peer.packets_sent,
                    peer.packets_recv,
                )
            })
            .collect::<Vec<_>>();
        bail!("FIPS release test startup failed: daemon links {daemon_links:?}, consumer links {consumer_links:?}; pubsub service peers daemon={}, consumer={}; reputation errors={}", daemon_client.connected_peer_count()?, consumer.connected_peer_count()?, daemon_client.reputation_error_count());
    }
    ready.expect("checked timeout")?;
    let resolver = PubsubRootResolver::new(
        Arc::new(consumer.fresh_subscriber()),
        Duration::from_secs(8),
    );
    assert_eq!(resolver.resolve(&key).await?, Some(new_root.clone()));
    let observed = resolver
        .latest_event(&key)
        .await?
        .context("signed release event")?;
    assert!(observed.created_at > prior_timestamp);
    assert_eq!(
        NostrRootResolver::root_from_event(&key, &observed)?,
        Some(new_root.clone())
    );
    assert_eq!(
        tree.resolve_path(&new_root, "v1").await?.unwrap(),
        old_release
    );
    assert_eq!(
        tree.resolve_path(&new_root, "v2").await?.unwrap(),
        new_release
    );
    assert_eq!(
        tree.resolve_path(&new_root, "latest").await?.unwrap(),
        new_release
    );

    drop(resolver);
    consumer.shutdown_shared().await;
    consumer_endpoint.native_endpoint.shutdown().await?;
    server_task.abort();
    if !restart {
        let _ = server_task.await;
    }
    provider.shutdown().await;
    if let Some(provider) = restarted_provider {
        provider.shutdown().await;
    }
    daemon.shutdown().await;
    Ok(())
}
