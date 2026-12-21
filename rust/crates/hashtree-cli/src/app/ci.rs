//! Nostr CI (`ngit-ci`) status, inspection, manual trigger, and PR merge gate commands.

use anyhow::{Context, Result};
use git_remote_htree::nostr_client::ci::{
    build_ci_manual_trigger_event, ci_workflow_name, evaluate_ci_gate, evaluate_run_trust,
    fetch_ci_event_by_id, fetch_ci_for_commit, fetch_ci_for_pr, split_runs_by_commit,
    summarize_ci_runs, CiCheckStatus, CiFetchedBundle, CiGateEvaluation, CiInspectedEvent,
    CiJobResult, CiRunWithTrust, CiState, CiTrustAssessment, CiTrustFloor,
};
use git_remote_htree::nostr_client::nip34::{
    fetch_pr_detail, parse_event_target, parse_repo_address, publish_event_to_relays, EventTarget,
    PullRequestDetail,
};
use git_remote_htree::resolve_target_identity;
use serde::Serialize;
use std::path::Path;
use std::process::Command;

use super::collab_filter::{CollabSocialFilterOptions, SocialTrustContext};
use super::issue::{
    encode_nevent, load_self_keys, pubkey_hex_to_npub, resolve_nip34_relays, resolve_pr_event_id,
};
use super::pr::{parse_repo_target, resolve_list_repo_target_input};

fn git_resolve_commit_opt(refspec: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--verify", &format!("{refspec}^{{commit}}")])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| sha.to_ascii_lowercase())
}

fn is_commit_sha(input: &str) -> bool {
    input.len() == 40 && input.bytes().all(|b| b.is_ascii_hexdigit())
}

fn format_duration(secs: Option<u64>) -> Option<String> {
    let s = secs?;
    if s < 60 {
        return Some(format!("{s}s"));
    }
    let m = s / 60;
    let rs = s % 60;
    if m < 60 {
        return Some(if rs > 0 {
            format!("{m}m {rs}s")
        } else {
            format!("{m}m")
        });
    }
    let h = m / 60;
    let rm = m % 60;
    Some(if rm > 0 {
        format!("{h}h {rm}m")
    } else {
        format!("{h}h")
    })
}

enum ResolvedCiTarget {
    Commit {
        sha: String,
        repo: Option<(String, String)>,
        relays: Vec<String>,
    },
    Pr {
        detail: PullRequestDetail,
        repo: Option<(String, String)>,
        relays: Vec<String>,
    },
}

fn resolve_optional_repo(repo: Option<&str>) -> Result<Option<(String, String)>> {
    match repo.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let resolved = resolve_list_repo_target_input(Some(raw))?;
            Ok(Some(parse_repo_target(&resolved)?))
        }
        None => Ok(resolve_list_repo_target_input(None)
            .ok()
            .and_then(|r| parse_repo_target(&r).ok())),
    }
}

async fn resolve_ci_target(
    target: Option<&str>,
    repo: Option<&str>,
    explicit_relays: &[String],
) -> Result<ResolvedCiTarget> {
    let raw = target.map(str::trim).filter(|s| !s.is_empty());

    let Some(raw) = raw else {
        let sha = git_resolve_commit_opt("HEAD").context(
            "Could not resolve HEAD commit. Run inside a git repository or pass a commit SHA or PR ID.",
        )?;
        let resolved_repo = resolve_optional_repo(repo)?;
        let relays = resolve_nip34_relays(explicit_relays, &[]);
        return Ok(ResolvedCiTarget::Commit {
            sha,
            repo: resolved_repo,
            relays,
        });
    };

    if is_commit_sha(raw) {
        let resolved_repo = resolve_optional_repo(repo)?;
        let relays = resolve_nip34_relays(explicit_relays, &[]);
        return Ok(ResolvedCiTarget::Commit {
            sha: raw.to_ascii_lowercase(),
            repo: resolved_repo,
            relays,
        });
    }

    // Check explicit Nostr event identifiers (nevent, note, 64-char hex) before git refs.
    if let Ok(EventTarget::Exact {
        event_id,
        relays: hint_relays,
    }) = parse_event_target(raw)
    {
        let relays = resolve_nip34_relays(explicit_relays, &hint_relays);
        let explicit_repo = match repo.map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => {
                let target_repo = resolve_list_repo_target_input(Some(r))?;
                Some(parse_repo_target(&target_repo)?)
            }
            None => None,
        };
        let owner_hint = explicit_repo.as_ref().map(|(pk, _)| pk.as_str());
        let Some(detail) = fetch_pr_detail(&relays, &event_id, owner_hint).await? else {
            anyhow::bail!("Pull request '{}' not found on configured relays", raw);
        };
        let resolved_repo = explicit_repo
            .or_else(|| detail.repo_address.as_deref().and_then(parse_repo_address))
            .or_else(|| resolve_optional_repo(None).ok().flatten());
        return Ok(ResolvedCiTarget::Pr {
            detail,
            repo: resolved_repo,
            relays,
        });
    }

    // Try resolving as a local git ref (e.g. HEAD, branch, tag, short SHA).
    if let Some(sha) = git_resolve_commit_opt(raw) {
        let resolved_repo = resolve_optional_repo(repo)?;
        let relays = resolve_nip34_relays(explicit_relays, &[]);
        return Ok(ResolvedCiTarget::Commit {
            sha,
            repo: resolved_repo,
            relays,
        });
    }

    // Fall back to a NIP-34 PR hex prefix.
    if let Ok(EventTarget::Prefix(_)) = parse_event_target(raw) {
        let (event_id, relays, owner_pubkey) =
            resolve_pr_event_id(raw, repo, explicit_relays).await?;
        let Some(detail) = fetch_pr_detail(&relays, &event_id, owner_pubkey.as_deref()).await?
        else {
            anyhow::bail!("Pull request '{}' not found on configured relays", raw);
        };
        let resolved_repo = resolve_optional_repo(repo)?
            .or_else(|| detail.repo_address.as_deref().and_then(parse_repo_address));
        return Ok(ResolvedCiTarget::Pr {
            detail,
            repo: resolved_repo,
            relays,
        });
    }

    anyhow::bail!(
        "Could not resolve CI target '{}'. Expected a git commit/ref, nevent1..., note1..., or PR event ID.",
        raw
    )
}

