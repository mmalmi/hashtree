//! NIP-34 issue and thread commands (`htree issue ...`, plus shared view/comment helpers).

use anyhow::{Context, Result};
use git_remote_htree::nostr_client::nip34::{
    build_comment_event, build_issue_event, build_status_event, fetch_issue_detail, fetch_issues,
    fetch_pr_detail, fetch_prs, parse_event_target, parse_repo_address, publish_event_to_relays,
    resolve_prefix_id, EventTarget, IssueDetail, IssueListItem, IssueState, IssueStateFilter,
    PullRequestDetail, ThreadComment, KIND_ISSUE,
};
use git_remote_htree::nostr_client::{
    resolve_identity, PullRequestListItem, PullRequestStateFilter, KIND_PULL_REQUEST,
};
use nostr_sdk::prelude::*;
use serde::Serialize;
use std::collections::HashSet;

use super::args::IssueListState;
use super::pr::{parse_repo_target, resolve_list_repo_target_input};

pub(super) fn pubkey_hex_to_npub(hex: &str) -> String {
    PublicKey::from_hex(hex)
        .ok()
        .and_then(|pk| pk.to_bech32().ok())
        .unwrap_or_else(|| hex.to_string())
}

pub(super) fn encode_nevent(event_id: &str, relays: &[String]) -> String {
    let Ok(id) = EventId::from_hex(event_id) else {
        return event_id.to_string();
    };
    let relay_urls: Vec<RelayUrl> = relays
        .iter()
        .filter_map(|r| RelayUrl::parse(r).ok())
        .collect();
    Nip19Event::new(id)
        .relays(relay_urls)
        .to_bech32()
        .unwrap_or_else(|_| event_id.to_string())
}

pub(super) fn build_git_iris_url(
    target_npub: &str,
    repo_name: &str,
    tab: &str,
    nevent: &str,
) -> String {
    format!(
        "https://git.iris.to/#/{}/{}?tab={}&id={}",
        target_npub, repo_name, tab, nevent
    )
}

fn build_url_from_repo_address(
    repo_address: Option<&str>,
    tab: &str,
    nevent: &str,
) -> Option<String> {
    let (owner_hex, repo_name) = parse_repo_address(repo_address?)?;
    let owner_npub = pubkey_hex_to_npub(&owner_hex);
    Some(build_git_iris_url(&owner_npub, &repo_name, tab, nevent))
}

pub(super) fn resolve_nip34_relays(
    explicit_relays: &[String],
    hint_relays: &[String],
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push_unique = |raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    };

    if !explicit_relays.is_empty() {
        for relay in explicit_relays {
            push_unique(relay);
        }
        return out;
    }

    let config = hashtree_config::Config::load_or_default();
    for relay in hashtree_config::resolve_relays(&config.nostr.relays, None) {
        push_unique(&relay);
    }
    for relay in hint_relays {
        push_unique(relay);
    }
    out
}

pub(super) fn load_self_keys() -> Result<Keys> {
    let (_self_pubkey, self_secret) = resolve_identity("self")?;
    let self_secret = self_secret.context("No secret key found. Run 'htree user <nsec>' first.")?;
    let secret_bytes = hex::decode(&self_secret).context("Invalid secret key hex")?;
    let secret = nostr::SecretKey::from_slice(&secret_bytes)
        .map_err(|e| anyhow::anyhow!("Invalid secret key: {}", e))?;
    Ok(Keys::new(secret))
}

fn format_timestamp(secs: u64) -> String {
    Timestamp::from(secs).to_human_datetime()
}

#[derive(Serialize)]
struct JsonIssueSummary {
    event_id: String,
    nevent: String,
    author_pubkey: String,
    author_npub: String,
    state: IssueState,
    subject: Option<String>,
    labels: Vec<String>,
    created_at: u64,
    url: Option<String>,
}

#[derive(Serialize)]
struct JsonIssueList {
    repo: String,
    state: &'static str,
    count: usize,
    issues: Vec<JsonIssueSummary>,
}

#[derive(Serialize)]
struct JsonComment {
    event_id: String,
    author_pubkey: String,
    author_npub: String,
    kind: u16,
    content: String,
    reply_to: String,
    created_at: u64,
}

