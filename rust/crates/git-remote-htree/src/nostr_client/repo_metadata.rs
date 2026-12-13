use anyhow::Result;
use nostr_sdk::prelude::*;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::{
    hashtree_root_kinds, Event, RepoAnnouncementOptions, KIND_REPO_ANNOUNCEMENT,
    KIND_STATUS_APPLIED, LABEL_GIT, LABEL_HASHTREE,
};
use crate::helper::repo_metadata::{normalize_description, normalize_topics, sanitize_http_url};

pub(super) const KIND_RELAY_LIST: u16 = 10002;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GitRepoAnnouncement {
    pub(super) repo_name: String,
    pub(super) created_at: Timestamp,
    pub(super) event_id: EventId,
}

pub(super) fn pick_latest_event<'a, I>(events: I) -> Option<&'a Event>
where
    I: IntoIterator<Item = &'a Event>,
{
    events
        .into_iter()
        .max_by_key(|event| (event.created_at, event.id))
}

fn is_matching_repo_event(event: &Event, repo_name: &str) -> bool {
    let has_hashtree_label = event.tags.iter().any(|tag| {
        let slice = tag.as_slice();
        slice.len() >= 2 && slice[0].as_str() == "l" && slice[1].as_str() == LABEL_HASHTREE
    });

    if !has_hashtree_label {
        return false;
    }

    event.tags.iter().any(|tag| {
        let slice = tag.as_slice();
        slice.len() >= 2 && slice[0].as_str() == "d" && slice[1].as_str() == repo_name
    })
}

pub(super) fn pick_latest_repo_event<'a, I>(events: I, repo_name: &str) -> Option<&'a Event>
where
    I: IntoIterator<Item = &'a Event>,
{
    pick_latest_event(
        events
            .into_iter()
            .filter(|event| is_matching_repo_event(event, repo_name)),
    )
}

fn git_repo_name(event: &Event) -> Option<&str> {
    let has_hashtree_label = event.tags.iter().any(|tag| {
        let slice = tag.as_slice();
        slice.len() >= 2 && slice[0].as_str() == "l" && slice[1].as_str() == LABEL_HASHTREE
    });
    let has_git_label = event.tags.iter().any(|tag| {
        let slice = tag.as_slice();
        slice.len() >= 2 && slice[0].as_str() == "l" && slice[1].as_str() == LABEL_GIT
    });
    if !has_hashtree_label || !has_git_label {
        return None;
    }

    event.tags.iter().find_map(|tag| {
        let slice = tag.as_slice();
        if slice.len() < 2 || slice[0].as_str() != "d" {
            return None;
        }
        let repo_name = slice[1].as_str();
        if repo_name.is_empty() {
            None
        } else {
            Some(repo_name)
        }
    })
}

pub(super) fn list_git_repo_announcements(events: &[Event]) -> Vec<GitRepoAnnouncement> {
    let mut latest_by_repo: HashMap<String, (Timestamp, EventId)> = HashMap::new();

    for event in events {
        let Some(repo_name) = git_repo_name(event) else {
            continue;
        };

        let entry = latest_by_repo
            .entry(repo_name.to_string())
            .or_insert((event.created_at, event.id));
        if (event.created_at, event.id) > (entry.0, entry.1) {
            *entry = (event.created_at, event.id);
        }
    }

    let mut repos: Vec<GitRepoAnnouncement> = latest_by_repo
        .into_iter()
        .map(|(repo_name, (created_at, event_id))| GitRepoAnnouncement {
            repo_name,
            created_at,
            event_id,
        })
        .collect();
    repos.sort_by(|left, right| left.repo_name.cmp(&right.repo_name));
    repos
}

pub(super) fn build_git_repo_list_filter(author: PublicKey) -> Filter {
    Filter::new()
        .kinds(hashtree_root_kinds())
        .author(author)
        .custom_tag(SingleLetterTag::lowercase(Alphabet::L), LABEL_GIT)
        .limit(500)
}

pub(super) fn build_repo_event_filter(author: PublicKey, repo_name: &str) -> Filter {
    Filter::new()
        .kinds(hashtree_root_kinds())
        .author(author)
        .custom_tag(SingleLetterTag::lowercase(Alphabet::D), repo_name)
        .custom_tag(SingleLetterTag::lowercase(Alphabet::L), LABEL_HASHTREE)
        .limit(50)
}

