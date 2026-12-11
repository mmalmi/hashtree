use super::*;
use hashtree_core::{nhash_encode_full, NHashData};
use hashtree_fs::FsBlobStore;
use hashtree_nostr::{NostrEventStore, VerifiedEvent};
use std::sync::Arc;

#[tokio::test]
async fn standalone_root_lookup_checks_ninth_cached_index_and_allows_a_new_name() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("git-root-events");
    let store = Arc::new(FsBlobStore::new(cache.join("blobs")).unwrap());
    let events = NostrEventStore::new(store);
    let owner = Keys::generate();
    let root_hash = "42".repeat(32);
    let key = [0x73; 32];
    let encrypted = nip44::encrypt(
        owner.secret_key(),
        &owner.public_key(),
        hex::encode(key),
        nip44::Version::V2,
    )
    .unwrap();
    let root_event = EventBuilder::new(Kind::Custom(KIND_HASHTREE_ROOT), &root_hash)
        .tags([
            Tag::identifier("private-repo"),
            Tag::parse(["l", "hashtree"]).unwrap(),
            Tag::parse(["selfEncryptedKey", &encrypted]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    let index_root = events
        .build(
            None,
            vec![VerifiedEvent::try_from(root_event)
                .unwrap()
                .to_stored_event()
                .into_stored()],
        )
        .await
        .unwrap()
        .unwrap();
    // Only the last publisher in lookup order knows the private repository.
    let mut publishers: Vec<_> = (0..9).map(|_| Keys::generate()).collect();
    publishers.sort_by_key(|keys| keys.public_key().to_hex());
    let mut announcements = Vec::new();
    for (i, publisher) in publishers.iter().enumerate() {
        let root = if i == 8 {
            index_root.clone()
        } else {
            let decoy = EventBuilder::text_note(format!("unrelated {i}"))
                .sign_with_keys(&owner)
                .unwrap();
            events
                .build(
                    None,
                    vec![VerifiedEvent::try_from(decoy)
                        .unwrap()
                        .to_stored_event()
                        .into_stored()],
                )
                .await
                .unwrap()
                .unwrap()
        };
        let mut tags = vec![
            Tag::identifier("nostr-event-index"),
            Tag::parse(["l", "hashtree"]).unwrap(),
            Tag::parse(["hash", &hex::encode(root.hash)]).unwrap(),
        ];
        if let Some(key) = root.key {
            tags.push(Tag::parse(["key", &hex::encode(key)]).unwrap());
        }
        let event = EventBuilder::new(Kind::Custom(KIND_HASHTREE_ROOT), "")
            .tags(tags)
            .sign_with_keys(publisher)
            .unwrap();
        announcements.push(
            VerifiedEvent::try_from(event)
                .unwrap()
                .to_stored_event()
                .into_stored(),
        );
    }
    let head = events.build(None, announcements).await.unwrap().unwrap();
    std::fs::write(
        cache.join("head.nhash"),
        nhash_encode_full(&NHashData {
            hash: head.hash,
            decrypt_key: head.key,
        })
        .unwrap(),
    )
    .unwrap();
    let mut config = Config::default();
    config.storage.data_dir = directory.path().to_string_lossy().into_owned();
    config.nostr.relays.clear();
    config.blossom.read_servers.clear();
    config.blossom.servers.clear();
    config.blossom.write_servers.clear();
    let mut client = NostrClient::new_with_local_daemon_only(
        &owner.public_key().to_hex(),
        Some(owner.secret_key().to_secret_hex()),
        None,
        true,
        &config,
        false,
    )
    .unwrap();
    client.local_daemon_url = None;
    let resolved = tokio::time::timeout(
        Duration::from_secs(2),
        client.resolve_root_async_with_timeout("private-repo", 3, false),
    )
    .await
    .expect("offline lookup does not wait for relays")
    .expect("root exists in native index");
    assert_eq!(resolved.root_hash.as_deref(), Some(root_hash.as_str()));
    assert_eq!(resolved.encryption_key, Some(key.into()));
    let missing = client
        .resolve_root_async_with_timeout("new-repository", 3, false)
        .await
        .unwrap_err();
    assert!(
        missing.downcast_ref::<RootNotObserved>().is_some(),
        "{missing:#}"
    );
}

#[tokio::test]
async fn unavailable_cached_index_is_an_incomplete_lookup_not_an_empty_repository() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("git-root-events");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(
        cache.join("head.nhash"),
        nhash_encode_full(&NHashData {
            hash: [0x61; 32],
            decrypt_key: None,
        })
        .unwrap(),
    )
    .unwrap();
    let mut config = Config::default();
    config.storage.data_dir = directory.path().to_string_lossy().into_owned();
    config.blossom.servers.clear();
    config.blossom.read_servers.clear();
    config.blossom.write_servers.clear();
    let lookup = root_lookup::RootLookup::new(&config, None, false);
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        lookup.query(
            build_repo_event_filter(Keys::generate().public_key(), "missing"),
            &[],
            Duration::from_millis(50),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("Repository root observation incomplete"));
    assert!(error.downcast_ref::<RootObservationIncomplete>().is_some());
    assert!(error.downcast_ref::<RootNotObserved>().is_none());
}

async fn spawn_event_relay(events: Vec<Event>) -> (String, tokio::task::JoinHandle<()>) {
    use futures::{SinkExt, StreamExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("ws://127.0.0.1:{}", addr.port());
    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let events = events.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    let tokio_tungstenite::tungstenite::Message::Text(text) = msg else {
                        continue;
                    };
                    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    if parsed.get(0).and_then(|v| v.as_str()) == Some("REQ") {
                        if let Some(sub_id) = parsed.get(1).and_then(|v| v.as_str()) {
                            let filters: Vec<Filter> = parsed
                                .as_array()
                                .into_iter()
                                .flatten()
                                .skip(2)
                                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                                .collect();
                            for event in &events {
                                if filters.is_empty()
                                    || filters
                                        .iter()
                                        .any(|f| f.match_event(event, Default::default()))
                                {
                                    let frame = serde_json::json!(["EVENT", sub_id, event]);
                                    let _ = ws
                                        .send(tokio_tungstenite::tungstenite::Message::Text(
                                            frame.to_string().into(),
                                        ))
                                        .await;
                                }
                            }
                            let eose = serde_json::json!(["EOSE", sub_id]);
                            let _ = ws
                                .send(tokio_tungstenite::tungstenite::Message::Text(
                                    eose.to_string().into(),
                                ))
                                .await;
                        }
                    }
                }
            });
        }
    });
    (url, handle)
}

