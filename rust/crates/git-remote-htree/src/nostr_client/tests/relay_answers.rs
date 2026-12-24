//! What counts as an answer when a relay refuses, stays silent, lies or hangs up.

use super::*;
use futures::{SinkExt, StreamExt};
use std::time::Instant;
use tokio_tungstenite::{accept_async, tungstenite::Message as WsMessage};

const SHORT: Duration = Duration::from_millis(700);

/// A relay that sends the replies `answer` gives to each message and hangs up on `None`.
async fn fake_relay<F>(answer: F) -> String
where
    F: Fn(ClientMessage<'static>) -> Option<Vec<RelayMessage<'static>>> + Clone + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let answer = answer.clone();
            tokio::spawn(async move {
                let mut ws = accept_async(stream).await.unwrap();
                while let Some(Ok(message)) = ws.next().await {
                    let WsMessage::Text(text) = message else {
                        continue;
                    };
                    let Some(replies) = answer(ClientMessage::from_json(text.as_str()).unwrap())
                    else {
                        break;
                    };
                    for reply in replies {
                        ws.send(WsMessage::Text(reply.as_json().into()))
                            .await
                            .unwrap();
                    }
                }
            });
        }
    });
    url
}

/// A relay that sends `events` whatever was asked. Unless it `finishes`, it only says that
/// some other query is done.
async fn stored(events: Vec<Event>, finishes: bool) -> String {
    fake_relay(move |message| {
        let ClientMessage::Req {
            subscription_id, ..
        } = message
        else {
            return Some(Vec::new());
        };
        let id = subscription_id.into_owned();
        let mut replies: Vec<_> = events
            .iter()
            .map(|event| RelayMessage::event(id.clone(), event.clone()))
            .collect();
        replies.push(RelayMessage::eose(match finishes {
            true => id,
            false => SubscriptionId::new("other"),
        }));
        Some(replies)
    })
    .await
}

/// A relay that answers a published event with `OK <accepted>`.
async fn acknowledges(accepted: bool) -> String {
    fake_relay(move |message| match message {
        ClientMessage::Event(event) => {
            Some(vec![RelayMessage::ok(event.id, accepted, "blocked: test")])
        }
        _ => Some(Vec::new()),
    })
    .await
}

async fn dead_relay() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    format!("ws://{}", listener.local_addr().unwrap())
}

fn signed(keys: &Keys, kind: u16, tags: &[&[&str]]) -> Event {
    EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags.iter().map(|tag| Tag::parse(tag.to_vec()).unwrap()))
        .sign_with_keys(keys)
        .unwrap()
}

/// `event`, claimed by somebody who did not sign it.
fn forged(event: &Event, claimed: &Keys) -> Event {
    let mut event = event.clone();
    event.pubkey = claimed.public_key();
    event
}

fn reader(owner: &Keys, relays: Vec<String>) -> NostrClient {
    let owner = owner.public_key().to_hex();
    let mut client = NostrClient::new(&owner, None, None, false, &test_config()).unwrap();
    client.relays = relays;
    client
}

#[tokio::test]
async fn publishing_counts_only_relays_that_accept_the_event() {
    let event = signed(&Keys::generate(), KIND_STATUS_OPEN, &[]);
    let accepts = acknowledges(true).await;
    let other = signed(&Keys::generate(), KIND_STATUS_OPEN, &[]).id;
    let accepts_another = fake_relay(move |_| Some(vec![RelayMessage::ok(other, true, "")])).await;
    let silent = fake_relay(|_| Some(Vec::new())).await;
    let relays = [accepts_another, accepts.clone(), silent];
    assert_eq!(
        nip34::publish_event_to_relays(&relays, &event)
            .await
            .unwrap(),
        [accepts]
    );

    let failing = [
        acknowledges(false).await,
        fake_relay(|_| None).await,
        dead_relay().await,
        "not a relay".to_string(),
    ];
    let start = Instant::now();
    assert!(nip34::publish_event_to_relays(&failing, &event)
        .await
        .is_err());
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "a refusal or lost connection must not wait for the timeout"
    );
}