pub(super) fn build_repo_announcement_filter(author: PublicKey, repo_name: &str) -> Filter {
    Filter::new()
        .kind(Kind::Custom(KIND_REPO_ANNOUNCEMENT))
        .author(author)
        .custom_tag(SingleLetterTag::lowercase(Alphabet::D), repo_name)
        .limit(50)
}

pub(super) fn build_relay_list_filter(author: PublicKey) -> Filter {
    Filter::new()
        .kind(Kind::Custom(KIND_RELAY_LIST))
        .author(author)
        .limit(10)
}

pub(super) fn is_matching_repo_announcement(
    event: &Event,
    author: PublicKey,
    repo_name: &str,
) -> bool {
    event.kind == Kind::Custom(KIND_REPO_ANNOUNCEMENT)
        && event.pubkey == author
        && event.tags.iter().any(|tag| {
            let slice = tag.as_slice();
            slice.len() >= 2 && slice[0].as_str() == "d" && slice[1].as_str() == repo_name
        })
}

pub(super) fn next_replaceable_created_at(
    now: Timestamp,
    latest_existing: Option<Timestamp>,
) -> Timestamp {
    match latest_existing {
        Some(latest) if latest >= now => Timestamp::from_secs(latest.as_secs().saturating_add(1)),
        _ => now,
    }
}

pub(super) async fn latest_repo_event_created_at(
    client: &Client,
    author: PublicKey,
    repo_name: &str,
    timeout: Duration,
) -> Option<Timestamp> {
    let events = client
        .fetch_events(build_repo_event_filter(author, repo_name), timeout)
        .await
        .ok()?;
    pick_latest_repo_event(events.iter(), repo_name).map(|event| event.created_at)
}

pub(super) fn normalize_relay_url_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

pub(super) fn sanitize_relay_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("wss://") || lower.starts_with("ws://")) {
        return None;
    }
    relay_host(trimmed)?;
    Some(trimmed.to_string())
}

pub(super) fn extract_nip65_write_relays(events: &[Event], author: PublicKey) -> Vec<String> {
    let Some(latest) = pick_latest_event(
        events
            .iter()
            .filter(|event| event.kind == Kind::Custom(KIND_RELAY_LIST) && event.pubkey == author),
    ) else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut relays = Vec::new();
    for tag in latest.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() < 2 || slice[0].as_str() != "r" {
            continue;
        }
        if slice
            .get(2)
            .is_some_and(|marker| marker.trim().eq_ignore_ascii_case("read"))
        {
            continue;
        }
        let Some(clean) = sanitize_relay_url(slice[1].as_str()) else {
            continue;
        };
        if seen.insert(normalize_relay_url_key(&clean)) {
            relays.push(clean);
        }
    }
    relays
}

pub(super) fn merge_clone_urls(existing: &[String], clone_url: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for raw in existing {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !urls.iter().any(|item: &String| item == trimmed) {
            urls.push(trimmed.to_string());
        }
    }
    let clone_trimmed = clone_url.trim();
    if !clone_trimmed.is_empty() && !urls.iter().any(|item| item == clone_trimmed) {
        urls.push(clone_trimmed.to_string());
    }
    urls
}

/// Merge existing announcement relays with configured relays for the `["relays", ...]` tag.
/// Preserves existing relays first and omits local loopback relays from `configured`
/// when non-local relays are configured.
pub(super) fn merge_relay_urls(existing: &[String], configured: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut relays = Vec::new();
    for raw in existing {
        if let Some(clean) = sanitize_relay_url(raw) {
            if seen.insert(normalize_relay_url_key(&clean)) {
                relays.push(clean);
            }
        }
    }
    let configured_has_non_local = has_non_local_relay(configured);
    for raw in configured {
        let Some(clean) = sanitize_relay_url(raw) else {
            continue;
        };
        if configured_has_non_local && is_local_relay_url(&clean) {
            continue;
        }
        if seen.insert(normalize_relay_url_key(&clean)) {
            relays.push(clean);
        }
    }
    relays
}

/// Merge relay lists for actually broadcasting an updated `kind: 30617` event,
/// preserving both configured relays (including local daemon relays) and existing announcement relays.
pub(super) fn merge_publish_relay_urls(configured: &[String], extra: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut relays = Vec::new();
    for raw in configured.iter().chain(extra.iter()) {
        if let Some(clean) = sanitize_relay_url(raw) {
            if seen.insert(normalize_relay_url_key(&clean)) {
                relays.push(clean);
            }
        }
    }
    relays
}

