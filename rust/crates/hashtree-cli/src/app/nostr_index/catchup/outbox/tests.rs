use std::collections::{BTreeMap, HashMap};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use hashtree_nostr::catchup::{CatchupPolicy, CatchupSourceMode};
use hashtree_nostr::stored_event_from_nostr_sdk_event;
use negentropy::{Id as NegId, Negentropy, NegentropyStorageVector};
use nostr::{Event, EventBuilder, Keys, Kind, Timestamp};
use nostr_pubsub::AuthorRelayPlan;
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

use super::{OutboxConfig, OutboxSession};

#[derive(Clone, Copy)]
enum MockNegMode {
    Supported,
    NegErr,
    Silent,
}

struct MockRelayStats {
    neg_opens: AtomicUsize,
    reqs: AtomicUsize,
    id_reqs: AtomicUsize,
    events_sent: AtomicUsize,
}

struct MockRelay {
    url: String,
    stats: Arc<MockRelayStats>,
    _task: tokio::task::JoinHandle<()>,
}

impl MockRelay {
    async fn start(events: Vec<Event>, neg_mode: MockNegMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stats = Arc::new(MockRelayStats {
            neg_opens: AtomicUsize::new(0),
            reqs: AtomicUsize::new(0),
            id_reqs: AtomicUsize::new(0),
            events_sent: AtomicUsize::new(0),
        });
        let stats_clone = stats.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let events = events.clone();
                let stats = stats_clone.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = accept_async(stream).await else {
                        return;
                    };
                    let mut neg_sessions: HashMap<String, Negentropy<NegentropyStorageVector>> =
                        HashMap::new();
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(text) = msg else {
                            continue;
                        };
                        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                            continue;
                        };
                        let Some(parts) = val.as_array() else {
                            continue;
                        };
                        match parts.first().and_then(|v| v.as_str()) {
                            Some("NEG-OPEN") if parts.len() >= 4 => {
                                stats.neg_opens.fetch_add(1, Ordering::SeqCst);
                                let sub = parts[1].as_str().unwrap_or_default().to_owned();
                                match neg_mode {
                                    MockNegMode::NegErr => {
                                        let _ = ws
                                            .send(Message::Text(
                                                serde_json::json!([
                                                    "NEG-ERR",
                                                    sub,
                                                    "unsupported: negentropy disabled"
                                                ])
                                                .to_string(),
                                            ))
                                            .await;
                                    }
                                    MockNegMode::Silent => {}
                                    MockNegMode::Supported => {
                                        let filter = &parts[2];
                                        let initial_hex = parts[3].as_str().unwrap_or_default();
                                        let mut storage = NegentropyStorageVector::new();
                                        for ev in filter_events(&events, filter) {
                                            storage
                                                .insert(
                                                    ev.created_at.as_secs(),
                                                    NegId::from_byte_array(ev.id.to_bytes()),
                                                )
                                                .unwrap();
                                        }
                                        storage.seal().unwrap();
                                        let mut neg = Negentropy::owned(storage, 65_536).unwrap();
                                        let reply = neg
                                            .reconcile(&hex::decode(initial_hex).unwrap())
                                            .unwrap();
                                        let _ = ws
                                            .send(Message::Text(
                                                serde_json::json!([
                                                    "NEG-MSG",
                                                    sub,
                                                    hex::encode(reply)
                                                ])
                                                .to_string(),
                                            ))
                                            .await;
                                        neg_sessions.insert(sub, neg);
                                    }
                                }
                            }
                            Some("NEG-MSG") if parts.len() >= 3 => {
                                let sub = parts[1].as_str().unwrap_or_default().to_owned();
                                let msg_hex = parts[2].as_str().unwrap_or_default();
                                if let Some(neg) = neg_sessions.get_mut(&sub) {
                                    let reply =
                                        neg.reconcile(&hex::decode(msg_hex).unwrap()).unwrap();
                                    let _ = ws
                                        .send(Message::Text(
                                            serde_json::json!(["NEG-MSG", sub, hex::encode(reply)])
                                                .to_string(),
                                        ))
                                        .await;
                                }
                            }
                            Some("NEG-CLOSE") if parts.len() >= 2 => {
                                if let Some(sub) = parts[1].as_str() {
                                    neg_sessions.remove(sub);
                                }
                            }
                            Some("REQ") if parts.len() >= 3 => {
                                let sub = parts[1].as_str().unwrap_or_default();
                                let filter = &parts[2];
                                if filter.get("ids").is_some() {
                                    stats.id_reqs.fetch_add(1, Ordering::SeqCst);
                                } else {
                                    stats.reqs.fetch_add(1, Ordering::SeqCst);
                                }
                                for ev in filter_events(&events, filter) {
                                    stats.events_sent.fetch_add(1, Ordering::SeqCst);
                                    let _ = ws
                                        .send(Message::Text(
                                            serde_json::json!(["EVENT", sub, ev]).to_string(),
                                        ))
                                        .await;
                                }
                                let _ = ws
                                    .send(Message::Text(
                                        serde_json::json!(["EOSE", sub]).to_string(),
                                    ))
                                    .await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });
        Self {
            url: format!("ws://{addr}"),
            stats,
            _task: task,
        }
    }
}