#[tokio::test]
async fn a_query_tells_finished_relays_from_failed_ones() {
    let author = Keys::generate();
    let event = signed(&author, KIND_ISSUE, &[]);
    let partial = signed(&author, KIND_ISSUE, &[&["subject", "partial"]]);
    let stranger = signed(&Keys::generate(), KIND_ISSUE, &[]);
    let lies = vec![forged(&stranger, &author), stranger];

    let full = stored(vec![event.clone()], true).await;
    let empty = stored(Vec::new(), true).await;
    let liar = stored(lies, true).await;
    let silent = stored(Vec::new(), false).await;
    let sent = partial.clone();
    let closes = fake_relay(move |message| match message {
        ClientMessage::Req {
            subscription_id, ..
        } => {
            let id = subscription_id.into_owned();
            Some(vec![
                RelayMessage::event(id.clone(), sent.clone()),
                RelayMessage::closed(id, "error: test"),
            ])
        }
        _ => Some(Vec::new()),
    })
    .await;
    let hangs_up = fake_relay(|_| None).await;
    let dead = dead_relay().await;
    let invalid = "not a relay".to_string();

    let relays = [
        &full, &empty, &liar, &silent, &closes, &hangs_up, &dead, &invalid,
    ]
    .map(Clone::clone);
    let filter = Filter::new()
        .kind(Kind::Custom(KIND_ISSUE))
        .author(author.public_key());
    let report = nip34::query_relays_with_status(&relays, vec![filter.clone()], SHORT).await;
    assert_eq!(report.completed_relays, [full, empty, liar]);
    assert_eq!(
        report.failed_relays,
        [silent, closes, hangs_up.clone(), dead.clone(), invalid]
    );
    let mut found: Vec<_> = report.events.iter().map(|event| event.id).collect();
    found.sort();
    let mut expected = vec![event.id, partial.id];
    expected.sort();
    assert_eq!(found, expected, "forged and unrequested events are dropped");

    let start = Instant::now();
    nip34::query_relays_with_status(&[hangs_up, dead], vec![filter], Duration::from_secs(9)).await;
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "a lost connection must not wait for the timeout"
    );
}

#[tokio::test]
async fn listing_repos_needs_one_finished_relay_and_ignores_strangers() {
    let owner = Keys::generate();
    let tags: &[&[&str]] = &[&["d", "mine"], &["l", LABEL_HASHTREE], &["l", LABEL_GIT]];
    let mine = signed(&owner, KIND_HASHTREE_ROOT, tags);
    let stranger = signed(
        &Keys::generate(),
        KIND_HASHTREE_ROOT,
        &[&["d", "theirs"], &["l", LABEL_HASHTREE], &["l", LABEL_GIT]],
    );
    let silent = stored(Vec::new(), false).await;
    let hangs_up = fake_relay(|_| None).await;
    let good = stored(vec![stranger, mine], true).await;
    let empty = stored(Vec::new(), true).await;

    let unanswered = reader(&owner, vec![silent.clone(), hangs_up]);
    assert!(unanswered.list_repos_async().await.is_err());
    let answered = reader(&owner, vec![silent, good]);
    assert_eq!(answered.list_repos_async().await.unwrap(), ["mine"]);
    let none = reader(&owner, vec![empty]);
    assert!(none.list_repos_async().await.unwrap().is_empty());
}

#[tokio::test]
async fn pull_requests_are_not_open_until_a_relay_finished_the_status_query() {
    let owner = Keys::generate();
    let address = format!("{KIND_REPO_ANNOUNCEMENT}:{}:repo", owner.public_key());
    let pr = signed(&Keys::generate(), KIND_PULL_REQUEST, &[&["a", &address]]);
    let merged = signed(&owner, KIND_STATUS_APPLIED, &[&["e", &pr.id.to_hex()]]);
    let relay = |status: Option<Event>| {
        let pr = pr.clone();
        fake_relay(move |message| {
            let ClientMessage::Req {
                subscription_id,
                filters,
            } = message
            else {
                return Some(Vec::new());
            };
            let id = subscription_id.into_owned();
            let event = if filters[0].match_event(&pr, Default::default()) {
                pr.clone()
            } else if let Some(status) = &status {
                status.clone()
            } else {
                return Some(Vec::new());
            };
            Some(vec![
                RelayMessage::event(id.clone(), event),
                RelayMessage::eose(id),
            ])
        })
    };

    let no_status = reader(&owner, vec![relay(None).await]);
    assert!(no_status
        .fetch_prs_async("repo", PullRequestStateFilter::All)
        .await
        .is_err());
    let silent = reader(&owner, vec![stored(Vec::new(), false).await]);
    assert!(silent
        .fetch_prs_async("repo", PullRequestStateFilter::All)
        .await
        .is_err());

    let known = reader(&owner, vec![relay(Some(merged)).await]);
    let prs = known
        .fetch_prs_async("repo", PullRequestStateFilter::All)
        .await
        .unwrap();
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0].state, PullRequestState::Applied);
}

#[tokio::test]
async fn a_fork_source_commit_comes_only_from_the_repo_owner() {
    let owner = Keys::generate();
    let euc = |keys: &Keys, commit: &str| {
        let tags: &[&[&str]] = &[&["d", "repo"], &["r", commit, "euc"]];
        signed(keys, KIND_REPO_ANNOUNCEMENT, tags)
    };
    let (ours, theirs) = ("a".repeat(40), "b".repeat(40));
    let stranger = euc(&Keys::generate(), &theirs);
    let lies = vec![forged(&stranger, &owner), stranger];
    let owner_hex = owner.public_key().to_hex();

    let lied_to = reader(&owner, vec![stored(lies.clone(), true).await]);
    assert_eq!(
        lied_to
            .fetch_repo_announcement_euc_async(&owner_hex, "repo")
            .await
            .unwrap(),
        None
    );
    let answers = [lies, vec![euc(&owner, &ours)]].concat();
    let informed = reader(&owner, vec![stored(answers, true).await]);
    assert_eq!(
        informed
            .fetch_repo_announcement_euc_async(&owner_hex, "repo")
            .await
            .unwrap(),
        Some(ours)
    );
}