fn attach_trust_to_bundle(
    data_dir: &Path,
    bundle: &CiFetchedBundle,
    social_filter: CollabSocialFilterOptions,
) -> (Vec<CiRunWithTrust>, SocialTrustContext) {
    let coordinator_pubkeys: Vec<String> = bundle.runs.iter().map(|r| r.pubkey.clone()).collect();
    let trust_ctx = SocialTrustContext::from_data_dir(data_dir, &coordinator_pubkeys);
    let max_distance = trust_ctx.effective_max_distance(social_filter);

    let runs = bundle
        .runs
        .iter()
        .map(|run| {
            let trust = evaluate_run_trust(
                run,
                &bundle.confirmed_maintainers,
                &bundle.repo_coords,
                &bundle.service_controls,
                &bundle.manual_triggers,
                |pk| trust_ctx.is_in_social_graph(pk, &[], max_distance),
            );
            CiRunWithTrust {
                run: run.clone(),
                trust,
            }
        })
        .collect();
    (runs, trust_ctx)
}

#[derive(Serialize)]
struct JsonCiJob {
    event_id: String,
    nevent: String,
    provider_pubkey: String,
    provider_npub: String,
    job_id: String,
    name: Option<String>,
    status: &'static str,
    exit_code: Option<i32>,
    duration_secs: Option<u64>,
    runs_on: Vec<String>,
    log_url: Option<String>,
    log_tail: String,
    artifacts: Vec<git_remote_htree::nostr_client::ci::CiArtifact>,
    outputs: Vec<git_remote_htree::nostr_client::ci::CiOutput>,
    omitted_outputs: Vec<git_remote_htree::nostr_client::ci::CiOmittedOutput>,
    created_at: u64,
}

#[derive(Serialize)]
struct JsonCiRun {
    event_id: String,
    nevent: String,
    kind: u16,
    coordinator_pubkey: String,
    coordinator_npub: String,
    workflow: String,
    workflow_path: Option<String>,
    workflow_run_id: Option<String>,
    commit_id: Option<String>,
    trigger: Option<String>,
    branch_ref: Option<String>,
    pr_root_id: Option<String>,
    status: CiCheckStatus,
    progress_status: Option<&'static str>,
    duration_secs: Option<u64>,
    queued_at: Option<u64>,
    started_at: Option<u64>,
    completed_at: Option<u64>,
    summary: String,
    trust: CiTrustAssessment,
    in_progress_jobs: Vec<String>,
    jobs: Vec<JsonCiJob>,
    created_at: u64,
}

#[derive(Serialize)]
struct JsonCiGate {
    required_trust: &'static str,
    passed: bool,
    state: CiState,
    conclusion: Option<CiCheckStatus>,
    matching_run_count: usize,
    reason: Option<String>,
}

#[derive(Serialize)]
struct JsonCiStatus {
    target_kind: &'static str,
    target: String,
    commit: Option<String>,
    repo: Option<String>,
    state: CiState,
    conclusion: Option<CiCheckStatus>,
    coverage: &'static str,
    completed_relays: Vec<String>,
    failed_relays: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gate: Option<JsonCiGate>,
    runs: Vec<JsonCiRun>,
    older_runs: Vec<JsonCiRun>,
}

