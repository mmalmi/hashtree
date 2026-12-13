//! NIP-34 issue, pull request, comment, and status helpers.

use anyhow::{Context, Result};
use futures::{future::join_all, SinkExt, StreamExt};
use nostr_sdk::prelude::*;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio_tungstenite::{connect_async, tungstenite::Message as WsMessage};
use tracing::debug;

use super::repo_metadata::{latest_trusted_pr_status_kinds, pick_latest_event};
use super::{
    PullRequestListItem, PullRequestState, PullRequestStateFilter, KIND_PULL_REQUEST,
    KIND_REPO_ANNOUNCEMENT, KIND_STATUS_APPLIED, KIND_STATUS_CLOSED, KIND_STATUS_DRAFT,
    KIND_STATUS_OPEN,
};

pub const KIND_TEXT_NOTE: u16 = 1;
pub const KIND_COMMENT: u16 = 1111;
pub const KIND_ISSUE: u16 = 1621;

const DEFAULT_RELAY_QUERY_TIMEOUT: Duration = Duration::from_secs(4);
const DEFAULT_RELAY_PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);

/// Issue status derived from trusted NIP-34 status events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueState {
    Open,
    Resolved,
    Closed,
    Draft,
}

impl IssueState {
    pub fn as_str(self) -> &'static str {
        match self {
            IssueState::Open => "open",
            IssueState::Resolved => "resolved",
            IssueState::Closed => "closed",
            IssueState::Draft => "draft",
        }
    }

    pub fn from_status_kind(status_kind: u16) -> Option<Self> {
        match status_kind {
            KIND_STATUS_OPEN => Some(IssueState::Open),
            KIND_STATUS_APPLIED => Some(IssueState::Resolved),
            KIND_STATUS_CLOSED => Some(IssueState::Closed),
            KIND_STATUS_DRAFT => Some(IssueState::Draft),
            _ => None,
        }
    }

    pub fn from_latest_status_kind(status_kind: Option<u16>) -> Self {
        status_kind
            .and_then(Self::from_status_kind)
            .unwrap_or(IssueState::Open)
    }

    pub fn to_status_kind(self) -> u16 {
        match self {
            IssueState::Open => KIND_STATUS_OPEN,
            IssueState::Resolved => KIND_STATUS_APPLIED,
            IssueState::Closed => KIND_STATUS_CLOSED,
            IssueState::Draft => KIND_STATUS_DRAFT,
        }
    }
}

/// Filter used when listing issues.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IssueStateFilter {
    #[default]
    Open,
    Resolved,
    Closed,
    Draft,
    All,
}

impl IssueStateFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            IssueStateFilter::Open => "open",
            IssueStateFilter::Resolved => "resolved",
            IssueStateFilter::Closed => "closed",
            IssueStateFilter::Draft => "draft",
            IssueStateFilter::All => "all",
        }
    }

    pub fn includes(self, state: IssueState) -> bool {
        match self {
            IssueStateFilter::All => true,
            IssueStateFilter::Open => state == IssueState::Open,
            IssueStateFilter::Resolved => state == IssueState::Resolved,
            IssueStateFilter::Closed => state == IssueState::Closed,
            IssueStateFilter::Draft => state == IssueState::Draft,
        }
    }
}

/// Issue metadata returned by listing/filtering queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssueListItem {
    pub event_id: String,
    pub author_pubkey: String,
    pub state: IssueState,
    pub subject: Option<String>,
    pub content: String,
    pub labels: Vec<String>,
    pub repo_address: Option<String>,
    pub created_at: u64,
}

/// Comment attached to a NIP-34 issue or pull request (kind 1 or NIP-22 kind 1111).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadComment {
    pub event_id: String,
    pub author_pubkey: String,
    pub kind: u16,
    pub content: String,
    pub reply_to: String,
    pub created_at: u64,
}

/// Detailed view of a NIP-34 issue and its comments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssueDetail {
    #[serde(flatten)]
    pub issue: IssueListItem,
    pub comments: Vec<ThreadComment>,
}

/// Detailed view of a NIP-34 pull request and its comments.
#[derive(Debug, Clone, Serialize)]
pub struct PullRequestDetail {
    #[serde(flatten)]
    pub pr: PullRequestListItem,
    pub content: String,
    pub clone_url: Option<String>,
    pub labels: Vec<String>,
    pub repo_address: Option<String>,
    pub comments: Vec<ThreadComment>,
}

/// Parsed user-supplied event reference (nevent, note, full hex id, or hex prefix).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventTarget {
    Exact {
        event_id: String,
        relays: Vec<String>,
    },
    Prefix(String),
}

/// Parse an event target accepted by `htree issue` / `htree pr` commands.
pub fn parse_event_target(input: &str) -> Result<EventTarget> {
    let trimmed = input.trim();
    let trimmed = trimmed.strip_prefix("nostr:").unwrap_or(trimmed);
    let trimmed = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if trimmed.is_empty() {
        anyhow::bail!("Event ID cannot be empty");
    }

    if trimmed.starts_with("nevent1") {
        let decoded = Nip19Event::from_bech32(trimmed)
            .with_context(|| format!("Invalid nevent identifier '{}'", input))?;
        let relays = decoded.relays.into_iter().map(|r| r.to_string()).collect();
        return Ok(EventTarget::Exact {
            event_id: decoded.event_id.to_hex(),
            relays,
        });
    }

    if trimmed.starts_with("note1") {
        let decoded = EventId::from_bech32(trimmed)
            .with_context(|| format!("Invalid note identifier '{}'", input))?;
        return Ok(EventTarget::Exact {
            event_id: decoded.to_hex(),
            relays: Vec::new(),
        });
    }

    if trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let lower = trimmed.to_ascii_lowercase();
        if lower.len() == 64 {
            return Ok(EventTarget::Exact {
                event_id: lower,
                relays: Vec::new(),
            });
        }
        if lower.len() >= 4 && lower.len() < 64 {
            return Ok(EventTarget::Prefix(lower));
        }
    }

    anyhow::bail!(
        "Invalid event reference '{}'. Expected nevent1..., note1..., a 64-char hex event ID, or a hex prefix of at least 4 characters.",
        input
    )
}

