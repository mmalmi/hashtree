use std::fs;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use hashtree_cli::server::HashtreeServer;
use hashtree_cli::storage::HashtreeStore;
use hashtree_core::{nhash_decode, nhash_encode, nhash_encode_full, NHashData};
use hashtree_index::routed::{plan_publication, LeveledRunState};
use hashtree_nostr::search::open_routed_catalog;
use hashtree_nostr::{NostrEventStore, StoredNostrEvent};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp, ToBech32};
use nostr_pubsub::{
    EventBus, EventSource, Filter, PublishReport, PubsubProvider, PubsubProviderMode, QueryOptions,
    QueryReport, VerifiedEvent,
};
use serde_json::json;
use tempfile::TempDir;

use super::{run_post_search_sync, PostSearchSyncArgs};

struct RecordingProvider {
    published: Mutex<Vec<VerifiedEvent>>,
}

impl RecordingProvider {
    fn new() -> Self {
        Self {
            published: Mutex::new(Vec::new()),
        }
    }

    fn count(&self) -> usize {
        self.published.lock().unwrap().len()
    }
}

#[async_trait]
impl EventBus for RecordingProvider {
    async fn publish(
        &self,
        event: VerifiedEvent,
        _source: EventSource,
    ) -> nostr_pubsub::Result<PublishReport> {
        self.published.lock().unwrap().push(event);
        Ok(PublishReport {
            accepted: true,
            priority: 0,
            reason: None,
        })
    }

    async fn query(
        &self,
        _filters: Vec<Filter>,
        _options: QueryOptions,
    ) -> nostr_pubsub::Result<QueryReport> {
        Ok(QueryReport { events: Vec::new() })
    }
}

impl PubsubProvider for RecordingProvider {
    fn mode(&self) -> PubsubProviderMode {
        PubsubProviderMode::LocalOnly
    }
}

fn sign_stored(
    keys: &Keys,
    kind: u16,
    created_at: u64,
    content: &str,
    tags: Vec<Tag>,
) -> StoredNostrEvent {
    let ev = EventBuilder::new(Kind::from(kind), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(keys)
        .unwrap();
    StoredNostrEvent {
        id: ev.id.to_hex(),
        pubkey: ev.pubkey.to_hex(),
        created_at: ev.created_at.as_secs(),
        kind: u32::from(ev.kind.as_u16()),
        tags: ev.tags.iter().map(|t| t.as_slice().to_vec()).collect(),
        content: ev.content,
        sig: ev.sig.to_string(),
    }
}

#[test]
fn leveled_runs_deserializes_live_ts_state() {
    let sample = r#"{
        "format": "iris-social/post-search-v5-leveled-runs@1",
        "batchSize": 2500,
        "nextBatch": 3,
        "runs": [
            {
                "id": "run:1:0:2",
                "level": 1,
                "oldestBatch": 0,
                "newestBatchExclusive": 2,
                "root": "nhash1qqsfkgyh8am777cxxjldnqln0sqpugvnjy22vp6vc90lxn6y4t03e9cyqv7hy",
                "documentCount": 5000,
                "compactedFromRoots": [
                    "nhash1qqsw85m2datepuvj68a6jzj7h7uas9syp842s35h5tpe6ycyj0j72zs8lztf8",
                    "nhash1qqsyns3qrjmw8h3drpx7tn4tjk34c4pprgsp5ajanscjyvxupk4amfs3g8j7w"
                ]
            },
            {
                "id": "run:0:2:3",
                "level": 0,
                "oldestBatch": 2,
                "newestBatchExclusive": 3,
                "root": "nhash1qqstzfgswfhhdf6vteaxk80lc868l89dzdedq3dk2lwdcq7h25sf0es90w5jf",
                "documentCount": 2500,
                "compactedFromRoots": null
            }
        ],
        "tasks": []
    }"#;
    let state: LeveledRunState = serde_json::from_str(sample).expect("deserialize live TS state");
    assert_eq!(state.batch_size, 2500);
    assert_eq!(state.next_batch, 3);
    assert_eq!(state.runs.len(), 2);
    assert!(state.runs[0].compacted_from_roots.is_some());
    assert!(state.runs[1].compacted_from_roots.is_none());
    let plan = plan_publication(&state);
    assert!(plan.publishable);
    assert!(plan.runnable_tasks.is_empty());
}