fn build_index_announcement(publisher: &Keys, missing_hash: [u8; 32]) -> Event {
    EventBuilder::new(Kind::Custom(KIND_HASHTREE_ROOT), "")
        .tags([
            Tag::identifier("nostr-event-index"),
            Tag::parse(["l", "hashtree"]).unwrap(),
            Tag::parse(["hash", &hex::encode(missing_hash)]).unwrap(),
        ])
        .sign_with_keys(publisher)
        .unwrap()
}

#[tokio::test]
async fn unreadable_third_party_index_does_not_block_new_repo_when_relay_succeeded() {
    let directory = tempfile::tempdir().unwrap();
    let repo_owner = Keys::generate();
    let third_party = Keys::generate();
    let bad_index_event = build_index_announcement(&third_party, [0x99; 32]);
    let (relay_url, handle) = spawn_event_relay(vec![bad_index_event]).await;

    let mut config = Config::default();
    config.storage.data_dir = directory.path().to_string_lossy().into_owned();
    config.blossom.servers.clear();
    config.blossom.read_servers.clear();
    config.blossom.write_servers.clear();
    let lookup = root_lookup::RootLookup::new(&config, None, false);

    let events = tokio::time::timeout(
        Duration::from_secs(5),
        lookup.query(
            build_repo_event_filter(repo_owner.public_key(), "brand-new-repo"),
            &[relay_url],
            Duration::from_millis(250),
        ),
    )
    .await
    .unwrap()
    .expect("unreadable third-party index must not fail new-repo lookup when relays succeeded");
    assert!(events.is_empty());
    handle.abort();
}

#[tokio::test]
async fn unreadable_author_index_still_marks_lookup_incomplete() {
    let directory = tempfile::tempdir().unwrap();
    let repo_owner = Keys::generate();
    let bad_author_index = build_index_announcement(&repo_owner, [0x88; 32]);
    let (relay_url, handle) = spawn_event_relay(vec![bad_author_index]).await;

    let mut config = Config::default();
    config.storage.data_dir = directory.path().to_string_lossy().into_owned();
    config.blossom.servers.clear();
    config.blossom.read_servers.clear();
    config.blossom.write_servers.clear();
    let lookup = root_lookup::RootLookup::new(&config, None, false);

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        lookup.query(
            build_repo_event_filter(repo_owner.public_key(), "existing-or-new"),
            &[relay_url],
            Duration::from_millis(250),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        error.downcast_ref::<RootObservationIncomplete>().is_some(),
        "expected RootObservationIncomplete for author's own unreadable index, got: {error:#}"
    );
    handle.abort();
}