/// Parse a NIP-34 repo address (`30617:<owner_pubkey>:<repo_name>`) into `(owner_pubkey, repo_name)`.
pub fn parse_repo_address(tag_value: &str) -> Option<(String, String)> {
    let mut parts = tag_value.splitn(3, ':');
    let kind = parts.next()?;
    let owner = parts.next()?;
    let repo_name = parts.next()?;
    if kind != KIND_REPO_ANNOUNCEMENT.to_string() {
        return None;
    }
    if owner.len() != 64 || !owner.bytes().all(|b| b.is_ascii_hexdigit()) || repo_name.is_empty() {
        return None;
    }
    Some((owner.to_ascii_lowercase(), repo_name.to_string()))
}

/// Extract `(full_address, owner_pubkey, repo_name)` from the first valid NIP-34 `a` tag.
pub fn extract_repo_address(event: &Event) -> Option<(String, String, String)> {
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() >= 2 && slice[0].as_str() == "a" {
            if let Some((owner, repo_name)) = parse_repo_address(&slice[1]) {
                return Some((slice[1].to_string(), owner, repo_name));
            }
        }
    }
    None
}

/// Resolve a unique hex prefix match among candidate event IDs.
pub fn resolve_prefix_id<'a>(
    candidates: impl IntoIterator<Item = &'a str>,
    prefix: &str,
    kind_label: &str,
) -> Result<String> {
    let lower_prefix = prefix.to_ascii_lowercase();
    let matches: Vec<&str> = candidates
        .into_iter()
        .filter(|id| id.to_ascii_lowercase().starts_with(&lower_prefix))
        .collect();
    match matches.len() {
        0 => anyhow::bail!("No {} found matching prefix '{}'", kind_label, prefix),
        1 => Ok(matches[0].to_string()),
        _ => {
            let preview: Vec<String> = matches
                .iter()
                .take(5)
                .map(|id| id.get(..12).unwrap_or(id).to_string())
                .collect();
            anyhow::bail!(
                "Prefix '{}' is ambiguous; matches multiple {}s: {}",
                prefix,
                kind_label,
                preview.join(", ")
            )
        }
    }
}

/// Determine the latest trusted NIP-34 status kind for each issue event.
///
/// Both the issue author and the repository owner (explicitly supplied or extracted
/// from the issue's `a` tag) are trusted to update an issue's status.
pub fn latest_trusted_issue_status_kinds(
    issue_events: &[Event],
    status_events: &[Event],
    repo_owner_pubkey: Option<&str>,
) -> HashMap<String, u16> {
    let issue_trust: HashMap<String, (String, Option<String>)> = issue_events
        .iter()
        .map(|event| {
            let owner = repo_owner_pubkey
                .map(|s| s.to_ascii_lowercase())
                .or_else(|| extract_repo_address(event).map(|(_, owner, _)| owner));
            (event.id.to_hex(), (event.pubkey.to_hex(), owner))
        })
        .collect();

    let mut trusted_statuses: HashMap<String, Vec<&Event>> = HashMap::new();
    for status in status_events {
        if IssueState::from_status_kind(status.kind.as_u16()).is_none() {
            continue;
        }
        let signer_pubkey = status.pubkey.to_hex();
        for tag in status.tags.iter() {
            let slice = tag.as_slice();
            if slice.len() < 2 || slice[0].as_str() != "e" {
                continue;
            }
            let target_id = slice[1].to_ascii_lowercase();
            let Some((issue_author, owner)) = issue_trust.get(&target_id) else {
                continue;
            };
            let trusted =
                signer_pubkey == *issue_author || owner.as_deref() == Some(signer_pubkey.as_str());
            if trusted {
                trusted_statuses.entry(target_id).or_default().push(status);
            }
        }
    }

    let mut latest = HashMap::new();
    for (issue_id, events) in trusted_statuses {
        if let Some(event) = pick_latest_event(events.iter().copied()) {
            latest.insert(issue_id, event.kind.as_u16());
        }
    }
    latest
}

fn extract_labels(event: &Event) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut labels = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() >= 2 && slice[0].as_str() == "t" {
            let value = slice[1].trim();
            if !value.is_empty() && seen.insert(value.to_ascii_lowercase()) {
                labels.push(value.to_string());
            }
        }
    }
    labels
}

pub fn parse_issue_event(event: &Event, state: IssueState) -> IssueListItem {
    let mut subject = None;
    let mut title_fallback = None;
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() >= 2 {
            match slice[0].as_str() {
                "subject" if subject.is_none() => subject = Some(slice[1].to_string()),
                "title" if title_fallback.is_none() => title_fallback = Some(slice[1].to_string()),
                _ => {}
            }
        }
    }
    IssueListItem {
        event_id: event.id.to_hex(),
        author_pubkey: event.pubkey.to_hex(),
        state,
        subject: subject.or(title_fallback),
        content: event.content.clone(),
        labels: extract_labels(event),
        repo_address: extract_repo_address(event).map(|(addr, _, _)| addr),
        created_at: event.created_at.as_secs(),
    }
}