fn existing_tag_value(event: &Event, tag_names: &[&str]) -> Option<String> {
    for target in tag_names {
        for tag in event.tags.iter() {
            let slice = tag.as_slice();
            if slice.len() >= 2 && slice[0].as_str() == *target {
                let value = slice[1].as_str().trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

pub(super) fn existing_clone_urls(event: &Event) -> Vec<String> {
    let mut urls = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() < 2 || slice[0].as_str() != "clone" {
            continue;
        }
        for value in &slice[1..] {
            let trimmed = value.as_str().trim();
            if !trimmed.is_empty() && !urls.iter().any(|item: &String| item == trimmed) {
                urls.push(trimmed.to_string());
            }
        }
    }
    urls
}

pub(super) fn existing_has_external_clone_urls(event: &Event) -> bool {
    existing_clone_urls(event)
        .iter()
        .any(|url| !url.to_ascii_lowercase().starts_with("htree://"))
}

pub(super) fn existing_relays(event: &Event) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut relays = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() < 2 || slice[0].as_str() != "relays" {
            continue;
        }
        for value in &slice[1..] {
            if let Some(clean) = sanitize_relay_url(value.as_str()) {
                if seen.insert(normalize_relay_url_key(&clean)) {
                    relays.push(clean);
                }
            }
        }
    }
    relays
}

fn existing_has_personal_fork(event: &Event) -> bool {
    event.tags.iter().any(|tag| {
        let slice = tag.as_slice();
        slice.len() >= 2
            && slice[0].as_str() == "t"
            && slice[1]
                .as_str()
                .trim()
                .trim_start_matches('#')
                .eq_ignore_ascii_case("personal-fork")
    })
}

fn existing_topics(event: &Event) -> Vec<String> {
    normalize_topics(event.tags.iter().filter_map(|tag| {
        let slice = tag.as_slice();
        if slice.len() >= 2 && slice[0].as_str() == "t" {
            Some(slice[1].as_str().to_string())
        } else {
            None
        }
    }))
}

fn existing_all_web_urls(event: &Event) -> Vec<String> {
    let mut urls = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() < 2 || slice[0].as_str() != "web" {
            continue;
        }
        for value in &slice[1..] {
            let Some(clean) = sanitize_http_url(value.as_str()) else {
                continue;
            };
            if !urls.contains(&clean) {
                urls.push(clean);
            }
        }
    }
    urls
}

fn existing_extra_web_urls(event: &Event, iris_git_web_url: Option<&str>) -> Vec<String> {
    existing_all_web_urls(event)
        .into_iter()
        .filter(|clean| !iris_git_web_url.is_some_and(|iris_url| iris_url == clean))
        .collect()
}

fn existing_maintainers(event: &Event) -> Vec<String> {
    let mut maintainers = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() < 2 || slice[0].as_str() != "maintainers" {
            continue;
        }
        for value in &slice[1..] {
            let pk = value.as_str().trim().to_ascii_lowercase();
            if pk.len() == 64
                && pk.bytes().all(|b| b.is_ascii_hexdigit())
                && !maintainers.contains(&pk)
            {
                maintainers.push(pk);
            }
        }
    }
    maintainers
}

fn is_managed_repo_announcement_tag(slice: &[String]) -> bool {
    let Some(name) = slice.first().map(String::as_str) else {
        return true;
    };
    match name {
        "d" | "name" | "clone" | "description" | "image" | "icon" | "picture" | "thumb"
        | "logo" | "web" | "relays" | "t" | "forked-from" | "maintainers" => true,
        "r" => slice.get(2).is_some_and(|marker| marker == "euc"),
        _ => false,
    }
}

fn existing_extra_tags(event: &Event) -> Vec<Vec<String>> {
    let mut tags = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if !slice.is_empty() && !is_managed_repo_announcement_tag(slice) {
            tags.push(slice.to_vec());
        }
    }
    tags
}