#[tokio::test]
async fn unreadable_third_party_index_marks_lookup_incomplete_without_live_relays() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("git-root-events");
    let store = Arc::new(FsBlobStore::new(cache.join("blobs")).unwrap());
    let events = NostrEventStore::new(store);
    let repo_owner = Keys::generate();
    let third_party = Keys::generate();
    let bad_index_event = build_index_announcement(&third_party, [0x77; 32]);
    let head = events
        .build(
            None,
            vec![VerifiedEvent::try_from(bad_index_event)
                .unwrap()
                .to_stored_event()
                .into_stored()],
        )
        .await
        .unwrap()
        .unwrap();
    std::fs::write(
        cache.join("head.nhash"),
        nhash_encode_full(&NHashData {
            hash: head.hash,
            decrypt_key: head.key,
        })
        .unwrap(),
    )
    .unwrap();

    let mut config = Config::default();
    config.storage.data_dir = directory.path().to_string_lossy().into_owned();
    config.blossom.servers.clear();
    config.blossom.read_servers.clear();
    config.blossom.write_servers.clear();
    let lookup = root_lookup::RootLookup::new(&config, None, false);

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        lookup.query(
            build_repo_event_filter(repo_owner.public_key(), "brand-new-repo"),
            &[],
            Duration::from_millis(100),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        error.downcast_ref::<RootObservationIncomplete>().is_some(),
        "expected RootObservationIncomplete when no live relays observed, got: {error:#}"
    );
}

#[tokio::test]
async fn shared_unreadable_cid_between_third_party_and_author_still_marks_incomplete() {
    let directory = tempfile::tempdir().unwrap();
    let mut keys = [Keys::generate(), Keys::generate()];
    keys.sort_by_key(|k| k.public_key().to_hex());
    // Ensure third_party sorts before repo_owner so deduplication sees third_party first.
    let [third_party, repo_owner] = keys;
    let shared_missing_hash = [0xaa; 32];
    let (relay_url, handle) = spawn_event_relay(vec![
        build_index_announcement(&third_party, shared_missing_hash),
        build_index_announcement(&repo_owner, shared_missing_hash),
    ])
    .await;

    let mut config = Config::default();
    config.storage.data_dir = directory.path().to_string_lossy().into_owned();
    config.blossom.servers.clear();
    config.blossom.read_servers.clear();
    config.blossom.write_servers.clear();
    let lookup = root_lookup::RootLookup::new(&config, None, false);

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        lookup.query(
            build_repo_event_filter(repo_owner.public_key(), "brand-new-repo"),
            &[relay_url],
            Duration::from_millis(250),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        error.downcast_ref::<RootObservationIncomplete>().is_some(),
        "shared unreadable CID announced by author must still fail lookup: {error:#}"
    );
    handle.abort();
}

#[tokio::test]
async fn resolve_root_discovers_author_bud03_read_servers_and_respects_opt_out() {
    let directory = tempfile::tempdir().unwrap();
    let author = Keys::generate();
    let root_hash = "11".repeat(32);

    let root_event = EventBuilder::new(Kind::Custom(KIND_HASHTREE_ROOT), &root_hash)
        .tags([
            Tag::identifier("bitcoin"),
            Tag::custom(TagKind::Custom("l".into()), ["hashtree"]),
            Tag::custom(TagKind::Custom("hash".into()), [&root_hash]),
        ])
        .sign_with_keys(&author)
        .unwrap();
    let blossom_event = EventBuilder::new(
        Kind::Custom(hashtree_resolver::nostr::BLOSSOM_SERVER_LIST_KIND),
        "",
    )
    .tags([
        Tag::custom(
            TagKind::Custom("server".into()),
            ["https://img.sprovoost.nl/"],
        ),
        Tag::custom(TagKind::Custom("server".into()), ["http://127.0.0.1:8080/"]),
    ])
    .sign_with_keys(&author)
    .unwrap();

    let (relay_url, handle) = spawn_event_relay(vec![root_event, blossom_event]).await;

    let mut config = Config::default();
    config.storage.data_dir = directory.path().to_string_lossy().into_owned();
    config.nostr.relays = vec![relay_url.clone()];
    config.blossom.read_servers = vec!["https://cdn.iris.to".to_string()];
    config.blossom.write_servers = vec!["https://upload.iris.to".to_string()];
    config.server.bind_address = "127.0.0.1:1".to_string();

    let client = NostrClient::new(
        &author.public_key().to_hex(),
        None,
        None,
        false,
        &config,
    )
    .unwrap();
    let resolved = client
        .resolve_root_async_with_timeout("bitcoin", 1, false)
        .await
        .unwrap();
    assert_eq!(resolved.root_hash.as_deref(), Some(root_hash.as_str()));
    assert_eq!(resolved.author_blossom_servers, vec!["https://img.sprovoost.nl"]);
    assert_eq!(client.blossom.write_servers(), &["https://upload.iris.to"]);

    let mut disabled_config = config.clone();
    disabled_config.blossom.discover_author_servers = false;
    let disabled_client = NostrClient::new(
        &author.public_key().to_hex(),
        None,
        None,
        false,
        &disabled_config,
    )
    .unwrap();
    let resolved_disabled = disabled_client
        .resolve_root_async_with_timeout("bitcoin", 1, false)
        .await
        .unwrap();
    assert_eq!(
        resolved_disabled.root_hash.as_deref(),
        Some(root_hash.as_str())
    );
    assert!(resolved_disabled.author_blossom_servers.is_empty());

    handle.abort();
}