fn job_to_json(job: &CiJobResult) -> JsonCiJob {
    JsonCiJob {
        nevent: encode_nevent(&job.event_id, &[]),
        provider_npub: pubkey_hex_to_npub(&job.pubkey),
        event_id: job.event_id.clone(),
        provider_pubkey: job.pubkey.clone(),
        job_id: job.job_id.clone(),
        name: job.name.clone(),
        status: job.status.as_str(),
        exit_code: job.exit_code,
        duration_secs: job.duration_secs,
        runs_on: job.runs_on.clone(),
        log_url: job.log_url.clone(),
        log_tail: job.log_tail.clone(),
        artifacts: job.artifacts.clone(),
        outputs: job.outputs.clone(),
        omitted_outputs: job.omitted_outputs.clone(),
        created_at: job.created_at,
    }
}

fn run_to_json(run: &CiRunWithTrust) -> JsonCiRun {
    JsonCiRun {
        nevent: encode_nevent(&run.run.event_id, &[]),
        coordinator_npub: pubkey_hex_to_npub(&run.run.pubkey),
        event_id: run.run.event_id.clone(),
        kind: run.run.kind,
        coordinator_pubkey: run.run.pubkey.clone(),
        workflow: ci_workflow_name(run.run.workflow_path.as_deref()).to_string(),
        workflow_path: run.run.workflow_path.clone(),
        workflow_run_id: run.run.workflow_run_id.clone(),
        commit_id: run.run.commit_id.clone(),
        trigger: run.run.trigger.clone(),
        branch_ref: run.run.branch_ref.clone(),
        pr_root_id: run.run.pr_root_id.clone(),
        status: run.run.status,
        progress_status: run.run.progress_status.map(|s| s.as_str()),
        duration_secs: run.run.duration_secs(),
        queued_at: run.run.queued_at,
        started_at: run.run.started_at,
        completed_at: run.run.completed_at,
        summary: run.run.summary.clone(),
        trust: run.trust.clone(),
        in_progress_jobs: run.run.in_progress_jobs.clone(),
        jobs: run.run.jobs.iter().map(job_to_json).collect(),
        created_at: run.run.created_at,
    }
}

fn print_run_summary(run: &CiRunWithTrust, trust_ctx: &SocialTrustContext) {
    let wf = ci_workflow_name(run.run.workflow_path.as_deref());
    let coord_npub = pubkey_hex_to_npub(&run.run.pubkey);
    let coord_display = trust_ctx.format_author(&run.run.pubkey, &coord_npub);
    let short_id = run.run.event_id.get(..12).unwrap_or(&run.run.event_id);
    let duration = format_duration(run.run.duration_secs())
        .map(|d| format!(" · {d}"))
        .unwrap_or_default();

    println!(
        "  [{}] {} [{}]{} ({})",
        run.run.status.label(),
        wf,
        run.trust.level.label(),
        duration,
        short_id,
    );
    println!("    Coordinator: {}", coord_display);
    if !run.run.jobs.is_empty() {
        let job_summary: Vec<String> = run
            .run
            .jobs
            .iter()
            .map(|j| {
                format!(
                    "{}:{}",
                    j.name.as_deref().unwrap_or(&j.job_id),
                    j.status.as_str()
                )
            })
            .collect();
        println!("    Jobs:        {}", job_summary.join(", "));
    }
    if !run.run.in_progress_jobs.is_empty() {
        println!("    Running:     {}", run.run.in_progress_jobs.join(", "));
    }
    if !run.run.summary.trim().is_empty() {
        println!("    Summary:     {}", run.run.summary.trim());
    }
    for job in &run.run.jobs {
        for artifact in &job.artifacts {
            let label = artifact
                .name
                .as_deref()
                .or(artifact.filename.as_deref())
                .unwrap_or("artifact");
            println!("    Artifact:    {} -> {}", label, artifact.url);
        }
        for output in &job.outputs {
            if output.value.starts_with("http://")
                || output.value.starts_with("https://")
                || output.value.starts_with("htree://")
            {
                println!("    Output:      {} = {}", output.name, output.value);
            }
        }
    }
}