#[derive(Serialize)]
struct JsonIssueDetail {
    event_id: String,
    nevent: String,
    author_pubkey: String,
    author_npub: String,
    state: IssueState,
    subject: Option<String>,
    content: String,
    labels: Vec<String>,
    repo_address: Option<String>,
    created_at: u64,
    url: Option<String>,
    comments: Vec<JsonComment>,
}

#[derive(Serialize)]
struct JsonPrDetail {
    event_id: String,
    nevent: String,
    author_pubkey: String,
    author_npub: String,
    state: git_remote_htree::nostr_client::PullRequestState,
    subject: Option<String>,
    content: String,
    branch: Option<String>,
    target_branch: Option<String>,
    commit_tip: Option<String>,
    clone_url: Option<String>,
    labels: Vec<String>,
    repo_address: Option<String>,
    created_at: u64,
    url: Option<String>,
    comments: Vec<JsonComment>,
}

fn map_comments(comments: Vec<ThreadComment>) -> Vec<JsonComment> {
    comments
        .into_iter()
        .map(|c| JsonComment {
            author_npub: pubkey_hex_to_npub(&c.author_pubkey),
            event_id: c.event_id,
            author_pubkey: c.author_pubkey,
            kind: c.kind,
            content: c.content,
            reply_to: c.reply_to,
            created_at: c.created_at,
        })
        .collect()
}

fn print_comments(comments: &[ThreadComment]) {
    if comments.is_empty() {
        println!("\nComments: (none)");
        return;
    }
    println!("\nComments ({}):", comments.len());
    for comment in comments {
        println!(
            "\n--- {} · {} ({}) ---",
            pubkey_hex_to_npub(&comment.author_pubkey),
            format_timestamp(comment.created_at),
            comment.event_id.get(..12).unwrap_or(&comment.event_id),
        );
        println!("{}", comment.content);
    }
}

async fn resolve_issue_event_id(
    id_input: &str,
    repo: Option<&str>,
    explicit_relays: &[String],
) -> Result<(String, Vec<String>, Option<String>)> {
    let target = parse_event_target(id_input)?;
    match target {
        EventTarget::Exact {
            event_id,
            relays: hint_relays,
        } => {
            let relays = resolve_nip34_relays(explicit_relays, &hint_relays);
            let owner_pubkey = match repo {
                Some(r) => {
                    let target = resolve_list_repo_target_input(Some(r))?;
                    let (pubkey, _) = parse_repo_target(&target)?;
                    Some(pubkey)
                }
                None => None,
            };
            Ok((event_id, relays, owner_pubkey))
        }
        EventTarget::Prefix(prefix) => {
            let repo_target = resolve_list_repo_target_input(repo)?;
            let (owner_pubkey, repo_name) = parse_repo_target(&repo_target)?;
            let relays = resolve_nip34_relays(explicit_relays, &[]);
            let issues = fetch_issues(
                &relays,
                &owner_pubkey,
                &repo_name,
                IssueStateFilter::All,
                None,
            )
            .await?;
            let resolved =
                resolve_prefix_id(issues.iter().map(|i| i.event_id.as_str()), &prefix, "issue")?;
            Ok((resolved, relays, Some(owner_pubkey)))
        }
    }
}

pub(super) async fn resolve_pr_event_id(
    id_input: &str,
    repo: Option<&str>,
    explicit_relays: &[String],
) -> Result<(String, Vec<String>, Option<String>)> {
    let target = parse_event_target(id_input)?;
    match target {
        EventTarget::Exact {
            event_id,
            relays: hint_relays,
        } => {
            let relays = resolve_nip34_relays(explicit_relays, &hint_relays);
            let owner_pubkey = match repo {
                Some(r) => {
                    let target = resolve_list_repo_target_input(Some(r))?;
                    let (pubkey, _) = parse_repo_target(&target)?;
                    Some(pubkey)
                }
                None => None,
            };
            Ok((event_id, relays, owner_pubkey))
        }
        EventTarget::Prefix(prefix) => {
            let repo_target = resolve_list_repo_target_input(repo)?;
            let (owner_pubkey, repo_name) = parse_repo_target(&repo_target)?;
            let relays = resolve_nip34_relays(explicit_relays, &[]);
            let prs = fetch_prs(
                &relays,
                &owner_pubkey,
                &repo_name,
                PullRequestStateFilter::All,
            )
            .await?;
            let resolved =
                resolve_prefix_id(prs.iter().map(|p| p.event_id.as_str()), &prefix, "PR")?;
            Ok((resolved, relays, Some(owner_pubkey)))
        }
    }
}