fn filter_events<'a>(events: &'a [Event], filter: &serde_json::Value) -> Vec<&'a Event> {
    let ids: Option<Vec<&str>> = filter
        .get("ids")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect());
    let authors: Option<Vec<&str>> = filter
        .get("authors")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect());
    let kinds: Option<Vec<u16>> = filter.get("kinds").and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_u64().and_then(|k| u16::try_from(k).ok()))
            .collect()
    });
    let since = filter.get("since").and_then(|v| v.as_u64());
    let until = filter.get("until").and_then(|v| v.as_u64());
    events
        .iter()
        .filter(|ev| {
            if ids
                .as_ref()
                .is_some_and(|list| !list.contains(&ev.id.to_hex().as_str()))
            {
                return false;
            }
            if authors
                .as_ref()
                .is_some_and(|list| !list.contains(&ev.pubkey.to_hex().as_str()))
            {
                return false;
            }
            if kinds
                .as_ref()
                .is_some_and(|list| !list.contains(&ev.kind.as_u16()))
            {
                return false;
            }
            if since.is_some_and(|s| ev.created_at.as_secs() < s) {
                return false;
            }
            if until.is_some_and(|u| ev.created_at.as_secs() > u) {
                return false;
            }
            true
        })
        .collect()
}

fn test_policy() -> CatchupPolicy {
    CatchupPolicy {
        base_root: "nhash1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq".into(),
        authors_sha256: "0".repeat(64),
        author_count: 2,
        initial_since: 1000,
        overlap_secs: 60,
        relays: vec!["wss://core.example.com".into()],
        source_mode: CatchupSourceMode::BestEffort,
        kinds: vec![1, 5],
        page_size: 100,
        max_pages_per_author: 10,
        max_events_per_author: 100,
        max_bytes_per_author: 1024 * 1024,
        fetch_timeout_secs: 5,
        index_commit_batch_size: 64,
    }
}

fn test_config() -> OutboxConfig {
    OutboxConfig {
        relays_per_author: 2,
        max_total_relays: 8,
        discovery_timeout: Duration::from_secs(2),
        connect_timeout: Duration::from_secs(2),
        query_timeout: Duration::from_secs(2),
        neg_first_reply_timeout: Duration::from_millis(250),
        author_timeout: Duration::from_secs(3),
        allow_private_for_test: true,
    }
}

fn sign_note(keys: &Keys, content: &str, created_at: u64) -> Event {
    EventBuilder::new(Kind::TextNote, content)
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(keys)
        .unwrap()
}