/// Resolve final repo announcement metadata with precedence:
/// explicit repo/config metadata > existing published 30617 > inferred manifest/README metadata.
/// Preserves existing `name`, `clone`, `relays`, `euc`, `personal-fork`, `forked-from`,
/// `maintainers`, `content`, and any unknown NIP-34 tags verbatim.
pub(super) fn resolve_repo_announcement_options(
    options: &RepoAnnouncementOptions,
    existing: Option<&Event>,
    iris_git_web_url: Option<&str>,
) -> RepoAnnouncementOptions {
    let existing_name = existing.and_then(|event| existing_tag_value(event, &["name"]));
    let existing_euc = existing.and_then(extract_repo_announcement_euc);
    let existing_personal_fork = existing.is_some_and(existing_has_personal_fork);
    let existing_forked_from =
        existing.and_then(|event| existing_tag_value(event, &["forked-from"]));
    let existing_desc = existing
        .and_then(|event| existing_tag_value(event, &["description"]))
        .and_then(|value| normalize_description(&value));
    let existing_image = existing
        .and_then(|event| existing_tag_value(event, &["icon", "image", "picture", "thumb", "logo"]))
        .and_then(|value| sanitize_http_url(&value));
    let existing_topics_list = existing.map(existing_topics).unwrap_or_default();
    let existing_webs = existing
        .map(|event| existing_extra_web_urls(event, iris_git_web_url))
        .unwrap_or_default();
    let existing_maintainers_list = existing.map(existing_maintainers).unwrap_or_default();
    let existing_clones = existing.map(existing_clone_urls).unwrap_or_default();
    let existing_relays_list = existing.map(existing_relays).unwrap_or_default();
    let existing_unknown_tags = existing.map(existing_extra_tags).unwrap_or_default();

    let name = options
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .or(existing_name);

    let earliest_unique_commit = existing_euc.or_else(|| {
        options
            .earliest_unique_commit
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    });

    let personal_fork = options.personal_fork || existing_personal_fork;
    let forked_from = options
        .forked_from
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .or(existing_forked_from);

    let description = options
        .description
        .as_deref()
        .and_then(normalize_description)
        .or(existing_desc)
        .or_else(|| {
            options
                .inferred_description
                .as_deref()
                .and_then(normalize_description)
        });

    let explicit_topics = normalize_topics(&options.topics);
    let topics = if !explicit_topics.is_empty() {
        explicit_topics
    } else if !existing_topics_list.is_empty() {
        existing_topics_list
    } else {
        normalize_topics(&options.inferred_topics)
    };

    let image = options
        .image
        .as_deref()
        .and_then(sanitize_http_url)
        .or(existing_image);

    let explicit_homepage = options.homepage.as_deref().and_then(sanitize_http_url);
    let inferred_homepage = options
        .inferred_homepage
        .as_deref()
        .and_then(sanitize_http_url);
    let mut extra_web_urls = Vec::new();
    if let Some(url) = explicit_homepage {
        extra_web_urls.push(url);
        if options.merge_external_announcement {
            for existing_url in existing_webs {
                if !extra_web_urls.contains(&existing_url) {
                    extra_web_urls.push(existing_url);
                }
            }
        }
    } else if !existing_webs.is_empty() {
        extra_web_urls.extend(existing_webs);
    } else if let Some(url) = inferred_homepage {
        extra_web_urls.push(url);
    }
    for url in &options.extra_web_urls {
        if let Some(clean) = sanitize_http_url(url) {
            if !extra_web_urls.contains(&clean) {
                extra_web_urls.push(clean);
            }
        }
    }

    let maintainers = if !options.maintainers.is_empty() {
        options.maintainers.clone()
    } else {
        existing_maintainers_list
    };

    let mut extra_clone_urls = existing_clones;
    for url in &options.extra_clone_urls {
        let trimmed = url.trim();
        if !trimmed.is_empty() && !extra_clone_urls.iter().any(|item| item == trimmed) {
            extra_clone_urls.push(trimmed.to_string());
        }
    }

    let mut extra_relays = existing_relays_list;
    let mut seen_relays: HashSet<String> = extra_relays
        .iter()
        .map(|relay| normalize_relay_url_key(relay))
        .collect();
    for relay in &options.extra_relays {
        if let Some(clean) = sanitize_relay_url(relay) {
            if seen_relays.insert(normalize_relay_url_key(&clean)) {
                extra_relays.push(clean);
            }
        }
    }

    let mut extra_tags = existing_unknown_tags;
    for tag in &options.extra_tags {
        if !tag.is_empty() && !extra_tags.contains(tag) {
            extra_tags.push(tag.clone());
        }
    }

    let content = if !options.content.is_empty() {
        options.content.clone()
    } else {
        existing
            .map(|event| event.content.clone())
            .unwrap_or_default()
    };

    RepoAnnouncementOptions {
        name,
        earliest_unique_commit,
        personal_fork,
        forked_from,
        description,
        topics,
        image,
        homepage: None,
        inferred_description: None,
        inferred_topics: Vec::new(),
        inferred_homepage: None,
        extra_web_urls,
        maintainers,
        extra_clone_urls,
        extra_relays,
        extra_tags,
        content,
        merge_external_announcement: options.merge_external_announcement,
    }
}