/// List issues for a repository.
pub(crate) async fn list_issues(
    repo: Option<&str>,
    state: IssueListState,
    label: Option<&str>,
    explicit_relays: &[String],
    json: bool,
) -> Result<()> {
    let repo_target = resolve_list_repo_target_input(repo)?;
    let (target_pubkey, repo_name) = parse_repo_target(&repo_target)?;
    let state_filter = state.to_filter();
    let relays = resolve_nip34_relays(explicit_relays, &[]);

    let issues = fetch_issues(&relays, &target_pubkey, &repo_name, state_filter, label).await?;
    let target_npub = pubkey_hex_to_npub(&target_pubkey);
    let repo_display = format!("{target_npub}/{repo_name}");

    if json {
        let items: Vec<JsonIssueSummary> = issues
            .into_iter()
            .map(|issue: IssueListItem| {
                let nevent = encode_nevent(&issue.event_id, &[]);
                let url = Some(build_git_iris_url(
                    &target_npub,
                    &repo_name,
                    "issues",
                    &nevent,
                ));
                JsonIssueSummary {
                    author_npub: pubkey_hex_to_npub(&issue.author_pubkey),
                    event_id: issue.event_id,
                    nevent,
                    author_pubkey: issue.author_pubkey,
                    state: issue.state,
                    subject: issue.subject,
                    labels: issue.labels,
                    created_at: issue.created_at,
                    url,
                }
            })
            .collect();
        let output = JsonIssueList {
            repo: repo_display,
            state: state_filter.as_str(),
            count: items.len(),
            issues: items,
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    if issues.is_empty() {
        println!("No issues found.");
        return Ok(());
    }

    println!(
        "Issues for {} (state: {})",
        repo_display,
        state_filter.as_str()
    );
    for issue in issues {
        let subject = issue.subject.as_deref().unwrap_or("(no subject)");
        let short = issue.event_id.get(..12).unwrap_or(&issue.event_id);
        let date = format_timestamp(issue.created_at);
        let labels = if issue.labels.is_empty() {
            String::new()
        } else {
            format!(" [{}]", issue.labels.join(", "))
        };
        println!(
            "[{}] {} ({}){}",
            issue.state.as_str(),
            subject,
            short,
            labels
        );
        println!(
            "  Author: {} · {}",
            pubkey_hex_to_npub(&issue.author_pubkey),
            date
        );
    }

    Ok(())
}

/// View a single issue and its comment thread.
pub(crate) async fn view_issue(
    id: &str,
    repo: Option<&str>,
    explicit_relays: &[String],
    json: bool,
) -> Result<()> {
    let (event_id, relays, owner_pubkey) =
        resolve_issue_event_id(id, repo, explicit_relays).await?;
    let Some(detail) = fetch_issue_detail(&relays, &event_id, owner_pubkey.as_deref()).await?
    else {
        anyhow::bail!("Issue '{}' not found on configured relays", id);
    };

    render_issue_detail(detail, json)
}

fn render_issue_detail(detail: IssueDetail, json: bool) -> Result<()> {
    let nevent = encode_nevent(&detail.issue.event_id, &[]);
    let url = build_url_from_repo_address(detail.issue.repo_address.as_deref(), "issues", &nevent);

    if json {
        let payload = JsonIssueDetail {
            author_npub: pubkey_hex_to_npub(&detail.issue.author_pubkey),
            event_id: detail.issue.event_id,
            nevent,
            author_pubkey: detail.issue.author_pubkey,
            state: detail.issue.state,
            subject: detail.issue.subject,
            content: detail.issue.content,
            labels: detail.issue.labels,
            repo_address: detail.issue.repo_address,
            created_at: detail.issue.created_at,
            url,
            comments: map_comments(detail.comments),
        };
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    let subject = detail.issue.subject.as_deref().unwrap_or("(no subject)");
    println!("[{}] {}", detail.issue.state.as_str(), subject);
    println!(
        "  Author: {}",
        pubkey_hex_to_npub(&detail.issue.author_pubkey)
    );
    println!("  Date:   {}", format_timestamp(detail.issue.created_at));
    println!("  Event:  {}", nevent);
    if !detail.issue.labels.is_empty() {
        println!("  Labels: {}", detail.issue.labels.join(", "));
    }
    if let Some(url) = url {
        println!("  View:   {}", url);
    }
    if !detail.issue.content.is_empty() {
        println!("\n{}", detail.issue.content);
    }
    print_comments(&detail.comments);
    Ok(())
}

/// Create a new NIP-34 issue (kind 1621).
pub(crate) async fn create_issue(
    repo: Option<&str>,
    title: &str,
    description: Option<&str>,
    labels: &[String],
    explicit_relays: &[String],
    json: bool,
) -> Result<()> {
    let title = title.trim();
    if title.is_empty() {
        anyhow::bail!("Issue title cannot be empty");
    }
    let keys = load_self_keys()?;
    let repo_target = resolve_list_repo_target_input(repo)?;
    let (target_pubkey, repo_name) = parse_repo_target(&repo_target)?;
    let relays = resolve_nip34_relays(explicit_relays, &[]);

    let event = build_issue_event(
        &keys,
        &target_pubkey,
        &repo_name,
        title,
        description.unwrap_or(""),
        labels,
    )?;
    let confirmed = publish_event_to_relays(&relays, &event).await?;
    let event_id = event.id.to_hex();
    let nevent = encode_nevent(&event_id, &confirmed);
    let target_npub = pubkey_hex_to_npub(&target_pubkey);
    let url = build_git_iris_url(&target_npub, &repo_name, "issues", &nevent);

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "event_id": event_id,
                "nevent": nevent,
                "title": title,
                "url": url,
                "confirmed_relays": confirmed,
            }))?
        );
        return Ok(());
    }

    println!("Issue created: '{}'", title);
    println!("  Event: {}", nevent);
    println!("  View:  {}", url);
    Ok(())
}

