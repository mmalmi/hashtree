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

    let client =
        NostrClient::new(&author.public_key().to_hex(), None, None, false, &config).unwrap();
    let resolved = client
        .resolve_root_async_with_timeout("bitcoin", 1, false)
        .await
        .unwrap();
    assert_eq!(resolved.root_hash.as_deref(), Some(root_hash.as_str()));
    assert_eq!(
        resolved.author_blossom_servers,
        vec!["https://img.sprovoost.nl"]
    );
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

/// Must match the cache cap; eviction starts above it.
const ROOT_CACHE_CAP: u64 = 64 * 1024 * 1024;

fn cache_test_lookup(data_dir: &std::path::Path) -> root_lookup::RootLookup {
    cache_test_lookup_from(data_dir, "http://127.0.0.1:1")
}

fn cache_test_lookup_from(
    data_dir: &std::path::Path,
    read_server: &str,
) -> root_lookup::RootLookup {
    let mut config = Config::default();
    config.storage.data_dir = data_dir.to_string_lossy().into_owned();
    // An empty list selects the public defaults; these tests stay on loopback.
    config.blossom.servers.clear();
    config.blossom.read_servers = vec![read_server.into()];
    config.blossom.write_servers.clear();
    root_lookup::RootLookup::new(&config, None, false)
}

fn build_repo_root(owner: &Keys, repo: &str) -> Event {
    EventBuilder::new(Kind::Custom(KIND_HASHTREE_ROOT), "")
        .tags([
            Tag::identifier(repo),
            Tag::parse(["l", "hashtree"]).unwrap(),
            Tag::parse(["hash", &"42".repeat(32)]).unwrap(),
        ])
        .sign_with_keys(owner)
        .unwrap()
}

async fn build_event_index(store: Arc<FsBlobStore>, events: &[&Event]) -> hashtree_core::Cid {
    let stored = events.iter().map(|event| {
        VerifiedEvent::try_from((*event).clone())
            .unwrap()
            .to_stored_event()
            .into_stored()
    });
    NostrEventStore::new(store)
        .build(None, stored.collect::<Vec<_>>())
        .await
        .unwrap()
        .unwrap()
}

async fn seed_root_cache(cache: &std::path::Path, events: &[&Event]) {
    let store = Arc::new(FsBlobStore::new(cache.join("blobs")).unwrap());
    let head = build_event_index(store, events).await;
    std::fs::write(
        cache.join("head.nhash"),
        nhash_encode_full(&NHashData {
            hash: head.hash,
            decrypt_key: head.key,
        })
        .unwrap(),
    )
    .unwrap();
}

/// Drop one event's blocks, as eviction does. Blocks are content addressed, so
/// an index of only that event shares exactly those blocks with the cache.
async fn drop_event_blocks(cache: &std::path::Path, event: &Event) {
    let directory = tempfile::tempdir().unwrap();
    let alone = Arc::new(FsBlobStore::new(directory.path()).unwrap());
    build_event_index(alone.clone(), &[event]).await;
    let dropped = FsBlobStore::new(cache.join("blobs"))
        .unwrap()
        .delete_many_sync(&alone.list().unwrap())
        .unwrap();
    assert!(dropped > 0, "the cached event has blocks to drop");
}

fn cache_blob_path(cache: &std::path::Path, hash: &[u8; 32]) -> std::path::PathBuf {
    let hex = hex::encode(hash);
    cache
        .join("blobs")
        .join(&hex[..2])
        .join(&hex[2..4])
        .join(&hex[4..])
}

/// Put the cache over its cap with sparse blobs that are newer than its events.
fn overfill_root_cache(cache: &std::path::Path) -> [std::path::PathBuf; 2] {
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    for hash in FsBlobStore::new(cache.join("blobs"))
        .unwrap()
        .list()
        .unwrap()
    {
        std::fs::File::options()
            .write(true)
            .open(cache_blob_path(cache, &hash))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    [(0xf1, 1800), (0xf2, 900)].map(|(byte, age)| {
        let path = cache_blob_path(cache, &[byte; 32]);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(ROOT_CACHE_CAP / 2 + 1).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(age))
            .unwrap();
        path
    })
}

#[tokio::test]
async fn trimming_an_oversized_root_cache_keeps_the_current_head_readable() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("git-root-events");
    let owner = Keys::generate();
    let root = build_repo_root(&owner, "cached-repo");
    seed_root_cache(&cache, &[&root]).await;
    let [older, newer] = overfill_root_cache(&cache);
    let lookup = cache_test_lookup(directory.path());
    let filter = build_repo_event_filter(owner.public_key(), "cached-repo");

    // The first lookup trims the cache after reading it.
    for attempt in 0..2 {
        let events = lookup
            .query(filter.clone(), &[], Duration::from_secs(2))
            .await
            .unwrap_or_else(|error| panic!("offline lookup {attempt}: {error:#}"));
        assert_eq!(events, std::slice::from_ref(&root), "lookup {attempt}");
    }
    assert!(!older.exists(), "unreferenced blobs still go oldest first");
    assert!(
        newer.exists(),
        "trimming stops once the cache is small enough"
    );
}