pub fn parse_pr_event(
    event: &Event,
    state: PullRequestState,
) -> (PullRequestListItem, Option<String>) {
    let mut subject = None;
    let mut commit_tip = None;
    let mut branch = None;
    let mut target_branch = None;
    let mut clone_url = None;

    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() >= 2 {
            match slice[0].as_str() {
                "subject" if subject.is_none() => subject = Some(slice[1].to_string()),
                "c" if commit_tip.is_none() => commit_tip = Some(slice[1].to_string()),
                "branch" if branch.is_none() => branch = Some(slice[1].to_string()),
                "target-branch" if target_branch.is_none() => {
                    target_branch = Some(slice[1].to_string())
                }
                "clone" if clone_url.is_none() => clone_url = Some(slice[1].to_string()),
                _ => {}
            }
        }
    }

    (
        PullRequestListItem {
            event_id: event.id.to_hex(),
            author_pubkey: event.pubkey.to_hex(),
            state,
            subject,
            commit_tip,
            branch,
            target_branch,
            created_at: event.created_at.as_secs(),
        },
        clone_url,
    )
}

pub fn parse_comment_event(event: &Event, root_event_id: &str) -> Option<ThreadComment> {
    let kind = event.kind.as_u16();
    if kind != KIND_COMMENT && kind != KIND_TEXT_NOTE {
        return None;
    }

    let reply_to = if kind == KIND_COMMENT {
        event
            .tags
            .iter()
            .find_map(|tag| {
                let slice = tag.as_slice();
                (slice.len() >= 2 && slice[0].as_str() == "e").then(|| slice[1].to_string())
            })
            .unwrap_or_else(|| root_event_id.to_string())
    } else {
        event
            .tags
            .iter()
            .find_map(|tag| {
                let slice = tag.as_slice();
                (slice.len() >= 4 && slice[0].as_str() == "e" && slice[3].as_str() == "reply")
                    .then(|| slice[1].to_string())
            })
            .unwrap_or_else(|| root_event_id.to_string())
    };

    Some(ThreadComment {
        event_id: event.id.to_hex(),
        author_pubkey: event.pubkey.to_hex(),
        kind,
        content: event.content.clone(),
        reply_to,
        created_at: event.created_at.as_secs(),
    })
}

/// Build a signed NIP-34 issue event (kind 1621).
pub fn build_issue_event(
    keys: &Keys,
    repo_owner_pubkey: &str,
    repo_name: &str,
    title: &str,
    description: &str,
    labels: &[String],
) -> Result<Event> {
    let repo_address = format!(
        "{}:{}:{}",
        KIND_REPO_ANNOUNCEMENT, repo_owner_pubkey, repo_name
    );
    let mut tags = vec![
        Tag::custom(TagKind::custom("a"), vec![repo_address]),
        Tag::custom(TagKind::custom("p"), vec![repo_owner_pubkey.to_string()]),
        Tag::custom(TagKind::custom("subject"), vec![title.to_string()]),
    ];
    for label in labels {
        let trimmed = label.trim();
        if !trimmed.is_empty() {
            tags.push(Tag::custom(TagKind::custom("t"), vec![trimmed.to_string()]));
        }
    }
    EventBuilder::new(Kind::Custom(KIND_ISSUE), description)
        .tags(tags)
        .sign_with_keys(keys)
        .map_err(|e| anyhow::anyhow!("Failed to sign issue event: {}", e))
}

/// Build a signed NIP-22 comment event (kind 1111) for an issue or pull request.
pub fn build_comment_event(
    keys: &Keys,
    root_event_id: &str,
    root_kind: u16,
    root_author_pubkey: &str,
    repo_address: Option<&str>,
    body: &str,
) -> Result<Event> {
    let kind_str = root_kind.to_string();
    let mut tags = vec![
        Tag::custom(TagKind::custom("E"), vec![root_event_id.to_string()]),
        Tag::custom(TagKind::custom("K"), vec![kind_str.clone()]),
        Tag::custom(TagKind::custom("P"), vec![root_author_pubkey.to_string()]),
        Tag::custom(TagKind::custom("e"), vec![root_event_id.to_string()]),
        Tag::custom(TagKind::custom("k"), vec![kind_str]),
        Tag::custom(TagKind::custom("p"), vec![root_author_pubkey.to_string()]),
    ];
    if let Some(addr) = repo_address {
        tags.push(Tag::custom(TagKind::custom("a"), vec![addr.to_string()]));
    }
    EventBuilder::new(Kind::Custom(KIND_COMMENT), body)
        .tags(tags)
        .sign_with_keys(keys)
        .map_err(|e| anyhow::anyhow!("Failed to sign comment event: {}", e))
}

/// Build a signed NIP-34 status event (kinds 1630–1633) for an issue or pull request.
pub fn build_status_event(
    keys: &Keys,
    target_event_id: &str,
    target_author_pubkey: &str,
    repo_address: Option<&str>,
    status_kind: u16,
    reason: &str,
) -> Result<Event> {
    build_status_event_with_merge_commit(
        keys,
        target_event_id,
        target_author_pubkey,
        repo_address,
        status_kind,
        reason,
        None,
    )
}