#[tokio::test]
async fn end_to_end_sync_publishes_pins_and_resumes_cleanly() -> Result<()> {
    let temp = TempDir::new()?;
    let daemon_dir = temp.path().join("daemon-db");
    let store = Arc::new(HashtreeStore::new(&daemon_dir)?);
    let provider = Arc::new(RecordingProvider::new());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = HashtreeServer::new(Arc::clone(&store), "127.0.0.1:0".to_owned())
        .with_auth("test-user".to_owned(), "test-password".to_owned())
        .with_nostr_provider(provider.clone());
    let server_handle = tokio::spawn(async move { server.run_with_listener(listener).await });

    let alice = Keys::generate();
    let bob = Keys::generate();
    let publisher = Keys::generate();

    let deleted_note = sign_stored(
        &alice,
        1,
        1_790_000_050,
        "this note will be deleted by kind 5 event",
        vec![],
    );
    let deletion_event = sign_stored(
        &alice,
        5,
        1_790_000_090,
        "deleting old note",
        vec![Tag::parse(["e", &deleted_note.id])?],
    );
    let initial_events = vec![
        sign_stored(
            &alice,
            1,
            1_790_000_010,
            "Bitcoin lightning channels and decentralized storage on #hashtree",
            vec![Tag::parse(["t", "hashtree"])?],
        ),
        sign_stored(
            &alice,
            1,
            1_790_000_020,
            "Rust BM25 full-text search engine running natively at warp speed",
            vec![],
        ),
        sign_stored(
            &bob,
            1,
            1_790_000_030,
            "Nostr content addressed catalogs make browser search instant",
            vec![],
        ),
        sign_stored(
            &bob,
            1,
            1_790_000_040,
            "Leveled binary carry compaction keeps run count tiny",
            vec![],
        ),
        sign_stored(
            &alice,
            30023,
            1_790_000_060,
            "Deep dive article on content-addressed inverted indexes over Nostr archives",
            vec![
                Tag::parse(["d", "search-architecture"])?,
                Tag::parse(["title", "Content-Addressed Search Architecture"])?,
            ],
        ),
        // Protocol noise kind 7 -> must be excluded
        sign_stored(&bob, 7, 1_790_000_070, "+", vec![]),
        deleted_note,
        deletion_event,
    ];

    let nostr_store = NostrEventStore::new(store.store_arc());
    let root1 = nostr_store
        .build(None, initial_events)
        .await?
        .expect("archive root 1");
    let root1_nhash = match root1.key {
        Some(key) => nhash_encode_full(&NHashData {
            hash: root1.hash,
            decrypt_key: Some(key),
        })?,
        None => nhash_encode(&root1.hash)?,
    };

    let work_dir = temp.path().join("work");
    let auth_file = temp.path().join("auth.cookie");
    fs::write(&auth_file, "test-user:test-password\n")?;
    let key_file = temp.path().join("keys");
    fs::write(
        &key_file,
        format!("{}\n", publisher.secret_key().to_bech32()?),
    )?;
    let checkpoint_file = temp.path().join("current.json");
    fs::write(
        &checkpoint_file,
        serde_json::to_vec(&json!({ "candidate": { "state": { "root": root1_nhash } } }))?,
    )?;
    let profiles_file = temp.path().join("profiles.json");
    fs::write(
        &profiles_file,
        serde_json::to_vec(&json!([
            [alice.public_key().to_hex(), "alice", "Alice Example", ""],
            [bob.public_key().to_hex(), "bob", "Bob Builder", ""],
        ]))?,
    )?;
    let graph_file = temp.path().join("forward-authors.tsv");
    fs::write(
        &graph_file,
        format!(
            "{}\t0\n{}\t1\n",
            alice.public_key().to_hex(),
            bob.public_key().to_hex()
        ),
    )?;

    let args = PostSearchSyncArgs {
        work_dir: work_dir.clone(),
        daemon_url: format!("http://127.0.0.1:{port}"),
        daemon_auth_file: auth_file,
        checkpoint_file: checkpoint_file.clone(),
        identity_key_file: Some(key_file),
        tree_name: "nostr-post-search".to_owned(),
        profiles_file: Some(profiles_file),
        graph_authors_file: Some(graph_file),
        relays: Some(String::new()),
        batch_size: 2,
        max_backfill: 100,
        max_runtime_secs: 60,
        read_concurrency: 8,
        upload_concurrency: 1,
        publish_every_docs: 10,
        publish_interval_secs: 1800,
        idle_sleep_secs: 1,
        continuous: false,
        skip_publish: false,
    };

    // Run 1: initial sync, compaction, batched upload, pin-tree, and daemon publish.
    run_post_search_sync(args.clone()).await?;

    let status1: serde_json::Value =
        serde_json::from_slice(&fs::read(work_dir.join("status.json"))?)?;
    assert_eq!(status1["engine"], "rust-native");
    assert_eq!(status1["totalDocuments"], 5);
    assert_eq!(status1["newDocuments"], 5);
    assert_eq!(status1["activeRuns"], 2); // 5 docs / batch_size 2 = 3 batches -> L1(0..2) + L0(2..3)
    assert_eq!(status1["kinds"], json!([1, 30023]));
    assert_eq!(status1["pin"]["alreadyPinned"], false);
    assert!(status1["eventId"].as_str().is_some());
    assert_eq!(provider.count(), 1);

    let handoff: serde_json::Value =
        serde_json::from_slice(&fs::read(work_dir.join("handoff.json"))?)?;
    assert_eq!(
        handoff["format"],
        "iris-social/post-search-pointer-handoff@1"
    );
    assert_eq!(handoff["signedEvent"]["kind"], 30064);

    // Verify uploaded & pinned catalog directly from the daemon's HashtreeStore.
    let cat1_root = nhash_decode(status1["catalogRoot"].as_str().unwrap())?.hash;
    let opened1 = open_routed_catalog(store.store_arc().as_ref(), &cat1_root).await?;
    assert_eq!(opened1.runs.len(), 2);
    let total_opened_docs: u64 = opened1.runs.iter().map(|r| r.document_count).sum();
    assert_eq!(total_opened_docs, 5);

    // Run 2: same snapshot -> zero new docs, zero duplicate publishes.
    run_post_search_sync(args.clone()).await?;
    assert_eq!(provider.count(), 1);

    // Run 3: add 1 new note -> incremental append + compaction from 2 runs -> 1 level-2 run!
    let extra = sign_stored(
        &bob,
        1,
        1_790_000_200,
        "Incremental sixth note triggers level-2 carry compaction cleanly",
        vec![],
    );
    let root2 = nostr_store
        .build(Some(&root1), vec![extra])
        .await?
        .expect("archive root 2");
    let root2_nhash = match root2.key {
        Some(key) => nhash_encode_full(&NHashData {
            hash: root2.hash,
            decrypt_key: Some(key),
        })?,
        None => nhash_encode(&root2.hash)?,
    };
    fs::write(
        &checkpoint_file,
        serde_json::to_vec(&json!({ "candidate": { "state": { "root": root2_nhash } } }))?,
    )?;

    run_post_search_sync(args).await?;
    assert_eq!(provider.count(), 2);

    let status3: serde_json::Value =
        serde_json::from_slice(&fs::read(work_dir.join("status.json"))?)?;
    assert_eq!(status3["totalDocuments"], 6);
    assert_eq!(status3["newDocuments"], 1);
    assert_eq!(status3["activeRuns"], 1); // 4 batches -> compacted to single L2 run!
    let cat3_root = nhash_decode(status3["catalogRoot"].as_str().unwrap())?.hash;
    let opened3 = open_routed_catalog(store.store_arc().as_ref(), &cat3_root).await?;
    assert_eq!(opened3.runs.len(), 1);
    assert_eq!(opened3.runs[0].document_count, 6);

    // Run 4: prune bob out of the catalog using --keep-authors-file (alice only),
    // verifying dry-run leaves state untouched and real prune updates runs, SQLite,
    // daemon pin, and Nostr pointer cleanly without recrawling.
    let keep_file = temp.path().join("keep-alice-only.tsv");
    fs::write(&keep_file, format!("{}\t0\n", alice.public_key().to_hex()))?;
    let prune_args = super::PostSearchPruneArgs {
        work_dir: work_dir.clone(),
        daemon_url: format!("http://127.0.0.1:{port}"),
        daemon_auth_file: temp.path().join("auth.cookie"),
        checkpoint_file: checkpoint_file.clone(),
        identity_key_file: Some(temp.path().join("keys")),
        tree_name: "nostr-post-search".to_owned(),
        exclude_authors_file: None,
        keep_authors_file: Some(keep_file.clone()),
        relays: Some(String::new()),
        skip_publish: false,
        dry_run: true,
    };
    super::run_post_search_prune(prune_args.clone()).await?;
    assert_eq!(provider.count(), 2);

    let mut live_prune_args = prune_args;
    live_prune_args.dry_run = false;
    super::run_post_search_prune(live_prune_args.clone()).await?;
    assert_eq!(provider.count(), 3);

    let status4: serde_json::Value =
        serde_json::from_slice(&fs::read(work_dir.join("status.json"))?)?;
    assert_eq!(status4["totalDocuments"], 3);
    assert_eq!(status4["activeRuns"], 1);
    let cat4_root = nhash_decode(status4["catalogRoot"].as_str().unwrap())?.hash;
    let opened4 = open_routed_catalog(store.store_arc().as_ref(), &cat4_root).await?;
    assert_eq!(opened4.runs.len(), 1);
    assert_eq!(opened4.runs[0].document_count, 3);

    // SQLite author_counts cleared for bob while alice remains intact.
    let db_after = super::state_db::StateDb::open(&work_dir.join("state.sqlite"))?;
    assert_eq!(db_after.author_counts(&bob.public_key().to_hex())?, (0, 0));
    assert!(db_after.author_counts(&alice.public_key().to_hex())?.0 == 3);
    drop(db_after);

    // Repeating prune with the same keep file is a clean no-op (no duplicate publish).
    super::run_post_search_prune(live_prune_args).await?;
    assert_eq!(provider.count(), 3);

    // Run 5: verify forward `by-time` pass enforces `--graph-authors-file` strictly:
    // a new event from bob (excluded from keep-alice-only.tsv) must not be admitted.
    let e7 = sign_stored(
        &bob,
        1,
        1_790_000_300,
        "bob post after exclusion should not enter search",
        vec![],
    );
    let root3 = nostr_store
        .build(Some(&root2), vec![e7])
        .await?
        .expect("archive root 3");
    let root3_nhash = match root3.key {
        Some(key) => nhash_encode_full(&NHashData {
            hash: root3.hash,
            decrypt_key: Some(key),
        })?,
        None => nhash_encode(&root3.hash)?,
    };
    fs::write(
        &checkpoint_file,
        serde_json::to_vec(&json!({ "candidate": { "state": { "root": root3_nhash } } }))?,
    )?;
    let restricted_args = PostSearchSyncArgs {
        work_dir: work_dir.clone(),
        daemon_url: format!("http://127.0.0.1:{port}"),
        daemon_auth_file: temp.path().join("auth.cookie"),
        checkpoint_file: checkpoint_file.clone(),
        identity_key_file: Some(temp.path().join("keys")),
        tree_name: "nostr-post-search".to_owned(),
        profiles_file: Some(temp.path().join("profiles.json")),
        graph_authors_file: Some(keep_file.clone()),
        relays: Some(String::new()),
        batch_size: 2,
        max_backfill: 100,
        max_runtime_secs: 60,
        read_concurrency: 8,
        upload_concurrency: 1,
        publish_every_docs: 10,
        publish_interval_secs: 1800,
        idle_sleep_secs: 1,
        continuous: false,
        skip_publish: false,
    };
    run_post_search_sync(restricted_args).await?;
    assert_eq!(provider.count(), 3);
    let db_after_r5 = super::state_db::StateDb::open(&work_dir.join("state.sqlite"))?;
    assert_eq!(
        db_after_r5.author_counts(&bob.public_key().to_hex())?,
        (0, 0)
    );
    drop(db_after_r5);

    server_handle.abort();
    Ok(())
}