fn print_job_detail(job: &CiJobResult, indent: &str) {
    let label = job.name.as_deref().unwrap_or(&job.job_id);
    let duration = format_duration(job.duration_secs)
        .map(|d| format!(" · {d}"))
        .unwrap_or_default();
    let exit_str = job
        .exit_code
        .map(|c| format!(" · exit {c}"))
        .unwrap_or_default();
    let short_id = job.event_id.get(..12).unwrap_or(&job.event_id);
    println!(
        "{indent}[{}] {}{}{} ({})",
        job.status.as_str(),
        label,
        duration,
        exit_str,
        short_id
    );
    println!("{indent}  Provider: {}", pubkey_hex_to_npub(&job.pubkey));
    if !job.runs_on.is_empty() {
        println!("{indent}  Runs on:  {}", job.runs_on.join(", "));
    }
    if let Some(ref url) = job.log_url {
        println!("{indent}  Logs:     {}", url);
    }
    for artifact in &job.artifacts {
        let name = artifact
            .name
            .as_deref()
            .or(artifact.filename.as_deref())
            .unwrap_or("artifact");
        println!("{indent}  Artifact: {} -> {}", name, artifact.url);
    }
    for output in &job.outputs {
        println!("{indent}  Output:   {} = {}", output.name, output.value);
    }
    for omitted in &job.omitted_outputs {
        println!("{indent}  Omitted:  {} ({})", omitted.name, omitted.reason);
    }
    if !job.log_tail.trim().is_empty() {
        println!("{indent}  Log tail:");
        for line in job.log_tail.lines().take(40) {
            println!("{indent}    {}", line);
        }
    }
}

fn print_run_inspect(run: &CiRunWithTrust, trust_ctx: &SocialTrustContext) {
    let wf = ci_workflow_name(run.run.workflow_path.as_deref());
    let coord_npub = pubkey_hex_to_npub(&run.run.pubkey);
    let coord_display = trust_ctx.format_author(&run.run.pubkey, &coord_npub);
    let duration = format_duration(run.run.duration_secs())
        .map(|d| format!(" · {d}"))
        .unwrap_or_default();

    println!(
        "[{}] {} [{}]{}",
        run.run.status.label(),
        wf,
        run.trust.level.label(),
        duration
    );
    println!("  Event:       {}", encode_nevent(&run.run.event_id, &[]));
    println!("  Coordinator: {}", coord_display);
    if let Some(ref path) = run.run.workflow_path {
        println!("  Workflow:    {}", path);
    }
    if let Some(ref commit) = run.run.commit_id {
        println!("  Commit:      {}", commit);
    }
    if let Some(ref trigger) = run.run.trigger {
        println!("  Trigger:     {}", trigger);
    }
    if let Some(ref branch_ref) = run.run.branch_ref {
        println!("  Ref:         {}", branch_ref);
    }
    if !run.run.summary.trim().is_empty() {
        println!("  Summary:     {}", run.run.summary.trim());
    }
    if !run.trust.evidence.is_empty() {
        println!("  Trust evidence:");
        for item in &run.trust.evidence {
            println!("    - {}: {}", item.summary, item.detail);
        }
    }
    if !run.run.in_progress_jobs.is_empty() {
        println!("  Running jobs: {}", run.run.in_progress_jobs.join(", "));
    }
    if run.run.jobs.is_empty() {
        println!("  Jobs: (none)");
    } else {
        println!("  Jobs ({}):", run.run.jobs.len());
        for job in &run.run.jobs {
            print_job_detail(job, "    ");
        }
    }
}