/// Build a signed NIP-34 status event (kinds 1630–1633) with an optional `merge-commit` tag.
pub fn build_status_event_with_merge_commit(
    keys: &Keys,
    target_event_id: &str,
    target_author_pubkey: &str,
    repo_address: Option<&str>,
    status_kind: u16,
    reason: &str,
    merge_commit: Option<&str>,
) -> Result<Event> {
    let normalized_merge_commit = match merge_commit.map(str::trim).filter(|s| !s.is_empty()) {
        Some(commit) => {
            if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
                anyhow::bail!(
                    "Invalid merge commit '{}': expected a 40-character hex Git commit SHA",
                    commit
                );
            }
            Some(commit.to_ascii_lowercase())
        }
        None => None,
    };

    let mut tags = vec![
        Tag::custom(
            TagKind::custom("e"),
            vec![
                target_event_id.to_string(),
                String::new(),
                "root".to_string(),
            ],
        ),
        Tag::custom(TagKind::custom("p"), vec![target_author_pubkey.to_string()]),
    ];
    if let Some(addr) = repo_address {
        tags.push(Tag::custom(TagKind::custom("a"), vec![addr.to_string()]));
        if let Some((owner, _)) = parse_repo_address(addr) {
            if owner != target_author_pubkey {
                tags.push(Tag::custom(TagKind::custom("p"), vec![owner]));
            }
        }
    }
    if let Some(commit) = normalized_merge_commit {
        tags.push(Tag::custom(TagKind::custom("merge-commit"), vec![commit]));
    }
    EventBuilder::new(Kind::Custom(status_kind), reason)
        .tags(tags)
        .sign_with_keys(keys)
        .map_err(|e| anyhow::anyhow!("Failed to sign status event: {}", e))
}

/// Outcome of a concurrent multi-relay query with per-relay EOSE tracking.
#[derive(Debug, Default)]
pub(crate) struct RelayQueryReport {
    pub(crate) events: Vec<Event>,
    pub(crate) completed_relays: Vec<String>,
    pub(crate) failed_relays: Vec<String>,
}

/// Query all relays concurrently with a per-relay timeout, returning verified events and
/// which relays reached EOSE versus failed/timed out.
pub(crate) async fn query_relays_with_status(
    relays: &[String],
    filters: Vec<Filter>,
    timeout: Duration,
) -> RelayQueryReport {
    if relays.is_empty() {
        return RelayQueryReport::default();
    }

    let request_json = ClientMessage::req(SubscriptionId::generate(), filters).as_json();
    let results = join_all(relays.iter().map(|relay_url| {
        let relay_url = relay_url.clone();
        let request_json = request_json.clone();
        async move {
            let outcome = tokio::time::timeout(timeout, async {
                let (mut ws, _) = connect_async(&relay_url).await?;
                ws.send(WsMessage::Text(request_json.into())).await?;

                let mut events = Vec::new();
                let mut reached_eose = false;
                while let Some(message) = ws.next().await {
                    let message = message?;
                    let WsMessage::Text(text) = message else {
                        continue;
                    };
                    match RelayMessage::from_json(text.as_str()) {
                        Ok(RelayMessage::Event { event, .. }) => {
                            let event = event.into_owned();
                            if event.verify().is_ok() {
                                events.push(event);
                            }
                        }
                        Ok(RelayMessage::EndOfStoredEvents(_)) => {
                            reached_eose = true;
                            break;
                        }
                        Ok(RelayMessage::Closed { message, .. }) => {
                            debug!("Relay {} closed NIP-34 query: {}", relay_url, message);
                            break;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            debug!("Failed to parse relay message from {}: {}", relay_url, err);
                        }
                    }
                }
                let _ = ws.close(None).await;
                Ok::<(Vec<Event>, bool), anyhow::Error>((events, reached_eose))
            })
            .await;

            match outcome {
                Ok(Ok((events, reached_eose))) => (relay_url, events, reached_eose),
                Ok(Err(err)) => {
                    debug!("NIP-34 query failed for {}: {}", relay_url, err);
                    (relay_url, Vec::new(), false)
                }
                Err(_) => {
                    debug!("NIP-34 query timed out for {}", relay_url);
                    (relay_url, Vec::new(), false)
                }
            }
        }
    }))
    .await;

    let mut events_by_id = HashMap::<EventId, Event>::new();
    let mut completed_relays = Vec::new();
    let mut failed_relays = Vec::new();
    for (relay_url, events, reached_eose) in results {
        if reached_eose {
            completed_relays.push(relay_url);
        } else {
            failed_relays.push(relay_url);
        }
        for event in events {
            events_by_id.insert(event.id, event);
        }
    }

    RelayQueryReport {
        events: events_by_id.into_values().collect(),
        completed_relays,
        failed_relays,
    }
}

/// Query all relays concurrently with a per-relay timeout, verifying signatures and deduplicating.
pub async fn query_relays_concurrent(
    relays: &[String],
    filters: Vec<Filter>,
    timeout: Duration,
) -> Result<Vec<Event>> {
    if relays.is_empty() {
        anyhow::bail!("No Nostr relays configured");
    }

    let report = query_relays_with_status(relays, filters, timeout).await;
    if report.completed_relays.is_empty() && report.events.is_empty() {
        anyhow::bail!("Failed to query any relay ({} configured)", relays.len());
    }

    Ok(report.events)
}