#[tokio::test]
#[ignore = "benchmark for post_search_sync ShardedFsStore and StateDb"]
async fn bench_post_search_sync_store_and_db() -> Result<()> {
    use super::state_db::{ShardedFsStore, StateDb};
    use hashtree_core::{sha256, Store};

    let tmp = TempDir::new()?;
    let fs_store = ShardedFsStore::new(tmp.path().join("blocks"))?;
    let mut db = StateDb::open(&tmp.path().join("state.sqlite"))?;

    let n = 1024usize;
    let items: Vec<([u8; 32], Vec<u8>)> = (0..n)
        .map(|i| {
            let mut data = vec![(i & 0xff) as u8; 4 * 1024];
            data[..8].copy_from_slice(&(i as u64).to_le_bytes());
            (sha256(&data), data)
        })
        .collect();
    let hashes: Vec<[u8; 32]> = items.iter().map(|(h, _)| *h).collect();

    let t0 = std::time::Instant::now();
    let inserted = fs_store.put_many(items).await?;
    let put_many_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(inserted, n);

    let t1 = std::time::Instant::now();
    let got = fs_store.get_many(&hashes).await?;
    let get_many_ms = t1.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(got.iter().filter(|v| v.is_some()).count(), n);

    db.mark_uploaded(&hashes[..n / 2])?;
    let t2 = std::time::Instant::now();
    for _ in 0..10 {
        let pending = db.filter_unuploaded(&hashes)?;
        assert_eq!(pending.len(), n / 2);
    }
    let filter_10x_ms = t2.elapsed().as_secs_f64() * 1000.0;

    let t3 = std::time::Instant::now();
    let pruned = fs_store.prune_unreachable(&hashes[..n / 2]);
    let prune_ms = t3.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(pruned, n / 2);

    println!(
        "BENCH_POST_SEARCH sharded_put_1024_ms={put_many_ms:.2} sharded_get_1024_ms={get_many_ms:.2} \
         filter_unuploaded_10x_ms={filter_10x_ms:.2} prune_512_ms={prune_ms:.2}"
    );
    Ok(())
}