fn plan_for(pairs: &[(nostr::PublicKey, Vec<String>)]) -> AuthorRelayPlan {
    let mut plan = AuthorRelayPlan::default();
    let mut by_relay: BTreeMap<String, Vec<nostr::PublicKey>> = BTreeMap::new();
    for (pk, relays) in pairs {
        plan.by_author.insert(*pk, relays.clone());
        for relay in relays {
            if !plan.relays.contains(relay) {
                plan.relays.push(relay.clone());
            }
            by_relay.entry(relay.clone()).or_default().push(*pk);
        }
    }
    plan.by_relay = by_relay;
    plan
}

#[tokio::test]
async fn negentropy_skips_downloads_when_already_synced_and_fetches_only_delta() {
    let author = Keys::generate();
    let ev1 = sign_note(&author, "note-1", 1010);
    let ev2 = sign_note(&author, "note-2", 1020);
    let ev3 = sign_note(&author, "note-3-only-on-outbox", 1030);

    // Case 1: outbox relay has exact same events we already hold -> 0 REQs, 0 events sent!
    let synced_relay =
        MockRelay::start(vec![ev1.clone(), ev2.clone()], MockNegMode::Supported).await;
    let session = OutboxSession::from_plan(
        plan_for(&[(author.public_key(), vec![synced_relay.url.clone()])]),
        test_config(),
    );
    let policy = test_policy();
    let mut known = vec![
        stored_event_from_nostr_sdk_event(&ev1),
        stored_event_from_nostr_sdk_event(&ev2),
    ];
    let added = session
        .supplement_author(
            &author.public_key().to_hex(),
            &policy,
            1000,
            1100,
            &mut known,
        )
        .await;
    assert_eq!(added, 0);
    assert_eq!(synced_relay.stats.neg_opens.load(Ordering::SeqCst), 1);
    assert_eq!(synced_relay.stats.reqs.load(Ordering::SeqCst), 0);
    assert_eq!(synced_relay.stats.id_reqs.load(Ordering::SeqCst), 0);
    assert_eq!(synced_relay.stats.events_sent.load(Ordering::SeqCst), 0);

    // Case 2: outbox relay has 2 existing + 1 missing -> fetches ONLY the 1 missing ID!
    let delta_relay = MockRelay::start(
        vec![ev1.clone(), ev2.clone(), ev3.clone()],
        MockNegMode::Supported,
    )
    .await;
    let session2 = OutboxSession::from_plan(
        plan_for(&[(author.public_key(), vec![delta_relay.url.clone()])]),
        test_config(),
    );
    let added = session2
        .supplement_author(
            &author.public_key().to_hex(),
            &policy,
            1000,
            1100,
            &mut known,
        )
        .await;
    assert_eq!(added, 1);
    assert_eq!(known.len(), 3);
    assert!(known.iter().any(|ev| ev.id == ev3.id.to_hex()));
    assert_eq!(delta_relay.stats.neg_opens.load(Ordering::SeqCst), 1);
    assert_eq!(delta_relay.stats.reqs.load(Ordering::SeqCst), 0);
    assert_eq!(delta_relay.stats.id_reqs.load(Ordering::SeqCst), 1);
    assert_eq!(delta_relay.stats.events_sent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn empty_known_set_skips_negentropy_and_uses_plain_one_rtt_req() {
    let author = Keys::generate();
    let ev1 = sign_note(&author, "missed-by-core", 1015);
    let relay = MockRelay::start(vec![ev1.clone()], MockNegMode::Supported).await;
    let session = OutboxSession::from_plan(
        plan_for(&[(author.public_key(), vec![relay.url.clone()])]),
        test_config(),
    );
    let policy = test_policy();
    let mut known = Vec::new();
    let added = session
        .supplement_author(
            &author.public_key().to_hex(),
            &policy,
            1000,
            1100,
            &mut known,
        )
        .await;
    assert_eq!(added, 1);
    assert_eq!(known[0].id, ev1.id.to_hex());
    assert_eq!(relay.stats.neg_opens.load(Ordering::SeqCst), 0);
    assert_eq!(relay.stats.reqs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unsupported_and_silent_negentropy_relays_cache_fallback_to_req() {
    let a1 = Keys::generate();
    let a2 = Keys::generate();
    let a1_core = sign_note(&a1, "a1-core", 1010);
    let a1_extra = sign_note(&a1, "a1-extra", 1020);
    let a2_core = sign_note(&a2, "a2-core", 1030);
    let a2_extra = sign_note(&a2, "a2-extra", 1040);

    for mode in [MockNegMode::NegErr, MockNegMode::Silent] {
        let relay = MockRelay::start(
            vec![
                a1_core.clone(),
                a1_extra.clone(),
                a2_core.clone(),
                a2_extra.clone(),
            ],
            mode,
        )
        .await;
        let session = OutboxSession::from_plan(
            plan_for(&[
                (a1.public_key(), vec![relay.url.clone()]),
                (a2.public_key(), vec![relay.url.clone()]),
            ]),
            test_config(),
        );
        let policy = test_policy();

        let mut known1 = vec![stored_event_from_nostr_sdk_event(&a1_core)];
        let added1 = session
            .supplement_author(&a1.public_key().to_hex(), &policy, 1000, 1100, &mut known1)
            .await;
        assert_eq!(added1, 1);
        assert!(known1.iter().any(|ev| ev.id == a1_extra.id.to_hex()));

        // Second author must NOT probe NEG-OPEN again on this relay!
        let mut known2 = vec![stored_event_from_nostr_sdk_event(&a2_core)];
        let added2 = session
            .supplement_author(&a2.public_key().to_hex(), &policy, 1000, 1100, &mut known2)
            .await;
        assert_eq!(added2, 1);
        assert!(known2.iter().any(|ev| ev.id == a2_extra.id.to_hex()));

        assert_eq!(relay.stats.neg_opens.load(Ordering::SeqCst), 1);
        assert_eq!(relay.stats.reqs.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn ssrf_guard_rejects_private_relays_when_enforced_and_quarantines() {
    let author = Keys::generate();
    let ev = sign_note(&author, "local-secret", 1010);
    let relay = MockRelay::start(vec![ev], MockNegMode::Supported).await;
    let mut strict_cfg = test_config();
    strict_cfg.allow_private_for_test = false;
    let session = OutboxSession::from_plan(
        plan_for(&[(author.public_key(), vec![relay.url.clone()])]),
        strict_cfg,
    );
    let policy = test_policy();
    let mut known = Vec::new();
    let added = session
        .supplement_author(
            &author.public_key().to_hex(),
            &policy,
            1000,
            1100,
            &mut known,
        )
        .await;
    assert_eq!(added, 0);
    assert_eq!(relay.stats.reqs.load(Ordering::SeqCst), 0);
    assert!(session.is_quarantined(&relay.url));
}

#[tokio::test]
async fn discovers_relay_lists_from_core_relays_and_quarantines_dead_write_relay() {
    let author = Keys::generate();
    let nip65 = EventBuilder::new(Kind::Custom(nostr_pubsub::RELAY_LIST_KIND), "")
        .tags(vec![nostr::Tag::parse([
            "r",
            "wss://outbox.example.com",
            "write",
        ])
        .unwrap()])
        .custom_created_at(Timestamp::from(1500))
        .sign_with_keys(&author)
        .unwrap();
    let core_relay = MockRelay::start(vec![nip65.clone()], MockNegMode::NegErr).await;

    let fetched = super::transport::fetch_relay_lists_from_core_relays(
        &[core_relay.url.clone()],
        &[author.public_key().to_hex()],
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].id, nip65.id);

    // Dead write relay (unbound closed port) gets quarantined on first attempt.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_url = format!("ws://{}", dead_listener.local_addr().unwrap());
    drop(dead_listener);

    let session = OutboxSession::from_plan(
        plan_for(&[(author.public_key(), vec![dead_url.clone()])]),
        test_config(),
    );
    let policy = test_policy();
    let mut known = Vec::new();
    let added = session
        .supplement_author(
            &author.public_key().to_hex(),
            &policy,
            1000,
            1100,
            &mut known,
        )
        .await;
    assert_eq!(added, 0);
    assert!(session.is_quarantined(&dead_url));
}