/// Publish a signed event to all relays concurrently and return confirming relay URLs.
pub async fn publish_event_to_relays(relays: &[String], event: &Event) -> Result<Vec<String>> {
    if relays.is_empty() {
        anyhow::bail!("No Nostr relays configured");
    }

    let event_json = ClientMessage::event(event.clone()).as_json();
    let target_id = event.id;
    let results = join_all(relays.iter().map(|relay_url| {
        let relay_url = relay_url.clone();
        let event_json = event_json.clone();
        async move {
            let outcome = tokio::time::timeout(DEFAULT_RELAY_PUBLISH_TIMEOUT, async {
                let (mut ws, _) = connect_async(&relay_url).await?;
                ws.send(WsMessage::Text(event_json.into())).await?;

                let mut accepted = false;
                while let Some(message) = ws.next().await {
                    let message = message?;
                    let WsMessage::Text(text) = message else {
                        continue;
                    };
                    if let Ok(RelayMessage::Ok {
                        event_id,
                        status,
                        message,
                    }) = RelayMessage::from_json(text.as_str())
                    {
                        if event_id == target_id {
                            if !status {
                                debug!("Relay {} rejected event: {}", relay_url, message);
                            }
                            accepted = status;
                            break;
                        }
                    }
                }
                let _ = ws.close(None).await;
                Ok::<bool, anyhow::Error>(accepted)
            })
            .await;

            match outcome {
                Ok(Ok(true)) => Some(relay_url),
                _ => None,
            }
        }
    }))
    .await;

    let confirmed: Vec<String> = results.into_iter().flatten().collect();
    if confirmed.is_empty() {
        anyhow::bail!("Event was not confirmed by any relay");
    }
    Ok(confirmed)
}

fn status_filter_for_ids(ids: &[String]) -> Filter {
    Filter::new()
        .kinds(vec![
            Kind::Custom(KIND_STATUS_OPEN),
            Kind::Custom(KIND_STATUS_APPLIED),
            Kind::Custom(KIND_STATUS_CLOSED),
            Kind::Custom(KIND_STATUS_DRAFT),
        ])
        .custom_tags(
            SingleLetterTag::lowercase(Alphabet::E),
            ids.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        )
}

fn thread_comments_filters(root_event_id: &str) -> Vec<Filter> {
    vec![
        Filter::new()
            .kind(Kind::Custom(KIND_TEXT_NOTE))
            .custom_tag(SingleLetterTag::lowercase(Alphabet::E), root_event_id),
        Filter::new()
            .kind(Kind::Custom(KIND_COMMENT))
            .custom_tag(SingleLetterTag::uppercase(Alphabet::E), root_event_id),
    ]
}

fn sort_comments_oldest_first(comments: &mut [ThreadComment]) {
    comments.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.event_id.cmp(&right.event_id))
    });
}

/// Fetch and filter NIP-34 issues (kind 1621) for a repository.
pub async fn fetch_issues(
    relays: &[String],
    repo_owner_pubkey: &str,
    repo_name: &str,
    state_filter: IssueStateFilter,
    label_filter: Option<&str>,
) -> Result<Vec<IssueListItem>> {
    let repo_address = format!(
        "{}:{}:{}",
        KIND_REPO_ANNOUNCEMENT, repo_owner_pubkey, repo_name
    );
    let issue_filter = Filter::new()
        .kind(Kind::Custom(KIND_ISSUE))
        .custom_tag(SingleLetterTag::lowercase(Alphabet::A), repo_address);

    let issue_events =
        query_relays_concurrent(relays, vec![issue_filter], DEFAULT_RELAY_QUERY_TIMEOUT).await?;
    if issue_events.is_empty() {
        return Ok(Vec::new());
    }

    let issue_ids: Vec<String> = issue_events.iter().map(|e| e.id.to_hex()).collect();
    let status_events = query_relays_concurrent(
        relays,
        vec![status_filter_for_ids(&issue_ids)],
        DEFAULT_RELAY_QUERY_TIMEOUT,
    )
    .await
    .unwrap_or_default();

    let latest_status =
        latest_trusted_issue_status_kinds(&issue_events, &status_events, Some(repo_owner_pubkey));
    let label_needle = label_filter.map(|l| l.trim().to_ascii_lowercase());

    let mut issues = Vec::new();
    for event in &issue_events {
        let id = event.id.to_hex();
        let state = IssueState::from_latest_status_kind(latest_status.get(&id).copied());
        if !state_filter.includes(state) {
            continue;
        }
        let item = parse_issue_event(event, state);
        if let Some(ref wanted) = label_needle {
            if !wanted.is_empty()
                && !item
                    .labels
                    .iter()
                    .any(|label| label.eq_ignore_ascii_case(wanted))
            {
                continue;
            }
        }
        issues.push(item);
    }

    issues.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.event_id.cmp(&left.event_id))
    });
    Ok(issues)
}