/// Comment on a NIP-34 issue (publishes NIP-22 kind 1111).
pub(crate) async fn comment_issue(
    id: &str,
    body: &str,
    repo: Option<&str>,
    explicit_relays: &[String],
    json: bool,
) -> Result<()> {
    let body = body.trim();
    if body.is_empty() {
        anyhow::bail!("Comment body cannot be empty");
    }
    let keys = load_self_keys()?;
    let (event_id, relays, owner_pubkey) =
        resolve_issue_event_id(id, repo, explicit_relays).await?;
    let Some(detail) = fetch_issue_detail(&relays, &event_id, owner_pubkey.as_deref()).await?
    else {
        anyhow::bail!("Issue '{}' not found on configured relays", id);
    };

    let event = build_comment_event(
        &keys,
        &detail.issue.event_id,
        KIND_ISSUE,
        &detail.issue.author_pubkey,
        detail.issue.repo_address.as_deref(),
        body,
    )?;
    let confirmed = publish_event_to_relays(&relays, &event).await?;
    let comment_id = event.id.to_hex();
    let nevent = encode_nevent(&comment_id, &confirmed);

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "event_id": comment_id,
                "nevent": nevent,
                "issue_id": detail.issue.event_id,
                "confirmed_relays": confirmed,
            }))?
        );
        return Ok(());
    }

    println!(
        "Comment added to issue {}",
        detail
            .issue
            .event_id
            .get(..12)
            .unwrap_or(&detail.issue.event_id)
    );
    println!("  Event: {}", nevent);
    Ok(())
}