/// Returns `true` when `existing` already carries the exact semantic metadata we would publish,
/// so ordinary pushes do not emit redundant replaceable `kind: 30617` events.
pub(super) fn repo_announcement_matches_existing(
    existing: &Event,
    repo_name: &str,
    clone_url: &str,
    relays: &[String],
    resolved: &RepoAnnouncementOptions,
    iris_git_web_url: Option<&str>,
) -> bool {
    if existing_tag_value(existing, &["d"]).as_deref() != Some(repo_name) {
        return false;
    }

    let desired_name = resolved
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(repo_name);
    if existing_tag_value(existing, &["name"]).as_deref() != Some(desired_name) {
        return false;
    }

    let existing_clones = existing_clone_urls(existing);
    let desired_clones = merge_clone_urls(&resolved.extra_clone_urls, clone_url);
    if existing_clones.len() != desired_clones.len()
        || !desired_clones
            .iter()
            .all(|url| existing_clones.contains(url))
    {
        return false;
    }

    let existing_desc = existing_tag_value(existing, &["description"])
        .and_then(|value| normalize_description(&value));
    let desired_desc = resolved
        .description
        .as_deref()
        .and_then(normalize_description)
        .or_else(|| {
            resolved
                .inferred_description
                .as_deref()
                .and_then(normalize_description)
        });
    if existing_desc != desired_desc {
        return false;
    }

    let existing_image =
        existing_tag_value(existing, &["icon", "image", "picture", "thumb", "logo"])
            .and_then(|value| sanitize_http_url(&value));
    let desired_image = resolved.image.as_deref().and_then(sanitize_http_url);
    if existing_image != desired_image {
        return false;
    }

    let existing_webs = existing_all_web_urls(existing);
    let mut desired_webs = Vec::new();
    if let Some(url) = iris_git_web_url.and_then(sanitize_http_url) {
        desired_webs.push(url);
    }
    for candidate in resolved
        .homepage
        .iter()
        .chain(resolved.extra_web_urls.iter())
        .chain(resolved.inferred_homepage.iter())
    {
        if let Some(clean) = sanitize_http_url(candidate) {
            if !desired_webs.contains(&clean) {
                desired_webs.push(clean);
            }
        }
    }
    if existing_webs.len() != desired_webs.len()
        || !desired_webs.iter().all(|url| existing_webs.contains(url))
    {
        return false;
    }

    let existing_relay_keys: HashSet<String> = existing_relays(existing)
        .into_iter()
        .map(|relay| normalize_relay_url_key(&relay))
        .collect();
    let desired_relay_keys: HashSet<String> = merge_relay_urls(&resolved.extra_relays, relays)
        .into_iter()
        .map(|relay| normalize_relay_url_key(&relay))
        .collect();
    if existing_relay_keys != desired_relay_keys {
        return false;
    }

    let existing_euc = extract_repo_announcement_euc(existing);
    let desired_euc = resolved
        .earliest_unique_commit
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);
    if existing_euc != desired_euc {
        return false;
    }

    let existing_topic_set: HashSet<String> = existing_topics(existing).into_iter().collect();
    let desired_topic_set: HashSet<String> = if !resolved.topics.is_empty() {
        normalize_topics(&resolved.topics)
    } else {
        normalize_topics(&resolved.inferred_topics)
    }
    .into_iter()
    .collect();
    if existing_topic_set != desired_topic_set {
        return false;
    }

    if existing_has_personal_fork(existing) != resolved.personal_fork {
        return false;
    }

    let existing_forked = existing_tag_value(existing, &["forked-from"]);
    let desired_forked = resolved
        .forked_from
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);
    if existing_forked != desired_forked {
        return false;
    }

    let existing_maintainer_set: HashSet<String> =
        existing_maintainers(existing).into_iter().collect();
    let desired_maintainer_set: HashSet<String> = resolved.maintainers.iter().cloned().collect();
    if existing_maintainer_set != desired_maintainer_set {
        return false;
    }

    if existing.content != resolved.content {
        return false;
    }

    existing_extra_tags(existing) == resolved.extra_tags
}