/// Fetch one NIP-34 issue by exact hex event ID, together with its status and comment thread.
pub async fn fetch_issue_detail(
    relays: &[String],
    event_id: &str,
    repo_owner_pubkey: Option<&str>,
) -> Result<Option<IssueDetail>> {
    let parsed_id =
        EventId::from_hex(event_id).with_context(|| format!("Invalid event ID '{}'", event_id))?;
    let mut filters = vec![
        Filter::new().id(parsed_id),
        status_filter_for_ids(&[event_id.to_string()]),
    ];
    filters.extend(thread_comments_filters(event_id));

    let events = query_relays_concurrent(relays, filters, DEFAULT_RELAY_QUERY_TIMEOUT).await?;
    let Some(root_event) = events
        .iter()
        .find(|e| e.id == parsed_id && e.kind.as_u16() == KIND_ISSUE)
    else {
        return Ok(None);
    };

    let status_events: Vec<Event> = events
        .iter()
        .filter(|e| IssueState::from_status_kind(e.kind.as_u16()).is_some())
        .cloned()
        .collect();
    let latest = latest_trusted_issue_status_kinds(
        std::slice::from_ref(root_event),
        &status_events,
        repo_owner_pubkey,
    );
    let state = IssueState::from_latest_status_kind(latest.get(event_id).copied());
    let issue = parse_issue_event(root_event, state);

    let mut comments: Vec<ThreadComment> = events
        .iter()
        .filter(|e| e.id != parsed_id)
        .filter_map(|e| parse_comment_event(e, event_id))
        .collect();
    sort_comments_oldest_first(&mut comments);

    Ok(Some(IssueDetail { issue, comments }))
}

/// Fetch and filter NIP-34 pull requests (kind 1618) concurrently from explicit relays.
pub async fn fetch_prs(
    relays: &[String],
    repo_owner_pubkey: &str,
    repo_name: &str,
    state_filter: PullRequestStateFilter,
) -> Result<Vec<PullRequestListItem>> {
    let repo_address = format!(
        "{}:{}:{}",
        KIND_REPO_ANNOUNCEMENT, repo_owner_pubkey, repo_name
    );
    let pr_filter = Filter::new()
        .kind(Kind::Custom(KIND_PULL_REQUEST))
        .custom_tag(SingleLetterTag::lowercase(Alphabet::A), repo_address);

    let pr_events =
        query_relays_concurrent(relays, vec![pr_filter], DEFAULT_RELAY_QUERY_TIMEOUT).await?;
    if pr_events.is_empty() {
        return Ok(Vec::new());
    }

    let pr_ids: Vec<String> = pr_events.iter().map(|e| e.id.to_hex()).collect();
    let status_events = query_relays_concurrent(
        relays,
        vec![status_filter_for_ids(&pr_ids)],
        DEFAULT_RELAY_QUERY_TIMEOUT,
    )
    .await
    .unwrap_or_default();

    let latest_status =
        latest_trusted_pr_status_kinds(&pr_events, &status_events, repo_owner_pubkey);

    let mut prs = Vec::new();
    for event in &pr_events {
        let id = event.id.to_hex();
        let state = PullRequestState::from_latest_status_kind(latest_status.get(&id).copied());
        if !state_filter.includes(state) {
            continue;
        }
        let (item, _) = parse_pr_event(event, state);
        prs.push(item);
    }

    prs.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.event_id.cmp(&left.event_id))
    });
    Ok(prs)
}