#[tokio::test]
async fn unreadable_root_cache_is_a_miss_when_relays_were_observed() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("git-root-events");
    let owner = Keys::generate();
    let evicted = build_repo_root(&owner, "evicted-repo");
    seed_root_cache(&cache, &[&evicted]).await;
    drop_event_blocks(&cache, &evicted).await;
    let live = build_repo_root(&owner, "live-repo");
    let (relay_url, handle) = spawn_event_relay(vec![live.clone()]).await;
    let relays = [relay_url];
    let lookup = cache_test_lookup(directory.path());
    let window = Duration::from_millis(250);

    // The relay has nothing for this name, so only the damaged cache could object.
    let events = lookup
        .query(
            build_repo_event_filter(owner.public_key(), "evicted-repo"),
            &relays,
            window,
        )
        .await
        .expect("a damaged local cache must not block a repository lookup");
    assert!(events.is_empty());

    // The replacement cache retains relay results for offline lookups again.
    let filter = build_repo_event_filter(owner.public_key(), "live-repo");
    let events = lookup.query(filter.clone(), &relays, window).await.unwrap();
    assert_eq!(events, std::slice::from_ref(&live));
    handle.abort();
    let events = lookup
        .query(filter, &[], Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(events, [live]);
}

#[tokio::test]
async fn root_cache_that_can_be_read_but_not_extended_is_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("git-root-events");
    let owner = Keys::generate();
    let unrelated = build_repo_root(&Keys::generate(), "unrelated-repo");
    let readable = build_repo_root(&owner, "readable-repo");
    seed_root_cache(&cache, &[&unrelated, &readable]).await;
    drop_event_blocks(&cache, &unrelated).await;
    let lookup = cache_test_lookup(directory.path());
    let readable_filter = build_repo_event_filter(owner.public_key(), "readable-repo");
    let events = lookup
        .query(readable_filter, &[], Duration::from_secs(2))
        .await
        .expect("this lookup does not need the dropped event");
    assert_eq!(events, [readable]);

    let live = build_repo_root(&owner, "live-repo");
    let (relay_url, handle) = spawn_event_relay(vec![live.clone()]).await;
    let filter = build_repo_event_filter(owner.public_key(), "live-repo");
    let events = lookup
        .query(filter.clone(), &[relay_url], Duration::from_millis(250))
        .await
        .unwrap();
    assert_eq!(events, std::slice::from_ref(&live));
    handle.abort();
    let events = lookup
        .query(filter, &[], Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(events, [live], "relay results are retained again");
}

#[tokio::test]
async fn unreadable_root_cache_stays_incomplete_until_relays_are_observed() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("git-root-events");
    let owner = Keys::generate();
    let evicted = build_repo_root(&owner, "evicted-repo");
    seed_root_cache(&cache, &[&evicted]).await;
    drop_event_blocks(&cache, &evicted).await;
    let head = std::fs::read(cache.join("head.nhash")).unwrap();
    let lookup = cache_test_lookup(directory.path());
    let unreachable = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("ws://{}", listener.local_addr().unwrap())
    };

    // Repeat both cases: a failed lookup must not turn the next one into an
    // apparently empty repository.
    let unreachable = [unreachable];
    for relays in [&[], &unreachable[..], &[], &unreachable[..]] {
        let error = lookup
            .query(
                build_repo_event_filter(owner.public_key(), "evicted-repo"),
                relays,
                Duration::from_millis(250),
            )
            .await
            .expect_err("neither the cache nor a relay could be read");
        assert!(
            error.downcast_ref::<RootObservationIncomplete>().is_some(),
            "{relays:?}: {error:#}"
        );
        assert_eq!(std::fs::read(cache.join("head.nhash")).unwrap(), head);
    }
}

#[tokio::test]
async fn root_cache_with_no_blocks_left_is_not_an_empty_repository() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("git-root-events");
    let owner = Keys::generate();
    seed_root_cache(&cache, &[&build_repo_root(&owner, "evicted-repo")]).await;
    std::fs::remove_dir_all(cache.join("blobs")).unwrap();
    // This source answers "not found", so the query itself sees no events and no error.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await });

    let error = cache_test_lookup_from(directory.path(), &source)
        .query(
            build_repo_event_filter(owner.public_key(), "evicted-repo"),
            &[],
            Duration::from_secs(2),
        )
        .await
        .expect_err("the cache lost its events, so absence is unknown");
    assert!(
        error.downcast_ref::<RootObservationIncomplete>().is_some(),
        "{error:#}"
    );
    server.abort();
}