pub(super) fn extract_repo_announcement_euc(event: &Event) -> Option<String> {
    event.tags.iter().find_map(|tag| {
        let slice = tag.as_slice();
        if slice.len() >= 3 && slice[0].as_str() == "r" && slice[2].as_str() == "euc" {
            let commit = slice[1].as_str();
            if commit.is_empty() {
                None
            } else {
                Some(commit.to_string())
            }
        } else {
            None
        }
    })
}

pub(super) fn append_repo_discovery_labels(tags: &mut Vec<Tag>, repo_name: &str) {
    tags.push(Tag::custom(
        TagKind::custom("l"),
        vec![LABEL_GIT.to_string()],
    ));

    let parts: Vec<&str> = repo_name.split('/').collect();
    for i in 1..parts.len() {
        let prefix = parts[..i].join("/");
        tags.push(Tag::custom(TagKind::custom("l"), vec![prefix]));
    }
}

fn relay_host(url: &str) -> Option<&str> {
    let lower = url.to_ascii_lowercase();
    let prefix_len = if lower.starts_with("wss://") {
        6
    } else if lower.starts_with("ws://") {
        5
    } else if lower.starts_with("https://") {
        8
    } else if lower.starts_with("http://") {
        7
    } else {
        0
    };
    let stripped = &url[prefix_len..];
    let authority = stripped.split('/').next().unwrap_or(stripped);
    if authority.is_empty() {
        return None;
    }

    if let Some(host) = authority.strip_prefix('[') {
        return host.split(']').next().filter(|value| !value.is_empty());
    }

    authority
        .split(':')
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn is_local_relay_url(url: &str) -> bool {
    relay_host(url).is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host == "127.0.0.1"
            || host == "::1"
            || host.starts_with("127.")
    })
}

pub(super) fn has_non_local_relay(urls: &[String]) -> bool {
    urls.iter().any(|url| !is_local_relay_url(url))
}

pub(super) fn validate_repo_publish_relays(
    configured: &[String],
    connected: &[String],
) -> Result<()> {
    if connected.is_empty() {
        anyhow::bail!(
            "No relay confirmed repo publication. Another machine will not discover this repo via htree://<npub>/... Check [nostr].relays in ~/.hashtree/config.toml."
        );
    }

    if has_non_local_relay(configured) && !has_non_local_relay(connected) {
        anyhow::bail!(
            "No public relay confirmed repo publication; local relays only: {}. Another machine will not discover this repo via htree://<npub>/... Check [nostr].relays in ~/.hashtree/config.toml.",
            connected.join(", ")
        );
    }

    Ok(())
}

pub(super) fn latest_trusted_pr_status_kinds(
    pr_events: &[Event],
    status_events: &[Event],
    repo_owner_pubkey: &str,
) -> HashMap<String, u16> {
    let pr_authors: HashMap<String, String> = pr_events
        .iter()
        .map(|event| (event.id.to_hex(), event.pubkey.to_hex()))
        .collect();

    let mut trusted_statuses: HashMap<String, Vec<&Event>> = HashMap::new();
    for status in status_events {
        let signer_pubkey = status.pubkey.to_hex();
        for tag in status.tags.iter() {
            let slice = tag.as_slice();
            if slice.len() < 2 || slice[0].as_str() != "e" {
                continue;
            }

            let pr_id = slice[1].to_string();
            let Some(pr_author_pubkey) = pr_authors.get(&pr_id) else {
                continue;
            };

            let trusted = if status.kind.as_u16() == KIND_STATUS_APPLIED {
                signer_pubkey == repo_owner_pubkey
            } else {
                signer_pubkey == *pr_author_pubkey || signer_pubkey == repo_owner_pubkey
            };
            if trusted {
                trusted_statuses.entry(pr_id).or_default().push(status);
            }
        }
    }

    let mut latest_status = HashMap::new();
    for (pr_id, events) in trusted_statuses {
        if let Some(applied) = pick_latest_event(
            events
                .iter()
                .copied()
                .filter(|event| event.kind.as_u16() == KIND_STATUS_APPLIED),
        ) {
            latest_status.insert(pr_id, applied.kind.as_u16());
        } else if let Some(latest) = pick_latest_event(events.iter().copied()) {
            latest_status.insert(pr_id, latest.kind.as_u16());
        }
    }

    latest_status
}