/// Show CI status for a commit, git ref, or NIP-34 PR.
pub(crate) async fn status(
    data_dir: &Path,
    target: Option<&str>,
    repo: Option<&str>,
    explicit_relays: &[String],
    require_trust: Option<CiTrustFloor>,
    social_filter: CollabSocialFilterOptions,
    json: bool,
) -> Result<()> {
    let resolved = resolve_ci_target(target, repo, explicit_relays).await?;
    let (target_kind, target_label, commit_tip, repo_display, bundle) = match resolved {
        ResolvedCiTarget::Commit { sha, repo, relays } => {
            let repo_ref = repo.as_ref().map(|(o, n)| (o.as_str(), n.as_str()));
            let bundle = fetch_ci_for_commit(&relays, &sha, repo_ref).await?;
            let repo_display = repo
                .as_ref()
                .map(|(o, n)| format!("{}/{}", pubkey_hex_to_npub(o), n));
            ("commit", sha.clone(), Some(sha), repo_display, bundle)
        }
        ResolvedCiTarget::Pr {
            detail,
            repo,
            relays,
        } => {
            let repo_ref = repo.as_ref().map(|(o, n)| (o.as_str(), n.as_str()));
            let bundle = fetch_ci_for_pr(
                &relays,
                &detail.pr.event_id,
                Some(&detail.pr.author_pubkey),
                detail.pr.commit_tip.as_deref(),
                repo_ref,
            )
            .await?;
            let commit_tip = bundle
                .latest_pr_commit
                .clone()
                .or_else(|| detail.pr.commit_tip.clone());
            let repo_display = repo
                .as_ref()
                .map(|(o, n)| format!("{}/{}", pubkey_hex_to_npub(o), n));
            (
                "pr",
                detail.pr.event_id.clone(),
                commit_tip,
                repo_display,
                bundle,
            )
        }
    };

    let (runs_with_trust, trust_ctx) = attach_trust_to_bundle(data_dir, &bundle, social_filter);
    let (current, older) = split_runs_by_commit(runs_with_trust, commit_tip.as_deref());
    let (state, conclusion) = summarize_ci_runs(&current, &older);
    let coverage = if bundle.failed_relays.is_empty() {
        "complete"
    } else {
        "partial"
    };
    let gate_eval: Option<(CiTrustFloor, CiGateEvaluation)> =
        require_trust.map(|floor| (floor, evaluate_ci_gate(&current, &older, floor)));

    if json {
        let payload = JsonCiStatus {
            target_kind,
            target: target_label,
            commit: commit_tip,
            repo: repo_display,
            state,
            conclusion,
            coverage,
            completed_relays: bundle.completed_relays,
            failed_relays: bundle.failed_relays,
            gate: gate_eval.as_ref().map(|(floor, g)| JsonCiGate {
                required_trust: floor.as_str(),
                passed: g.passed,
                state: g.state,
                conclusion: g.conclusion,
                matching_run_count: g.matching_run_count,
                reason: g.reason.clone(),
            }),
            runs: current.iter().map(run_to_json).collect(),
            older_runs: older.iter().map(run_to_json).collect(),
        };
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        let short_target = target_label.get(..12).unwrap_or(&target_label);
        let conclusion_str = conclusion
            .map(|c| format!(" ({})", c.label()))
            .unwrap_or_default();
        println!(
            "CI status for {} {}: {}{}",
            target_kind,
            short_target,
            state.as_str(),
            conclusion_str
        );
        if let Some(ref repo_disp) = repo_display {
            println!("  Repo:     {}", repo_disp);
        }
        if let Some(ref commit) = commit_tip {
            println!("  Commit:   {}", commit.get(..12).unwrap_or(commit));
        }
        println!(
            "  Coverage: {} ({} ok, {} failed relays)",
            coverage,
            bundle.completed_relays.len(),
            bundle.failed_relays.len()
        );
        if current.is_empty() {
            if older.is_empty() {
                println!("  Runs:     (none)");
            } else {
                println!(
                    "  Runs:     (none for current commit; {} on earlier commits)",
                    older.len()
                );
            }
        } else {
            println!("  Runs ({}):", current.len());
            for run in &current {
                print_run_summary(run, &trust_ctx);
            }
            if !older.is_empty() {
                println!("  Earlier commits: {} run(s)", older.len());
            }
        }
    }

    if let Some((floor, eval)) = gate_eval {
        if !eval.passed {
            let reason = eval
                .reason
                .unwrap_or_else(|| "CI trust requirement not met".to_string());
            anyhow::bail!("CI gate failed (trust >= {}): {}", floor.as_str(), reason);
        }
    }
    Ok(())
}