/// Publish a NIP-34 status transition for an issue (open / resolved / closed / draft).
pub(crate) async fn set_issue_state(
    id: &str,
    new_state: IssueState,
    reason: Option<&str>,
    repo: Option<&str>,
    explicit_relays: &[String],
    json: bool,
) -> Result<()> {
    let keys = load_self_keys()?;
    let (event_id, relays, owner_pubkey) =
        resolve_issue_event_id(id, repo, explicit_relays).await?;
    let Some(detail) = fetch_issue_detail(&relays, &event_id, owner_pubkey.as_deref()).await?
    else {
        anyhow::bail!("Issue '{}' not found on configured relays", id);
    };

    let event = build_status_event(
        &keys,
        &detail.issue.event_id,
        &detail.issue.author_pubkey,
        detail.issue.repo_address.as_deref(),
        new_state.to_status_kind(),
        reason.unwrap_or(""),
    )?;
    let confirmed = publish_event_to_relays(&relays, &event).await?;
    let status_id = event.id.to_hex();
    let nevent = encode_nevent(&status_id, &confirmed);

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "event_id": status_id,
                "nevent": nevent,
                "issue_id": detail.issue.event_id,
                "state": new_state,
                "confirmed_relays": confirmed,
            }))?
        );
        return Ok(());
    }

    println!(
        "Issue {} marked {}",
        detail
            .issue
            .event_id
            .get(..12)
            .unwrap_or(&detail.issue.event_id),
        new_state.as_str()
    );
    println!("  Event: {}", nevent);
    Ok(())
}

/// View a single pull request and its comment thread.
pub(crate) async fn view_pr(
    id: &str,
    repo: Option<&str>,
    explicit_relays: &[String],
    json: bool,
) -> Result<()> {
    let (event_id, relays, owner_pubkey) = resolve_pr_event_id(id, repo, explicit_relays).await?;
    let Some(detail) = fetch_pr_detail(&relays, &event_id, owner_pubkey.as_deref()).await? else {
        anyhow::bail!("Pull request '{}' not found on configured relays", id);
    };
    render_pr_detail(detail, json)
}

fn render_pr_detail(detail: PullRequestDetail, json: bool) -> Result<()> {
    let nevent = encode_nevent(&detail.pr.event_id, &[]);
    let url = build_url_from_repo_address(detail.repo_address.as_deref(), "pulls", &nevent);

    if json {
        let payload = JsonPrDetail {
            author_npub: pubkey_hex_to_npub(&detail.pr.author_pubkey),
            event_id: detail.pr.event_id,
            nevent,
            author_pubkey: detail.pr.author_pubkey,
            state: detail.pr.state,
            subject: detail.pr.subject,
            content: detail.content,
            branch: detail.pr.branch,
            target_branch: detail.pr.target_branch,
            commit_tip: detail.pr.commit_tip,
            clone_url: detail.clone_url,
            labels: detail.labels,
            repo_address: detail.repo_address,
            created_at: detail.pr.created_at,
            url,
            comments: map_comments(detail.comments),
        };
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    let subject = detail.pr.subject.as_deref().unwrap_or("(no subject)");
    let branch = detail.pr.branch.as_deref().unwrap_or("?");
    let target_branch = detail.pr.target_branch.as_deref().unwrap_or("master");
    let commit = detail.pr.commit_tip.as_deref().unwrap_or("?");
    let commit_short = commit.get(..12).unwrap_or(commit);

    println!("[{}] {}", detail.pr.state.as_str(), subject);
    println!("  Author: {}", pubkey_hex_to_npub(&detail.pr.author_pubkey));
    println!("  Date:   {}", format_timestamp(detail.pr.created_at));
    println!("  Branch: {} -> {}", branch, target_branch);
    println!("  Commit: {}", commit_short);
    if let Some(ref clone_url) = detail.clone_url {
        println!("  Clone:  {}", clone_url);
    }
    println!("  Event:  {}", nevent);
    if !detail.labels.is_empty() {
        println!("  Labels: {}", detail.labels.join(", "));
    }
    if let Some(url) = url {
        println!("  View:   {}", url);
    }
    if !detail.content.is_empty() {
        println!("\n{}", detail.content);
    }
    print_comments(&detail.comments);
    Ok(())
}

/// Comment on a NIP-34 pull request (publishes NIP-22 kind 1111).
pub(crate) async fn comment_pr(
    id: &str,
    body: &str,
    repo: Option<&str>,
    explicit_relays: &[String],
    json: bool,
) -> Result<()> {
    let body = body.trim();
    if body.is_empty() {
        anyhow::bail!("Comment body cannot be empty");
    }
    let keys = load_self_keys()?;
    let (event_id, relays, owner_pubkey) = resolve_pr_event_id(id, repo, explicit_relays).await?;
    let Some(detail) = fetch_pr_detail(&relays, &event_id, owner_pubkey.as_deref()).await? else {
        anyhow::bail!("Pull request '{}' not found on configured relays", id);
    };

    let event = build_comment_event(
        &keys,
        &detail.pr.event_id,
        KIND_PULL_REQUEST,
        &detail.pr.author_pubkey,
        detail.repo_address.as_deref(),
        body,
    )?;
    let confirmed = publish_event_to_relays(&relays, &event).await?;
    let comment_id = event.id.to_hex();
    let nevent = encode_nevent(&comment_id, &confirmed);

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "event_id": comment_id,
                "nevent": nevent,
                "pr_id": detail.pr.event_id,
                "confirmed_relays": confirmed,
            }))?
        );
        return Ok(());
    }

    println!(
        "Comment added to PR {}",
        detail.pr.event_id.get(..12).unwrap_or(&detail.pr.event_id)
    );
    println!("  Event: {}", nevent);
    Ok(())
}