/// Fetch one NIP-34 pull request by exact hex event ID, together with its status and comments.
pub async fn fetch_pr_detail(
    relays: &[String],
    event_id: &str,
    repo_owner_pubkey: Option<&str>,
) -> Result<Option<PullRequestDetail>> {
    let parsed_id =
        EventId::from_hex(event_id).with_context(|| format!("Invalid event ID '{}'", event_id))?;
    let mut filters = vec![
        Filter::new().id(parsed_id),
        status_filter_for_ids(&[event_id.to_string()]),
    ];
    filters.extend(thread_comments_filters(event_id));

    let events = query_relays_concurrent(relays, filters, DEFAULT_RELAY_QUERY_TIMEOUT).await?;
    let Some(root_event) = events
        .iter()
        .find(|e| e.id == parsed_id && e.kind.as_u16() == KIND_PULL_REQUEST)
    else {
        return Ok(None);
    };

    let owner = repo_owner_pubkey
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| extract_repo_address(root_event).map(|(_, owner, _)| owner))
        .unwrap_or_default();
    let status_events: Vec<Event> = events
        .iter()
        .filter(|e| PullRequestState::from_status_kind(e.kind.as_u16()).is_some())
        .cloned()
        .collect();
    let latest =
        latest_trusted_pr_status_kinds(std::slice::from_ref(root_event), &status_events, &owner);
    let state = PullRequestState::from_latest_status_kind(latest.get(event_id).copied());
    let (pr, clone_url) = parse_pr_event(root_event, state);

    let mut comments: Vec<ThreadComment> = events
        .iter()
        .filter(|e| e.id != parsed_id)
        .filter_map(|e| parse_comment_event(e, event_id))
        .collect();
    sort_comments_oldest_first(&mut comments);

    Ok(Some(PullRequestDetail {
        pr,
        content: root_event.content.clone(),
        clone_url,
        labels: extract_labels(root_event),
        repo_address: extract_repo_address(root_event).map(|(addr, _, _)| addr),
        comments,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    async fn spawn_nip34_relay() -> (String, Arc<Mutex<Vec<Event>>>, tokio::task::JoinHandle<()>) {
        let store = Arc::new(Mutex::new(Vec::<Event>::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let store_clone = store.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let store = store_clone.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(msg)) = ws.next().await {
                        let WsMessage::Text(text) = msg else {
                            continue;
                        };
                        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
                            continue;
                        };
                        match parsed.get(0).and_then(|v| v.as_str()) {
                            Some("EVENT") => {
                                if let Some(ev_val) = parsed.get(1) {
                                    if let Ok(event) =
                                        serde_json::from_value::<Event>(ev_val.clone())
                                    {
                                        let id = event.id.to_hex();
                                        store.lock().await.push(event);
                                        let ok = serde_json::json!(["OK", id, true, ""]);
                                        let _ =
                                            ws.send(WsMessage::Text(ok.to_string().into())).await;
                                    }
                                }
                            }
                            Some("REQ") => {
                                if let Some(sub_id) = parsed.get(1).and_then(|v| v.as_str()) {
                                    let filters: Vec<Filter> = parsed
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .skip(2)
                                        .filter_map(|v| serde_json::from_value(v.clone()).ok())
                                        .collect();
                                    let snapshot = store.lock().await.clone();
                                    for event in &snapshot {
                                        if filters.is_empty()
                                            || filters
                                                .iter()
                                                .any(|f| f.match_event(event, Default::default()))
                                        {
                                            let frame = serde_json::json!(["EVENT", sub_id, event]);
                                            let _ = ws
                                                .send(WsMessage::Text(frame.to_string().into()))
                                                .await;
                                        }
                                    }
                                    let eose = serde_json::json!(["EOSE", sub_id]);
                                    let _ = ws.send(WsMessage::Text(eose.to_string().into())).await;
                                }
                            }
                            _ => {}
                        }
                    }
                });
            }
        });
        (url, store, handle)
    }

    #[test]
    fn parse_event_target_handles_nevent_note_hex_and_prefix() {
        let keys = Keys::generate();
        let event = EventBuilder::text_note("hi").sign_with_keys(&keys).unwrap();
        let hex = event.id.to_hex();

        assert_eq!(
            parse_event_target(&hex).unwrap(),
            EventTarget::Exact {
                event_id: hex.clone(),
                relays: vec![]
            }
        );

        let note = event.id.to_bech32().unwrap();
        assert_eq!(
            parse_event_target(&format!("nostr:{note}")).unwrap(),
            EventTarget::Exact {
                event_id: hex.clone(),
                relays: vec![]
            }
        );

        let nevent = Nip19Event::new(event.id)
            .relays(vec![RelayUrl::parse("wss://temp.iris.to").unwrap()])
            .to_bech32()
            .unwrap();
        assert_eq!(
            parse_event_target(&nevent).unwrap(),
            EventTarget::Exact {
                event_id: hex.clone(),
                relays: vec!["wss://temp.iris.to".to_string()]
            }
        );

        assert_eq!(
            parse_event_target(&format!("#{}", &hex[..12])).unwrap(),
            EventTarget::Prefix(hex[..12].to_string())
        );

        assert!(parse_event_target("abc").is_err());
        assert!(parse_event_target("not-hex").is_err());
    }

    #[test]
    fn issue_status_trusts_author_and_owner_and_allows_reopen() {
        let owner = Keys::generate();
        let author = Keys::generate();
        let stranger = Keys::generate();

        let issue = build_issue_event(
            &author,
            &owner.public_key().to_hex(),
            "hashtree",
            "Bug",
            "Details",
            &["bug".to_string()],
        )
        .unwrap();
        let issue_id = issue.id.to_hex();

        let stranger_close = EventBuilder::new(Kind::Custom(KIND_STATUS_CLOSED), "")
            .custom_created_at(Timestamp::from(200))
            .tags([Tag::custom(TagKind::custom("e"), vec![issue_id.clone()])])
            .sign_with_keys(&stranger)
            .unwrap();
        let author_resolve = EventBuilder::new(Kind::Custom(KIND_STATUS_APPLIED), "")
            .custom_created_at(Timestamp::from(100))
            .tags([Tag::custom(TagKind::custom("e"), vec![issue_id.clone()])])
            .sign_with_keys(&author)
            .unwrap();
        let owner_reopen = EventBuilder::new(Kind::Custom(KIND_STATUS_OPEN), "")
            .custom_created_at(Timestamp::from(150))
            .tags([Tag::custom(TagKind::custom("e"), vec![issue_id.clone()])])
            .sign_with_keys(&owner)
            .unwrap();

        let resolved_map = latest_trusted_issue_status_kinds(
            std::slice::from_ref(&issue),
            &[author_resolve.clone(), stranger_close.clone()],
            None,
        );
        assert_eq!(resolved_map.get(&issue_id), Some(&KIND_STATUS_APPLIED));

        let reopened_map = latest_trusted_issue_status_kinds(
            std::slice::from_ref(&issue),
            &[author_resolve, owner_reopen, stranger_close],
            None,
        );
        assert_eq!(reopened_map.get(&issue_id), Some(&KIND_STATUS_OPEN));
    }

    #[tokio::test]
    async fn nip34_issue_and_pr_roundtrip_over_relay_with_dead_peer() {
        let (relay_url, store, handle) = spawn_nip34_relay().await;
        let owner = Keys::generate();
        let contributor = Keys::generate();
        let owner_hex = owner.public_key().to_hex();
        let dead_relay = "ws://127.0.0.1:1".to_string();
        let relays = vec![dead_relay, relay_url];

        let issue = build_issue_event(
            &contributor,
            &owner_hex,
            "hashtree",
            "Push fails on bad third-party index",
            "Full details here.",
            &["bug".to_string(), "git".to_string()],
        )
        .unwrap();
        let confirmed = publish_event_to_relays(&relays, &issue).await.unwrap();
        assert_eq!(confirmed.len(), 1);

        let comment_1111 = build_comment_event(
            &owner,
            &issue.id.to_hex(),
            KIND_ISSUE,
            &contributor.public_key().to_hex(),
            Some(&format!("30617:{owner_hex}:hashtree")),
            "Reproduced, fixing now.",
        )
        .unwrap();
        publish_event_to_relays(&relays, &comment_1111)
            .await
            .unwrap();

        // Also store a legacy kind-1 iris-git comment directly.
        let comment_kind1 = EventBuilder::new(Kind::Custom(KIND_TEXT_NOTE), "Same here.")
            .tags([
                Tag::custom(
                    TagKind::custom("e"),
                    vec![issue.id.to_hex(), String::new(), "root".to_string()],
                ),
                Tag::custom(
                    TagKind::custom("p"),
                    vec![contributor.public_key().to_hex()],
                ),
            ])
            .sign_with_keys(&contributor)
            .unwrap();
        store.lock().await.push(comment_kind1);

        let open = fetch_issues(
            &relays,
            &owner_hex,
            "hashtree",
            IssueStateFilter::Open,
            None,
        )
        .await
        .unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(
            open[0].subject.as_deref(),
            Some("Push fails on bad third-party index")
        );
        assert_eq!(open[0].labels, vec!["bug", "git"]);

        let filtered = fetch_issues(
            &relays,
            &owner_hex,
            "hashtree",
            IssueStateFilter::Open,
            Some("GIT"),
        )
        .await
        .unwrap();
        assert_eq!(filtered.len(), 1);

        let detail = fetch_issue_detail(&relays, &issue.id.to_hex(), None)
            .await
            .unwrap()
            .expect("issue detail must be found");
        assert_eq!(detail.issue.state, IssueState::Open);
        assert_eq!(detail.comments.len(), 2);

        let resolve_event = build_status_event(
            &owner,
            &issue.id.to_hex(),
            &contributor.public_key().to_hex(),
            Some(&format!("30617:{owner_hex}:hashtree")),
            KIND_STATUS_APPLIED,
            "Fixed in root_lookup.rs",
        )
        .unwrap();
        publish_event_to_relays(&relays, &resolve_event)
            .await
            .unwrap();

        let open_after = fetch_issues(
            &relays,
            &owner_hex,
            "hashtree",
            IssueStateFilter::Open,
            None,
        )
        .await
        .unwrap();
        assert!(open_after.is_empty());

        let resolved_after = fetch_issues(
            &relays,
            &owner_hex,
            "hashtree",
            IssueStateFilter::Resolved,
            None,
        )
        .await
        .unwrap();
        assert_eq!(resolved_after.len(), 1);
        assert_eq!(resolved_after[0].state, IssueState::Resolved);

        // Also check PR detail round-trip.
        let pr_event = EventBuilder::new(Kind::Custom(KIND_PULL_REQUEST), "Fix body")
            .tags([
                Tag::custom(
                    TagKind::custom("a"),
                    vec![format!("30617:{owner_hex}:hashtree")],
                ),
                Tag::custom(TagKind::custom("p"), vec![owner_hex.clone()]),
                Tag::custom(
                    TagKind::custom("subject"),
                    vec!["Fix root lookup".to_string()],
                ),
                Tag::custom(
                    TagKind::custom("branch"),
                    vec!["fix/root-lookup".to_string()],
                ),
                Tag::custom(TagKind::custom("target-branch"), vec!["master".to_string()]),
                Tag::custom(TagKind::custom("c"), vec!["abcdef123456".to_string()]),
            ])
            .sign_with_keys(&contributor)
            .unwrap();
        publish_event_to_relays(&relays, &pr_event).await.unwrap();

        let pr_detail = fetch_pr_detail(&relays, &pr_event.id.to_hex(), None)
            .await
            .unwrap()
            .expect("PR detail must be found");
        assert_eq!(pr_detail.pr.subject.as_deref(), Some("Fix root lookup"));
        assert_eq!(pr_detail.content, "Fix body");
        assert_eq!(pr_detail.pr.state, PullRequestState::Open);

        let merge_commit = "0123456789abcdef0123456789abcdef01234567";
        let applied_event = build_status_event_with_merge_commit(
            &owner,
            &pr_event.id.to_hex(),
            &contributor.public_key().to_hex(),
            Some(&format!("30617:{owner_hex}:hashtree")),
            KIND_STATUS_APPLIED,
            "Merged on master",
            Some(merge_commit),
        )
        .unwrap();
        assert!(applied_event.tags.iter().any(|t| {
            let s = t.as_slice();
            s.len() >= 4 && s[0] == "e" && s[1] == pr_event.id.to_hex() && s[3] == "root"
        }));
        assert!(applied_event.tags.iter().any(|t| {
            let s = t.as_slice();
            s.len() >= 2 && s[0] == "merge-commit" && s[1] == merge_commit
        }));
        assert!(build_status_event_with_merge_commit(
            &owner,
            &pr_event.id.to_hex(),
            &contributor.public_key().to_hex(),
            None,
            KIND_STATUS_APPLIED,
            "",
            Some("not-a-sha"),
        )
        .is_err());

        publish_event_to_relays(&relays, &applied_event)
            .await
            .unwrap();
        let pr_detail_after = fetch_pr_detail(&relays, &pr_event.id.to_hex(), None)
            .await
            .unwrap()
            .expect("PR detail must be found after merge");
        assert_eq!(pr_detail_after.pr.state, PullRequestState::Applied);

        handle.abort();
    }
}