/// Inspect a CI event (9841/9842/39842) or full CI details for a commit / PR.
pub(crate) async fn inspect(
    data_dir: &Path,
    target: &str,
    repo: Option<&str>,
    explicit_relays: &[String],
    json: bool,
) -> Result<()> {
    let trimmed = target.trim();
    if let Ok(EventTarget::Exact {
        event_id,
        relays: hint_relays,
    }) = parse_event_target(trimmed)
    {
        let relays = resolve_nip34_relays(explicit_relays, &hint_relays);
        let explicit_repo = resolve_optional_repo(repo)?;
        let repo_ref = explicit_repo
            .as_ref()
            .map(|(o, n)| (o.as_str(), n.as_str()));
        if let Some(inspected) = fetch_ci_event_by_id(&relays, &event_id, repo_ref).await? {
            match inspected {
                CiInspectedEvent::JobResult {
                    job,
                    completed_relays,
                    failed_relays,
                } => {
                    if json {
                        let payload = serde_json::json!({
                            "kind": "job",
                            "coverage": if failed_relays.is_empty() { "complete" } else { "partial" },
                            "completed_relays": completed_relays,
                            "failed_relays": failed_relays,
                            "job": job_to_json(&job),
                        });
                        println!("{}", serde_json::to_string_pretty(&payload)?);
                    } else {
                        print_job_detail(&job, "");
                    }
                    return Ok(());
                }
                CiInspectedEvent::WorkflowRun { run: _, bundle } => {
                    let (runs_with_trust, trust_ctx) = attach_trust_to_bundle(
                        data_dir,
                        &bundle,
                        CollabSocialFilterOptions::default(),
                    );
                    if json {
                        let payload = serde_json::json!({
                            "kind": "workflow_run",
                            "coverage": if bundle.failed_relays.is_empty() { "complete" } else { "partial" },
                            "completed_relays": bundle.completed_relays,
                            "failed_relays": bundle.failed_relays,
                            "run": runs_with_trust.first().map(run_to_json),
                        });
                        println!("{}", serde_json::to_string_pretty(&payload)?);
                    } else if let Some(first) = runs_with_trust.first() {
                        print_run_inspect(first, &trust_ctx);
                    }
                    return Ok(());
                }
            }
        }
    }

    // Fall back to resolving target as a commit or PR and printing full details for its runs.
    let resolved = resolve_ci_target(Some(trimmed), repo, explicit_relays).await?;
    let (commit_tip, bundle) = match resolved {
        ResolvedCiTarget::Commit { sha, repo, relays } => {
            let repo_ref = repo.as_ref().map(|(o, n)| (o.as_str(), n.as_str()));
            let bundle = fetch_ci_for_commit(&relays, &sha, repo_ref).await?;
            (Some(sha), bundle)
        }
        ResolvedCiTarget::Pr {
            detail,
            repo,
            relays,
        } => {
            let repo_ref = repo.as_ref().map(|(o, n)| (o.as_str(), n.as_str()));
            let bundle = fetch_ci_for_pr(
                &relays,
                &detail.pr.event_id,
                Some(&detail.pr.author_pubkey),
                detail.pr.commit_tip.as_deref(),
                repo_ref,
            )
            .await?;
            let tip = bundle
                .latest_pr_commit
                .clone()
                .or_else(|| detail.pr.commit_tip.clone());
            (tip, bundle)
        }
    };

    let (runs_with_trust, trust_ctx) =
        attach_trust_to_bundle(data_dir, &bundle, CollabSocialFilterOptions::default());
    let (current, older) = split_runs_by_commit(runs_with_trust, commit_tip.as_deref());

    if json {
        let payload = serde_json::json!({
            "kind": "target",
            "commit": commit_tip,
            "coverage": if bundle.failed_relays.is_empty() { "complete" } else { "partial" },
            "completed_relays": bundle.completed_relays,
            "failed_relays": bundle.failed_relays,
            "runs": current.iter().map(run_to_json).collect::<Vec<_>>(),
            "older_runs": older.iter().map(run_to_json).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    if current.is_empty() {
        println!("No CI runs found for '{}'.", trimmed);
        return Ok(());
    }

    for (idx, run) in current.iter().enumerate() {
        if idx > 0 {
            println!();
        }
        print_run_inspect(run, &trust_ctx);
    }
    Ok(())
}

/// Publish a maintainer manual workflow trigger (kind `9840`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn trigger(
    workflow: &str,
    repo: Option<&str>,
    commit: Option<&str>,
    git_ref: Option<&str>,
    pr: Option<&str>,
    coordinator: Option<&str>,
    explicit_relays: &[String],
    json: bool,
) -> Result<()> {
    let keys = load_self_keys()?;
    let repo_target = resolve_list_repo_target_input(repo)?;
    let (owner_pubkey, repo_name) = parse_repo_target(&repo_target)?;
    let relays = resolve_nip34_relays(explicit_relays, &[]);

    let pr_root_id = match pr.map(str::trim).filter(|s| !s.is_empty()) {
        Some(pr_input) => {
            let (id, _, _) = resolve_pr_event_id(pr_input, repo, explicit_relays).await?;
            Some(id)
        }
        None => None,
    };

    let commit_sha = match commit.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) if is_commit_sha(raw) => raw.to_ascii_lowercase(),
        Some(raw) => git_resolve_commit_opt(raw)
            .with_context(|| format!("Could not resolve commit '{}'", raw))?,
        None => {
            if let Some(ref pr_id) = pr_root_id {
                let pr_detail = fetch_pr_detail(&relays, pr_id, Some(&owner_pubkey)).await?;
                pr_detail
                    .and_then(|d| d.pr.commit_tip)
                    .or_else(|| git_resolve_commit_opt("HEAD"))
                    .context("Could not determine commit SHA; pass --commit explicitly")?
            } else {
                git_resolve_commit_opt("HEAD")
                    .context("Could not resolve HEAD commit; pass --commit explicitly")?
            }
        }
    };

    let coordinator_pubkey = match coordinator.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let (pk, _) = resolve_target_identity(raw)?;
            Some(pk)
        }
        None => None,
    };

    let event = build_ci_manual_trigger_event(
        &keys,
        &owner_pubkey,
        &repo_name,
        workflow,
        &commit_sha,
        git_ref,
        pr_root_id.as_deref(),
        coordinator_pubkey.as_deref(),
    )?;
    let confirmed = publish_event_to_relays(&relays, &event).await?;
    let event_id = event.id.to_hex();
    let nevent = encode_nevent(&event_id, &confirmed);

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "event_id": event_id,
                "nevent": nevent,
                "workflow": workflow,
                "commit": commit_sha,
                "pr_root_id": pr_root_id,
                "coordinator_pubkey": coordinator_pubkey,
                "confirmed_relays": confirmed,
            }))?
        );
        return Ok(());
    }

    println!("CI workflow triggered: {}", workflow);
    println!("  Commit: {}", commit_sha.get(..12).unwrap_or(&commit_sha));
    println!("  Event:  {}", nevent);
    Ok(())
}