/// Helper used by `htree pr list --json` / `--relay`.
pub(super) fn format_pr_list_json(
    target_npub: &str,
    repo_name: &str,
    state: PullRequestStateFilter,
    prs: Vec<PullRequestListItem>,
) -> Result<String> {
    #[derive(Serialize)]
    struct JsonPrSummary {
        event_id: String,
        nevent: String,
        author_pubkey: String,
        author_npub: String,
        state: git_remote_htree::nostr_client::PullRequestState,
        subject: Option<String>,
        branch: Option<String>,
        target_branch: Option<String>,
        commit_tip: Option<String>,
        created_at: u64,
        url: String,
    }
    #[derive(Serialize)]
    struct JsonPrList {
        repo: String,
        state: &'static str,
        count: usize,
        pull_requests: Vec<JsonPrSummary>,
    }

    let items: Vec<JsonPrSummary> = prs
        .into_iter()
        .map(|pr| {
            let nevent = encode_nevent(&pr.event_id, &[]);
            let url = build_git_iris_url(target_npub, repo_name, "pulls", &nevent);
            JsonPrSummary {
                author_npub: pubkey_hex_to_npub(&pr.author_pubkey),
                event_id: pr.event_id,
                nevent,
                author_pubkey: pr.author_pubkey,
                state: pr.state,
                subject: pr.subject,
                branch: pr.branch,
                target_branch: pr.target_branch,
                commit_tip: pr.commit_tip,
                created_at: pr.created_at,
                url,
            }
        })
        .collect();
    let payload = JsonPrList {
        repo: format!("{target_npub}/{repo_name}"),
        state: state.as_str(),
        count: items.len(),
        pull_requests: items,
    };
    Ok(serde_json::to_string_pretty(&payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_nip34_relays_explicit_overrides_and_deduplicates() {
        let explicit = vec![
            " wss://temp.iris.to ".to_string(),
            "wss://relay.primal.net".to_string(),
            "wss://temp.iris.to".to_string(),
            "".to_string(),
        ];
        let hints = vec!["wss://relay.dreamith.to".to_string()];
        assert_eq!(
            resolve_nip34_relays(&explicit, &hints),
            vec![
                "wss://temp.iris.to".to_string(),
                "wss://relay.primal.net".to_string(),
            ]
        );
    }

    #[test]
    fn build_git_iris_url_formats_issues_and_pulls() {
        assert_eq!(
            build_git_iris_url("npub1abc", "hashtree", "issues", "nevent1xyz"),
            "https://git.iris.to/#/npub1abc/hashtree?tab=issues&id=nevent1xyz"
        );
        assert_eq!(
            build_git_iris_url("npub1abc", "hashtree", "pulls", "nevent1xyz"),
            "https://git.iris.to/#/npub1abc/hashtree?tab=pulls&id=nevent1xyz"
        );
    }
}