/// Enforce `--require-ci` / `--require-ci-trust` before `htree pr merge` publishes kind `1631`.
pub(super) async fn verify_pr_merge_ci_gate(
    data_dir: &Path,
    detail: &PullRequestDetail,
    relays: &[String],
    floor: CiTrustFloor,
) -> Result<()> {
    let repo = detail.repo_address.as_deref().and_then(parse_repo_address);
    let repo_ref = repo.as_ref().map(|(o, n)| (o.as_str(), n.as_str()));
    let bundle = fetch_ci_for_pr(
        relays,
        &detail.pr.event_id,
        Some(&detail.pr.author_pubkey),
        detail.pr.commit_tip.as_deref(),
        repo_ref,
    )
    .await?;
    let commit_tip = bundle
        .latest_pr_commit
        .clone()
        .or_else(|| detail.pr.commit_tip.clone());
    let (runs_with_trust, _) =
        attach_trust_to_bundle(data_dir, &bundle, CollabSocialFilterOptions::default());
    let (current, older) = split_runs_by_commit(runs_with_trust, commit_tip.as_deref());
    let eval = evaluate_ci_gate(&current, &older, floor);
    if !eval.passed {
        let reason = eval
            .reason
            .unwrap_or_else(|| "CI trust requirement not met".to_string());
        anyhow::bail!(
            "Refusing to merge PR {} (CI gate trust >= {}): {}",
            detail.pr.event_id.get(..12).unwrap_or(&detail.pr.event_id),
            floor.as_str(),
            reason
        );
    }
    Ok(())
}

pub(crate) async fn run(
    data_dir: &std::path::Path,
    command: super::args::CiCommands,
) -> Result<()> {
    use super::args::CiCommands;
    match command {
        CiCommands::Status {
            target,
            repo,
            relays,
            require_ci_trust,
            max_distance,
            all,
            json,
        } => {
            super::ci::status(
                data_dir,
                target.as_deref(),
                repo.as_deref(),
                &relays,
                require_ci_trust.map(|t| t.to_floor()),
                super::collab_filter::CollabSocialFilterOptions { max_distance, all },
                json,
            )
            .await?;
        }
        CiCommands::Inspect {
            target,
            repo,
            relays,
            json,
        } => {
            super::ci::inspect(data_dir, &target, repo.as_deref(), &relays, json).await?;
        }
        CiCommands::Trigger {
            workflow,
            repo,
            commit,
            git_ref,
            pr,
            coordinator,
            relays,
            json,
        } => {
            super::ci::trigger(
                &workflow,
                repo.as_deref(),
                commit.as_deref(),
                git_ref.as_deref(),
                pr.as_deref(),
                coordinator.as_deref(),
                &relays,
                json,
            )
            .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use git_remote_htree::nostr_client::ci::{
        KIND_CI_JOB_RESULT, KIND_CI_SERVICE_REQUEST, KIND_CI_WORKFLOW_RESULT,
    };
    use git_remote_htree::nostr_client::nip34::publish_event_to_relays;
    use git_remote_htree::nostr_client::{PullRequestListItem, PullRequestState};
    use nostr_sdk::prelude::*;
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    async fn spawn_local_relay() -> (String, tokio::task::JoinHandle<()>) {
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
        (url, handle)
    }

    #[tokio::test]
    async fn pr_merge_ci_gate_blocks_unverified_and_passes_after_maintainer_directed_rerun() {
        let (relay_url, handle) = spawn_local_relay().await;
        let relays = vec![relay_url];
        let temp = tempfile::tempdir().unwrap();

        let owner = Keys::generate();
        let coord = Keys::generate();
        let rogue_coord = Keys::generate();
        let contributor = Keys::generate();
        let owner_hex = owner.public_key().to_hex();
        let repo_coord = format!("30617:{owner_hex}:hashtree");
        let commit = "1234567890abcdef1234567890abcdef12345678";
        let pr_id = "a".repeat(64);

        let detail = PullRequestDetail {
            pr: PullRequestListItem {
                event_id: pr_id.clone(),
                author_pubkey: contributor.public_key().to_hex(),
                state: PullRequestState::Open,
                subject: Some("Add CI checks".to_string()),
                commit_tip: Some(commit.to_string()),
                branch: Some("feat/ci".to_string()),
                target_branch: Some("master".to_string()),
                created_at: 50,
            },
            content: String::new(),
            clone_url: None,
            labels: Vec::new(),
            repo_address: Some(repo_coord.clone()),
            comments: Vec::new(),
        };

        // 1. Rogue unverified coordinator posts success -> rejected by maintainer-directed gate,
        //    accepted only by `any`.
        let rogue_wf = EventBuilder::new(Kind::Custom(KIND_CI_WORKFLOW_RESULT), "Looks fine")
            .custom_created_at(Timestamp::from(120))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("E"), vec![pr_id.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                Tag::custom(
                    TagKind::custom("w"),
                    vec![".ngit/act/workflows/ci.yml".to_string()],
                ),
                Tag::custom(TagKind::custom("conclusion"), vec!["success".to_string()]),
                Tag::custom(TagKind::custom("started_at"), vec!["110".to_string()]),
            ])
            .sign_with_keys(&rogue_coord)
            .unwrap();
        publish_event_to_relays(&relays, &rogue_wf).await.unwrap();

        let err = verify_pr_merge_ci_gate(
            temp.path(),
            &detail,
            &relays,
            CiTrustFloor::MaintainerDirected,
        )
        .await
        .expect_err("unverified run must not satisfy maintainer-directed gate");
        assert!(format!("{err}").contains("maintainer-directed"));

        verify_pr_merge_ci_gate(temp.path(), &detail, &relays, CiTrustFloor::Any)
            .await
            .expect("any trust floor accepts unverified passing run");

        // 2. Owner requests `coord` at t=100; `coord` fails at t=150 -> gate blocks.
        let req = EventBuilder::new(Kind::Custom(KIND_CI_SERVICE_REQUEST), "")
            .custom_created_at(Timestamp::from(100))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("p"), vec![coord.public_key().to_hex()]),
            ])
            .sign_with_keys(&owner)
            .unwrap();
        publish_event_to_relays(&relays, &req).await.unwrap();

        let fail_wf = EventBuilder::new(Kind::Custom(KIND_CI_WORKFLOW_RESULT), "Failed")
            .custom_created_at(Timestamp::from(150))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("E"), vec![pr_id.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                Tag::custom(
                    TagKind::custom("w"),
                    vec![".ngit/act/workflows/ci.yml".to_string()],
                ),
                Tag::custom(TagKind::custom("conclusion"), vec!["failure".to_string()]),
                Tag::custom(TagKind::custom("started_at"), vec!["140".to_string()]),
            ])
            .sign_with_keys(&coord)
            .unwrap();
        publish_event_to_relays(&relays, &fail_wf).await.unwrap();

        let err = verify_pr_merge_ci_gate(
            temp.path(),
            &detail,
            &relays,
            CiTrustFloor::MaintainerDirected,
        )
        .await
        .expect_err("failing run must block merge");
        assert!(format!("{err}").contains("failure"));

        // 3. `coord` reruns the same workflow at t=200 and passes -> gate passes!
        let job_ev = EventBuilder::new(Kind::Custom(KIND_CI_JOB_RESULT), "ok\n")
            .custom_created_at(Timestamp::from(195))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                Tag::custom(TagKind::custom("job"), vec!["test".to_string()]),
                Tag::custom(TagKind::custom("conclusion"), vec!["success".to_string()]),
            ])
            .sign_with_keys(&coord)
            .unwrap();
        publish_event_to_relays(&relays, &job_ev).await.unwrap();

        let pass_wf = EventBuilder::new(Kind::Custom(KIND_CI_WORKFLOW_RESULT), "Passed")
            .custom_created_at(Timestamp::from(200))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("E"), vec![pr_id.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                Tag::custom(
                    TagKind::custom("w"),
                    vec![".ngit/act/workflows/ci.yml".to_string()],
                ),
                Tag::custom(TagKind::custom("conclusion"), vec!["success".to_string()]),
                Tag::custom(TagKind::custom("started_at"), vec!["180".to_string()]),
                Tag::custom(
                    TagKind::custom("q"),
                    vec![
                        job_ev.id.to_hex(),
                        String::new(),
                        coord.public_key().to_hex(),
                        "test".to_string(),
                        "success".to_string(),
                    ],
                ),
            ])
            .sign_with_keys(&coord)
            .unwrap();
        publish_event_to_relays(&relays, &pass_wf).await.unwrap();

        verify_pr_merge_ci_gate(
            temp.path(),
            &detail,
            &relays,
            CiTrustFloor::MaintainerDirected,
        )
        .await
        .expect("passing rerun should supersede earlier failure and satisfy gate");

        // Also test `status()` directly against the commit with `--require-ci-trust`.
        status(
            temp.path(),
            Some(commit),
            Some(&format!("{owner_hex}/hashtree")),
            &relays,
            Some(CiTrustFloor::MaintainerDirected),
            CollabSocialFilterOptions::default(),
            true,
        )
        .await
        .expect("status --require-ci-trust maintainer-directed should pass");

        // And `inspect()` on the workflow result event ID.
        inspect(
            temp.path(),
            &pass_wf.id.to_hex(),
            Some(&format!("{owner_hex}/hashtree")),
            &relays,
            true,
        )
        .await
        .expect("inspect workflow result event should succeed");

        handle.abort();
    }
}
