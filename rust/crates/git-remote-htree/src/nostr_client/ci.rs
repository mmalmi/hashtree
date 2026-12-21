//! Nostr CI (`ngit-ci`) event parsing, grouping, trust verification, and relay queries.
//!
//! Interoperable with the `ngit-ci` / GitWorkshop Nostr CI protocol:
//! - Kind `9840`: Manual workflow trigger (maintainer-signed)
//! - Kind `9841`: Job result (compute-provider-signed)
//! - Kind `9842`: Workflow result (coordinator-signed, quoting accepted `9841` jobs via `q` tags)
//! - Kind `39842`: Workflow progress (expiring addressable marker, `d` = run ID)
//! - Kind `9843`: Standing coordinator service request (maintainer-signed)
//! - Kind `9844`: Stop standing coordinator service request (maintainer-signed)

use anyhow::{Context, Result};
use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::nip34::{parse_repo_address, query_relays_with_status, RelayQueryReport};
use super::repo_metadata::{
    build_repo_announcement_filter, is_matching_repo_announcement, pick_latest_event,
};
use super::KIND_REPO_ANNOUNCEMENT;

pub const KIND_CI_MANUAL_TRIGGER: u16 = 9840;
pub const KIND_CI_JOB_RESULT: u16 = 9841;
pub const KIND_CI_WORKFLOW_RESULT: u16 = 9842;
pub const KIND_CI_WORKFLOW_PROGRESS: u16 = 39842;
pub const KIND_CI_SERVICE_REQUEST: u16 = 9843;
pub const KIND_CI_SERVICE_STOP: u16 = 9844;
pub const KIND_PR_UPDATE: u16 = 1619;

const DEFAULT_CI_QUERY_TIMEOUT: Duration = Duration::from_secs(4);

const WORKFLOW_ATTEMPT_CONTEXT_TAGS: &[&str] = &[
    "a", "c", "w", "o", "x", "r", "E", "K", "P", "e", "k", "p", "runner", "platform",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiConclusion {
    Success,
    Failure,
    Neutral,
    Cancelled,
    Skipped,
    TimedOut,
    StartupFailure,
}

impl CiConclusion {
    pub fn from_tag(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("success") => Self::Success,
            Some("failure") => Self::Failure,
            Some("neutral") => Self::Neutral,
            Some("cancelled") => Self::Cancelled,
            Some("skipped") => Self::Skipped,
            Some("timed_out") => Self::TimedOut,
            Some("startup_failure") => Self::StartupFailure,
            _ => Self::StartupFailure,
        }
    }

    pub fn is_known_tag(raw: &str) -> bool {
        matches!(
            raw,
            "success"
                | "failure"
                | "neutral"
                | "cancelled"
                | "skipped"
                | "timed_out"
                | "startup_failure"
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Neutral => "neutral",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::TimedOut => "timed_out",
            Self::StartupFailure => "startup_failure",
        }
    }

    pub fn to_check_status(self) -> CiCheckStatus {
        match self {
            Self::Success => CiCheckStatus::Success,
            Self::Failure => CiCheckStatus::Failure,
            Self::Neutral => CiCheckStatus::Neutral,
            Self::Cancelled => CiCheckStatus::Cancelled,
            Self::Skipped => CiCheckStatus::Skipped,
            Self::TimedOut => CiCheckStatus::TimedOut,
            Self::StartupFailure => CiCheckStatus::StartupFailure,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiCheckStatus {
    Pending,
    Success,
    Failure,
    Neutral,
    Cancelled,
    Skipped,
    TimedOut,
    StartupFailure,
}

impl CiCheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Neutral => "neutral",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::TimedOut => "timed_out",
            Self::StartupFailure => "startup_failure",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "in progress",
            Self::Success => "passed",
            Self::Failure => "failed",
            Self::Neutral => "neutral",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::TimedOut => "timed out",
            Self::StartupFailure => "startup failed",
        }
    }

    fn precedence(self) -> u8 {
        match self {
            Self::StartupFailure => 0,
            Self::TimedOut => 1,
            Self::Failure => 2,
            Self::Pending => 3,
            Self::Cancelled => 4,
            Self::Success => 5,
            Self::Neutral => 6,
            Self::Skipped => 7,
        }
    }
}

/// Roll up multiple check statuses with precedence:
/// `startup_failure > timed_out > failure > pending > cancelled > success > neutral > skipped`.
pub fn rollup_ci_statuses(
    statuses: impl IntoIterator<Item = CiCheckStatus>,
) -> Option<CiCheckStatus> {
    statuses.into_iter().min_by_key(|s| s.precedence())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiProgressStatus {
    Queued,
    InProgress,
    Concluded,
}

impl CiProgressStatus {
    pub fn from_tag(raw: Option<&str>) -> Option<Self> {
        match raw.map(str::trim) {
            Some("queued") => Some(Self::Queued),
            Some("in_progress") => Some(Self::InProgress),
            Some("concluded") => Some(Self::Concluded),
            _ => None,
        }
    }

    pub fn is_pending(self) -> bool {
        matches!(self, Self::Queued | Self::InProgress)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::InProgress => "in_progress",
            Self::Concluded => "concluded",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiState {
    Running,
    Concluded,
    Stale,
    None,
}

impl CiState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Concluded => "concluded",
            Self::Stale => "stale",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CiTrustLevel {
    MaintainerDirected,
    SeenInYourNetwork,
    NoKnownContext,
}

impl CiTrustLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MaintainerDirected => "maintainer-directed",
            Self::SeenInYourNetwork => "seen-in-your-network",
            Self::NoKnownContext => "no-known-context",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::MaintainerDirected => "maintainer-directed",
            Self::SeenInYourNetwork => "seen-in-your-network",
            Self::NoKnownContext => "unverified",
        }
    }

    pub fn meets_floor(self, floor: CiTrustFloor) -> bool {
        match floor {
            CiTrustFloor::MaintainerDirected => self == Self::MaintainerDirected,
            CiTrustFloor::Network => {
                matches!(self, Self::MaintainerDirected | Self::SeenInYourNetwork)
            }
            CiTrustFloor::Any => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CiTrustFloor {
    MaintainerDirected,
    Network,
    Any,
}

impl CiTrustFloor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MaintainerDirected => "maintainer-directed",
            Self::Network => "network",
            Self::Any => "any",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiArtifact {
    pub url: String,
    pub filename: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiOutput {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiOmittedOutput {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiJobRef {
    pub event_id: String,
    pub relay: Option<String>,
    pub pubkey: Option<String>,
    pub job_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiProvenanceRef {
    pub event_id: String,
    pub relay: Option<String>,
    pub pubkey: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiJobResult {
    pub event_id: String,
    pub pubkey: String,
    pub job_id: String,
    pub name: Option<String>,
    pub status: CiConclusion,
    pub created_at: u64,
    pub queued_at: Option<u64>,
    pub started_at: Option<u64>,
    pub duration_secs: Option<u64>,
    pub exit_code: Option<i32>,
    pub log_url: Option<String>,
    pub log_tail: String,
    pub runs_on: Vec<String>,
    pub artifacts: Vec<CiArtifact>,
    pub outputs: Vec<CiOutput>,
    pub omitted_outputs: Vec<CiOmittedOutput>,
    pub commit_id: Option<String>,
    pub workflow_path: Option<String>,
    pub repo_coords: Vec<String>,
    pub pr_root_id: Option<String>,
    pub trigger: Option<String>,
    pub allocation_ref: Option<CiProvenanceRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiWorkflowResultEvent {
    pub event_id: String,
    pub pubkey: String,
    pub status: CiConclusion,
    pub created_at: u64,
    pub queued_at: Option<u64>,
    pub started_at: Option<u64>,
    pub summary: String,
    pub repo_coords: Vec<String>,
    pub commit_id: Option<String>,
    pub workflow_path: Option<String>,
    pub trigger: Option<String>,
    pub runner: Option<String>,
    pub platform: Option<String>,
    pub branch_ref: Option<String>,
    pub workflow_run_id: Option<String>,
    pub pr_root_id: Option<String>,
    pub trigger_event_id: Option<String>,
    pub job_refs: Vec<CiJobRef>,
    pub manual_trigger_ref: Option<CiProvenanceRef>,
    pub service_request_ref: Option<CiProvenanceRef>,
    pub context_tags: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiWorkflowProgressEvent {
    pub event_id: String,
    pub pubkey: String,
    pub created_at: u64,
    pub expiration: Option<u64>,
    pub progress_status: Option<CiProgressStatus>,
    pub queue_rounds: Option<u64>,
    pub queued_at: Option<u64>,
    pub started_at: Option<u64>,
    pub in_progress_jobs: Vec<String>,
    pub conclusion: Option<CiConclusion>,
    pub repo_coords: Vec<String>,
    pub commit_id: Option<String>,
    pub workflow_path: Option<String>,
    pub trigger: Option<String>,
    pub runner: Option<String>,
    pub platform: Option<String>,
    pub branch_ref: Option<String>,
    pub workflow_run_id: Option<String>,
    pub pr_root_id: Option<String>,
    pub trigger_event_id: Option<String>,
    pub job_refs: Vec<CiJobRef>,
    pub manual_trigger_ref: Option<CiProvenanceRef>,
    pub service_request_ref: Option<CiProvenanceRef>,
    pub context_tags: Vec<Vec<String>>,
}

impl CiWorkflowProgressEvent {
    pub fn is_pending(&self) -> bool {
        self.progress_status
            .is_some_and(CiProgressStatus::is_pending)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiServiceControl {
    pub event_id: String,
    pub author_pubkey: String,
    pub coordinator_pubkey: String,
    pub repo_coord: String,
    pub is_request: bool,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiManualTrigger {
    pub event_id: String,
    pub author_pubkey: String,
    pub coordinator_pubkey: Option<String>,
    pub repo_coords: Vec<String>,
    pub commit_id: Option<String>,
    pub workflow_path: Option<String>,
    pub branch_ref: Option<String>,
    pub pr_root_id: Option<String>,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiWorkflowRun {
    pub key: String,
    pub event_id: String,
    pub kind: u16,
    pub pubkey: String,
    pub workflow_run_id: Option<String>,
    pub commit_id: Option<String>,
    pub workflow_path: Option<String>,
    pub trigger: Option<String>,
    pub runner: Option<String>,
    pub platform: Option<String>,
    pub branch_ref: Option<String>,
    pub pr_root_id: Option<String>,
    pub trigger_event_id: Option<String>,
    pub repo_coords: Vec<String>,
    pub status: CiCheckStatus,
    pub progress_status: Option<CiProgressStatus>,
    pub queue_rounds: Option<u64>,
    pub queued_at: Option<u64>,
    pub started_at: Option<u64>,
    pub completed_at: Option<u64>,
    pub expiration: Option<u64>,
    pub summary: String,
    pub jobs: Vec<CiJobResult>,
    pub in_progress_jobs: Vec<String>,
    pub manual_trigger_ref: Option<CiProvenanceRef>,
    pub service_request_ref: Option<CiProvenanceRef>,
    pub created_at: u64,
}

impl CiWorkflowRun {
    pub fn start_timestamp(&self) -> u64 {
        self.started_at
            .or(self.queued_at)
            .unwrap_or(self.created_at)
    }

    pub fn duration_secs(&self) -> Option<u64> {
        let start = self.started_at?;
        let end = self.completed_at?;
        end.checked_sub(start)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiTrustEvidence {
    pub kind: String,
    pub summary: String,
    pub detail: String,
    pub authors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiTrustAssessment {
    pub level: CiTrustLevel,
    pub evidence: Vec<CiTrustEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiRunWithTrust {
    #[serde(flatten)]
    pub run: CiWorkflowRun,
    pub trust: CiTrustAssessment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiFetchedBundle {
    pub runs: Vec<CiWorkflowRun>,
    pub service_controls: Vec<CiServiceControl>,
    pub manual_triggers: Vec<CiManualTrigger>,
    pub confirmed_maintainers: Vec<String>,
    pub repo_coords: Vec<String>,
    pub completed_relays: Vec<String>,
    pub failed_relays: Vec<String>,
    pub latest_pr_commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiGateEvaluation {
    pub passed: bool,
    pub state: CiState,
    pub conclusion: Option<CiCheckStatus>,
    pub matching_run_count: usize,
    pub reason: Option<String>,
}

fn is_hex_len(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn tag_value<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
    event.tags.iter().find_map(|tag| {
        let slice = tag.as_slice();
        (slice.len() >= 2 && slice[0].as_str() == name && !slice[1].is_empty())
            .then_some(slice[1].as_str())
    })
}

fn tag_values(event: &Event, name: &str) -> Vec<String> {
    event
        .tags
        .iter()
        .filter_map(|tag| {
            let slice = tag.as_slice();
            (slice.len() >= 2 && slice[0].as_str() == name && !slice[1].is_empty())
                .then(|| slice[1].to_string())
        })
        .collect()
}

fn parse_u64_tag(event: &Event, name: &str) -> Option<u64> {
    tag_value(event, name)?.trim().parse::<u64>().ok()
}

fn parse_i32_tag(event: &Event, name: &str) -> Option<i32> {
    tag_value(event, name)?.trim().parse::<i32>().ok()
}

fn extract_branch_ref(event: &Event) -> Option<String> {
    event.tags.iter().find_map(|tag| {
        let slice = tag.as_slice();
        (slice.len() >= 2 && slice[0].as_str() == "r" && slice[1].starts_with("refs/"))
            .then(|| slice[1].to_string())
    })
}

fn extract_workflow_run_id(event: &Event) -> Option<String> {
    if event.kind.as_u16() == KIND_CI_WORKFLOW_PROGRESS {
        return tag_value(event, "d").map(ToOwned::to_owned);
    }
    event.tags.iter().find_map(|tag| {
        let slice = tag.as_slice();
        (slice.len() >= 2
            && slice[0].as_str() == "r"
            && !slice[1].is_empty()
            && !slice[1].starts_with("refs/"))
        .then(|| slice[1].to_string())
    })
}

fn extract_job_refs(event: &Event) -> Vec<CiJobRef> {
    let mut out = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() < 2 || slice[0].as_str() != "q" {
            continue;
        }
        let event_id = slice[1].as_str();
        if !is_hex_len(event_id, 64) {
            continue;
        }
        let marker = slice.get(4).map(|s| s.as_str()).unwrap_or("");
        let conclusion = slice.get(5).map(|s| s.as_str()).unwrap_or("");
        let is_job_ref = CiConclusion::is_known_tag(conclusion)
            || !matches!(
                marker,
                "manual-trigger" | "service-request" | "job-allocation" | "allocation-key"
            );
        if !is_job_ref {
            continue;
        }
        out.push(CiJobRef {
            event_id: event_id.to_ascii_lowercase(),
            relay: slice.get(2).filter(|s| !s.is_empty()).cloned(),
            pubkey: slice
                .get(3)
                .filter(|s| is_hex_len(s, 64))
                .map(|s| s.to_ascii_lowercase()),
            job_id: slice.get(4).filter(|s| !s.is_empty()).cloned(),
        });
    }
    out
}

fn extract_marked_quote(event: &Event, wanted_marker: &str) -> Option<CiProvenanceRef> {
    event.tags.iter().find_map(|tag| {
        let slice = tag.as_slice();
        if slice.len() >= 5
            && slice[0].as_str() == "q"
            && is_hex_len(slice[1].as_str(), 64)
            && slice[4].as_str() == wanted_marker
        {
            Some(CiProvenanceRef {
                event_id: slice[1].to_ascii_lowercase(),
                relay: slice.get(2).filter(|s| !s.is_empty()).cloned(),
                pubkey: slice
                    .get(3)
                    .filter(|s| is_hex_len(s, 64))
                    .map(|s| s.to_ascii_lowercase()),
            })
        } else {
            None
        }
    })
}

fn extract_context_tags(event: &Event) -> Vec<Vec<String>> {
    let mut tags: Vec<Vec<String>> = event
        .tags
        .iter()
        .filter_map(|tag| {
            let slice = tag.as_slice();
            let name = slice.first()?.as_str();
            if WORKFLOW_ATTEMPT_CONTEXT_TAGS.contains(&name) {
                Some(slice.to_vec())
            } else {
                None
            }
        })
        .collect();
    tags.sort();
    tags
}

pub fn parse_ci_job_result(event: &Event) -> Option<CiJobResult> {
    if event.kind.as_u16() != KIND_CI_JOB_RESULT {
        return None;
    }
    let workflow_path = tag_value(event, "w").map(ToOwned::to_owned);
    let job_id = tag_value(event, "job")
        .map(ToOwned::to_owned)
        .or_else(|| workflow_path.clone())
        .unwrap_or_else(|| "(job)".to_string());
    let created_at = event.created_at.as_secs();
    let started_at = parse_u64_tag(event, "started_at");
    let duration_secs = started_at.and_then(|s| created_at.checked_sub(s));

    let runs_on = event
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some("runs_on"))
        .flat_map(|t| t.as_slice().iter().skip(1))
        .filter(|v| !v.is_empty())
        .cloned()
        .collect();

    let artifacts = event
        .tags
        .iter()
        .filter_map(|t| {
            let s = t.as_slice();
            if s.len() >= 2 && s[0] == "artifact" && !s[1].is_empty() {
                Some(CiArtifact {
                    url: s[1].clone(),
                    filename: s.get(2).filter(|v| !v.is_empty()).cloned(),
                    name: s.get(3).filter(|v| !v.is_empty()).cloned(),
                })
            } else {
                None
            }
        })
        .collect();

    let outputs = event
        .tags
        .iter()
        .filter_map(|t| {
            let s = t.as_slice();
            if s.len() >= 3 && s[0] == "output" && !s[1].is_empty() {
                Some(CiOutput {
                    name: s[1].clone(),
                    value: s[2].clone(),
                })
            } else {
                None
            }
        })
        .collect();

    let omitted_outputs = event
        .tags
        .iter()
        .filter_map(|t| {
            let s = t.as_slice();
            if s.len() >= 3
                && s[0] == "output-omitted"
                && !s[1].is_empty()
                && matches!(s[2].as_str(), "missing" | "oversized" | "unresolved")
            {
                Some(CiOmittedOutput {
                    name: s[1].clone(),
                    reason: s[2].clone(),
                })
            } else {
                None
            }
        })
        .collect();

    Some(CiJobResult {
        event_id: event.id.to_hex(),
        pubkey: event.pubkey.to_hex(),
        job_id,
        name: tag_value(event, "name").map(ToOwned::to_owned),
        status: CiConclusion::from_tag(tag_value(event, "conclusion")),
        created_at,
        queued_at: parse_u64_tag(event, "queued_at"),
        started_at,
        duration_secs,
        exit_code: parse_i32_tag(event, "exit_code"),
        log_url: tag_value(event, "logs")
            .or_else(|| tag_value(event, "log_url"))
            .map(ToOwned::to_owned),
        log_tail: event.content.clone(),
        runs_on,
        artifacts,
        outputs,
        omitted_outputs,
        commit_id: tag_value(event, "c").map(|s| s.to_ascii_lowercase()),
        workflow_path,
        repo_coords: tag_values(event, "a"),
        pr_root_id: tag_value(event, "E").map(|s| s.to_ascii_lowercase()),
        trigger: tag_value(event, "o")
            .or_else(|| tag_value(event, "x"))
            .map(ToOwned::to_owned),
        allocation_ref: extract_marked_quote(event, "job-allocation"),
    })
}

pub fn parse_ci_workflow_result(event: &Event) -> Option<CiWorkflowResultEvent> {
    if event.kind.as_u16() != KIND_CI_WORKFLOW_RESULT {
        return None;
    }
    Some(CiWorkflowResultEvent {
        event_id: event.id.to_hex(),
        pubkey: event.pubkey.to_hex(),
        status: CiConclusion::from_tag(tag_value(event, "conclusion")),
        created_at: event.created_at.as_secs(),
        queued_at: parse_u64_tag(event, "queued_at"),
        started_at: parse_u64_tag(event, "started_at"),
        summary: event.content.clone(),
        repo_coords: tag_values(event, "a"),
        commit_id: tag_value(event, "c").map(|s| s.to_ascii_lowercase()),
        workflow_path: tag_value(event, "w").map(ToOwned::to_owned),
        trigger: tag_value(event, "o")
            .or_else(|| tag_value(event, "x"))
            .map(ToOwned::to_owned),
        runner: tag_value(event, "runner").map(ToOwned::to_owned),
        platform: tag_value(event, "platform").map(ToOwned::to_owned),
        branch_ref: extract_branch_ref(event),
        workflow_run_id: extract_workflow_run_id(event),
        pr_root_id: tag_value(event, "E").map(|s| s.to_ascii_lowercase()),
        trigger_event_id: tag_value(event, "e").map(|s| s.to_ascii_lowercase()),
        job_refs: extract_job_refs(event),
        manual_trigger_ref: extract_marked_quote(event, "manual-trigger"),
        service_request_ref: extract_marked_quote(event, "service-request"),
        context_tags: extract_context_tags(event),
    })
}

pub fn parse_ci_workflow_progress(event: &Event) -> Option<CiWorkflowProgressEvent> {
    if event.kind.as_u16() != KIND_CI_WORKFLOW_PROGRESS {
        return None;
    }
    let in_progress_jobs = event
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some("in-progress"))
        .flat_map(|t| t.as_slice().iter().skip(1))
        .filter(|v| !v.is_empty())
        .cloned()
        .collect();
    Some(CiWorkflowProgressEvent {
        event_id: event.id.to_hex(),
        pubkey: event.pubkey.to_hex(),
        created_at: event.created_at.as_secs(),
        expiration: parse_u64_tag(event, "expiration"),
        progress_status: CiProgressStatus::from_tag(tag_value(event, "status")),
        queue_rounds: parse_u64_tag(event, "queue"),
        queued_at: parse_u64_tag(event, "queued_at"),
        started_at: parse_u64_tag(event, "started_at"),
        in_progress_jobs,
        conclusion: tag_value(event, "conclusion").map(|c| CiConclusion::from_tag(Some(c))),
        repo_coords: tag_values(event, "a"),
        commit_id: tag_value(event, "c").map(|s| s.to_ascii_lowercase()),
        workflow_path: tag_value(event, "w").map(ToOwned::to_owned),
        trigger: tag_value(event, "o")
            .or_else(|| tag_value(event, "x"))
            .map(ToOwned::to_owned),
        runner: tag_value(event, "runner").map(ToOwned::to_owned),
        platform: tag_value(event, "platform").map(ToOwned::to_owned),
        branch_ref: extract_branch_ref(event),
        workflow_run_id: extract_workflow_run_id(event),
        pr_root_id: tag_value(event, "E").map(|s| s.to_ascii_lowercase()),
        trigger_event_id: tag_value(event, "e").map(|s| s.to_ascii_lowercase()),
        job_refs: extract_job_refs(event),
        manual_trigger_ref: extract_marked_quote(event, "manual-trigger"),
        service_request_ref: extract_marked_quote(event, "service-request"),
        context_tags: extract_context_tags(event),
    })
}

pub fn parse_ci_service_control(event: &Event) -> Option<CiServiceControl> {
    let kind = event.kind.as_u16();
    if kind != KIND_CI_SERVICE_REQUEST && kind != KIND_CI_SERVICE_STOP {
        return None;
    }
    if !event.content.is_empty() {
        return None;
    }
    let has_forbidden = event.tags.iter().any(|t| {
        matches!(
            t.as_slice().first().map(String::as_str),
            Some("d" | "expiration")
        )
    });
    if has_forbidden {
        return None;
    }

    let a_tags: Vec<&[String]> = event
        .tags
        .iter()
        .map(Tag::as_slice)
        .filter(|s| s.first().map(String::as_str) == Some("a"))
        .collect();
    if a_tags.len() != 1 || !(a_tags[0].len() == 2 || a_tags[0].len() == 3) {
        return None;
    }
    let repo_coord = a_tags[0][1].as_str();
    let (owner_hex, repo_name) = parse_repo_address(repo_coord)?;
    let normalized_coord = format!("{KIND_REPO_ANNOUNCEMENT}:{owner_hex}:{repo_name}");

    let p_tags: Vec<&[String]> = event
        .tags
        .iter()
        .map(Tag::as_slice)
        .filter(|s| s.first().map(String::as_str) == Some("p"))
        .collect();
    if p_tags.len() != 1 || p_tags[0].len() != 2 || !is_hex_len(p_tags[0][1].as_str(), 64) {
        return None;
    }

    Some(CiServiceControl {
        event_id: event.id.to_hex(),
        author_pubkey: event.pubkey.to_hex(),
        coordinator_pubkey: p_tags[0][1].to_ascii_lowercase(),
        repo_coord: normalized_coord,
        is_request: kind == KIND_CI_SERVICE_REQUEST,
        created_at: event.created_at.as_secs(),
    })
}

pub fn parse_ci_manual_trigger(event: &Event) -> Option<CiManualTrigger> {
    if event.kind.as_u16() != KIND_CI_MANUAL_TRIGGER {
        return None;
    }
    let coordinator_pubkey = tag_value(event, "p")
        .filter(|pk| is_hex_len(pk, 64))
        .map(|pk| pk.to_ascii_lowercase());
    Some(CiManualTrigger {
        event_id: event.id.to_hex(),
        author_pubkey: event.pubkey.to_hex(),
        coordinator_pubkey,
        repo_coords: tag_values(event, "a"),
        commit_id: tag_value(event, "c").map(|s| s.to_ascii_lowercase()),
        workflow_path: tag_value(event, "w").map(ToOwned::to_owned),
        branch_ref: extract_branch_ref(event),
        pr_root_id: tag_value(event, "E").map(|s| s.to_ascii_lowercase()),
        created_at: event.created_at.as_secs(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum AttemptCorrelationKey {
    RunId(String, String),
    QueuedContext(String, u64, Vec<Vec<String>>),
}

fn attempt_key_for_result(ev: &CiWorkflowResultEvent) -> Option<AttemptCorrelationKey> {
    if let Some(ref run_id) = ev.workflow_run_id {
        return Some(AttemptCorrelationKey::RunId(
            ev.pubkey.clone(),
            run_id.clone(),
        ));
    }
    let queued_at = ev.queued_at?;
    Some(AttemptCorrelationKey::QueuedContext(
        ev.pubkey.clone(),
        queued_at,
        ev.context_tags.clone(),
    ))
}

fn attempt_key_for_progress(ev: &CiWorkflowProgressEvent) -> Option<AttemptCorrelationKey> {
    if let Some(ref run_id) = ev.workflow_run_id {
        return Some(AttemptCorrelationKey::RunId(
            ev.pubkey.clone(),
            run_id.clone(),
        ));
    }
    let queued_at = ev.queued_at?;
    Some(AttemptCorrelationKey::QueuedContext(
        ev.pubkey.clone(),
        queued_at,
        ev.context_tags.clone(),
    ))
}

/// Group `ngit-ci` events (`39842` progress, `9842` workflow results, `9841` job results)
/// into workflow run attempts sorted most-recent-first.
pub fn group_ci_workflow_runs(
    progress_events: &[CiWorkflowProgressEvent],
    result_events: &[CiWorkflowResultEvent],
    job_results: &[CiJobResult],
    now_secs: u64,
) -> Vec<CiWorkflowRun> {
    let jobs_by_id: HashMap<String, &CiJobResult> = job_results
        .iter()
        .map(|job| (job.event_id.to_ascii_lowercase(), job))
        .collect();

    let mut completed_attempt_counts: HashMap<AttemptCorrelationKey, usize> = HashMap::new();
    for result in result_events {
        if let Some(key) = attempt_key_for_result(result) {
            *completed_attempt_counts.entry(key).or_insert(0) += 1;
        }
    }

    let mut runs = Vec::new();

    for result in result_events {
        let mut latest_per_job: BTreeMap<String, CiJobResult> = BTreeMap::new();
        for job_ref in &result.job_refs {
            if let Some(&job) = jobs_by_id.get(&job_ref.event_id) {
                let key = job_ref.job_id.clone().unwrap_or_else(|| job.job_id.clone());
                let replace = latest_per_job.get(&key).is_none_or(|existing| {
                    (job.created_at, &existing.event_id) > (existing.created_at, &job.event_id)
                });
                if replace {
                    latest_per_job.insert(key, job.clone());
                }
            }
        }
        let jobs: Vec<CiJobResult> = latest_per_job.into_values().collect();
        let queued_at = result
            .queued_at
            .or_else(|| jobs.iter().filter_map(|j| j.queued_at).min());
        let started_at = result
            .started_at
            .or_else(|| jobs.iter().filter_map(|j| j.started_at).min());
        let created_at = jobs
            .iter()
            .map(|j| j.created_at)
            .fold(result.created_at, u64::max);

        runs.push(CiWorkflowRun {
            key: format!("result:{}", result.event_id),
            event_id: result.event_id.clone(),
            kind: KIND_CI_WORKFLOW_RESULT,
            pubkey: result.pubkey.clone(),
            workflow_run_id: result.workflow_run_id.clone(),
            commit_id: result.commit_id.clone(),
            workflow_path: result.workflow_path.clone(),
            trigger: result.trigger.clone(),
            runner: result.runner.clone(),
            platform: result.platform.clone(),
            branch_ref: result.branch_ref.clone(),
            pr_root_id: result.pr_root_id.clone(),
            trigger_event_id: result.trigger_event_id.clone(),
            repo_coords: result.repo_coords.clone(),
            status: result.status.to_check_status(),
            progress_status: None,
            queue_rounds: None,
            queued_at,
            started_at,
            completed_at: Some(result.created_at),
            expiration: None,
            summary: result.summary.clone(),
            jobs,
            in_progress_jobs: Vec::new(),
            manual_trigger_ref: result.manual_trigger_ref.clone(),
            service_request_ref: result.service_request_ref.clone(),
            created_at,
        });
    }

    // Deduplicate pending progress events by (pubkey, run_id) or event_id.
    let mut pending_by_key: HashMap<String, &CiWorkflowProgressEvent> = HashMap::new();
    for progress in progress_events {
        if progress.expiration.is_some_and(|exp| exp <= now_secs) || !progress.is_pending() {
            continue;
        }
        if let Some(attempt_key) = attempt_key_for_progress(progress) {
            if completed_attempt_counts.get(&attempt_key) == Some(&1) {
                continue;
            }
        }
        let key = match progress.workflow_run_id {
            Some(ref run_id) => format!("progress:{}:{}", progress.pubkey, run_id),
            None => format!("progress:{}", progress.event_id),
        };
        let replace = pending_by_key.get(&key).is_none_or(|existing| {
            (progress.created_at, &existing.event_id) > (existing.created_at, &progress.event_id)
        });
        if replace {
            pending_by_key.insert(key, progress);
        }
    }

    for (key, progress) in pending_by_key {
        let mut latest_per_job: BTreeMap<String, CiJobResult> = BTreeMap::new();
        for job_ref in &progress.job_refs {
            if let Some(&job) = jobs_by_id.get(&job_ref.event_id) {
                let job_key = job_ref.job_id.clone().unwrap_or_else(|| job.job_id.clone());
                let replace = latest_per_job.get(&job_key).is_none_or(|existing| {
                    (job.created_at, &existing.event_id) > (existing.created_at, &job.event_id)
                });
                if replace {
                    latest_per_job.insert(job_key, job.clone());
                }
            }
        }
        let jobs: Vec<CiJobResult> = latest_per_job.into_values().collect();
        let mut in_progress_jobs: Vec<String> = progress
            .in_progress_jobs
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        in_progress_jobs.sort();
        let created_at = jobs
            .iter()
            .map(|j| j.created_at)
            .fold(progress.created_at, u64::max);

        runs.push(CiWorkflowRun {
            key,
            event_id: progress.event_id.clone(),
            kind: KIND_CI_WORKFLOW_PROGRESS,
            pubkey: progress.pubkey.clone(),
            workflow_run_id: progress.workflow_run_id.clone(),
            commit_id: progress.commit_id.clone(),
            workflow_path: progress.workflow_path.clone(),
            trigger: progress.trigger.clone(),
            runner: progress.runner.clone(),
            platform: progress.platform.clone(),
            branch_ref: progress.branch_ref.clone(),
            pr_root_id: progress.pr_root_id.clone(),
            trigger_event_id: progress.trigger_event_id.clone(),
            repo_coords: progress.repo_coords.clone(),
            status: CiCheckStatus::Pending,
            progress_status: progress.progress_status,
            queue_rounds: progress.queue_rounds,
            queued_at: progress.queued_at,
            started_at: progress.started_at,
            completed_at: None,
            expiration: progress.expiration,
            summary: String::new(),
            jobs,
            in_progress_jobs,
            manual_trigger_ref: progress.manual_trigger_ref.clone(),
            service_request_ref: progress.service_request_ref.clone(),
            created_at,
        });
    }

    runs.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.event_id.cmp(&right.event_id))
    });
    runs
}

/// Split workflow runs into `(current, older)` relative to `tip_commit`.
pub fn split_runs_by_commit(
    runs: Vec<CiRunWithTrust>,
    tip_commit: Option<&str>,
) -> (Vec<CiRunWithTrust>, Vec<CiRunWithTrust>) {
    let Some(tip) = tip_commit
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty())
    else {
        return (runs, Vec::new());
    };
    let mut current = Vec::new();
    let mut older = Vec::new();
    for run in runs {
        let matches = run
            .run
            .commit_id
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(&tip));
        if matches {
            current.push(run);
        } else {
            older.push(run);
        }
    }
    (current, older)
}

fn coords_match(a: &[String], b: &[String]) -> bool {
    if a.is_empty() || b.is_empty() {
        return true;
    }
    let set: HashSet<String> = a.iter().map(|s| s.to_ascii_lowercase()).collect();
    b.iter().any(|s| set.contains(&s.to_ascii_lowercase()))
}

fn latest_standing_control_at<'a>(
    controls: &'a [CiServiceControl],
    confirmed_maintainers: &HashSet<String>,
    repo_coords: &HashSet<String>,
    coordinator_pubkey: &str,
    at_secs: u64,
) -> Option<&'a CiServiceControl> {
    let mut latest: Option<&CiServiceControl> = None;
    for control in controls {
        if !confirmed_maintainers.contains(&control.author_pubkey) {
            continue;
        }
        if control.coordinator_pubkey != coordinator_pubkey {
            continue;
        }
        if !repo_coords.is_empty()
            && !repo_coords.contains(&control.repo_coord.to_ascii_lowercase())
        {
            continue;
        }
        if control.created_at > at_secs {
            continue;
        }
        let is_newer = match latest {
            None => true,
            Some(prev) => {
                control.created_at > prev.created_at
                    || (control.created_at == prev.created_at && control.event_id < prev.event_id)
            }
        };
        if is_newer {
            latest = Some(control);
        }
    }
    latest
}

/// Evaluate trust for one workflow run using verified signed events only.
///
/// Coordinator `q` tags alone are never sufficient to grant `MaintainerDirected`;
/// the referenced `9840` manual trigger or `9843`/`9844` service control history
/// must be verified and authored by a confirmed maintainer.
pub fn evaluate_run_trust<F>(
    run: &CiWorkflowRun,
    confirmed_maintainers: &[String],
    repo_coords: &[String],
    service_controls: &[CiServiceControl],
    manual_triggers: &[CiManualTrigger],
    is_in_network: F,
) -> CiTrustAssessment
where
    F: Fn(&str) -> bool,
{
    let maintainer_set: HashSet<String> = confirmed_maintainers
        .iter()
        .map(|pk| pk.trim().to_ascii_lowercase())
        .filter(|pk| !pk.is_empty())
        .collect();
    let repo_coord_set: HashSet<String> = repo_coords
        .iter()
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .collect();
    let run_pubkey = run.pubkey.to_ascii_lowercase();
    let mut evidence = Vec::new();

    if maintainer_set.contains(&run_pubkey) {
        evidence.push(CiTrustEvidence {
            kind: "maintainer-signed".to_string(),
            summary: "Signed by a maintainer".to_string(),
            detail: "This workflow run was signed directly by a confirmed repository maintainer."
                .to_string(),
            authors: vec![run_pubkey.clone()],
        });
    }

    if let Some(ref manual_ref) = run.manual_trigger_ref {
        if let Some(trigger) = manual_triggers.iter().find(|t| {
            t.event_id == manual_ref.event_id
                && maintainer_set.contains(&t.author_pubkey)
                && t.coordinator_pubkey
                    .as_deref()
                    .is_none_or(|coord| coord == run_pubkey)
                && coords_match(&t.repo_coords, repo_coords)
                && t.commit_id
                    .as_deref()
                    .is_none_or(|c| run.commit_id.as_deref().is_none_or(|rc| rc == c))
                && t.pr_root_id
                    .as_deref()
                    .is_none_or(|pr| run.pr_root_id.as_deref().is_none_or(|rpr| rpr == pr))
        }) {
            evidence.push(CiTrustEvidence {
                kind: "manual-trigger".to_string(),
                summary: "Requested by a maintainer".to_string(),
                detail: "A confirmed repository maintainer signed a manual trigger for this run."
                    .to_string(),
                authors: vec![trigger.author_pubkey.clone()],
            });
        }
    }

    let run_start = run.start_timestamp();
    if let Some(latest_control) = latest_standing_control_at(
        service_controls,
        &maintainer_set,
        &repo_coord_set,
        &run_pubkey,
        run_start,
    ) {
        if latest_control.is_request {
            evidence.push(CiTrustEvidence {
                kind: "service-request".to_string(),
                summary: "Covered by a maintainer request".to_string(),
                detail: "A confirmed repository maintainer had an active coordinator service request when this run started."
                    .to_string(),
                authors: vec![latest_control.author_pubkey.clone()],
            });
        }
    }

    if !evidence.is_empty() {
        return CiTrustAssessment {
            level: CiTrustLevel::MaintainerDirected,
            evidence,
        };
    }

    if is_in_network(&run_pubkey) {
        evidence.push(CiTrustEvidence {
            kind: "network-signer".to_string(),
            summary: "Seen in your social graph".to_string(),
            detail: "The coordinator key is within your local follow network.".to_string(),
            authors: vec![run_pubkey],
        });
        return CiTrustAssessment {
            level: CiTrustLevel::SeenInYourNetwork,
            evidence,
        };
    }

    CiTrustAssessment {
        level: CiTrustLevel::NoKnownContext,
        evidence,
    }
}

/// Select the latest run per `(workflow_path, coordinator_pubkey)` so a rerun of a workflow
/// supersedes an earlier failed attempt on the same commit.
pub fn latest_runs_per_workflow(runs: &[CiRunWithTrust]) -> Vec<&CiRunWithTrust> {
    let mut latest: HashMap<(Option<&str>, &str), &CiRunWithTrust> = HashMap::new();
    for run in runs {
        let key = (run.run.workflow_path.as_deref(), run.run.pubkey.as_str());
        let replace = latest.get(&key).is_none_or(|existing| {
            (run.run.created_at, &existing.run.event_id)
                > (existing.run.created_at, &run.run.event_id)
        });
        if replace {
            latest.insert(key, run);
        }
    }
    let mut out: Vec<&CiRunWithTrust> = latest.into_values().collect();
    out.sort_by(|a, b| {
        b.run
            .created_at
            .cmp(&a.run.created_at)
            .then_with(|| a.run.event_id.cmp(&b.run.event_id))
    });
    out
}

/// Compute aggregate CI state and conclusion for display.
pub fn summarize_ci_runs(
    current: &[CiRunWithTrust],
    older: &[CiRunWithTrust],
) -> (CiState, Option<CiCheckStatus>) {
    if current.is_empty() {
        return if older.is_empty() {
            (CiState::None, None)
        } else {
            (CiState::Stale, None)
        };
    }
    let latest = latest_runs_per_workflow(current);
    let conclusion = rollup_ci_statuses(latest.iter().map(|r| r.run.status));
    let state = if latest
        .iter()
        .any(|r| r.run.status == CiCheckStatus::Pending)
    {
        CiState::Running
    } else {
        CiState::Concluded
    };
    (state, conclusion)
}

/// Evaluate a CI trust gate (used by `htree ci status --require-ci-trust` and `htree pr merge --require-ci`).
pub fn evaluate_ci_gate(
    current: &[CiRunWithTrust],
    older: &[CiRunWithTrust],
    floor: CiTrustFloor,
) -> CiGateEvaluation {
    let trusted: Vec<CiRunWithTrust> = current
        .iter()
        .filter(|r| r.trust.level.meets_floor(floor))
        .cloned()
        .collect();
    if trusted.is_empty() {
        let state = if older.iter().any(|r| r.trust.level.meets_floor(floor)) {
            CiState::Stale
        } else {
            CiState::None
        };
        let reason = if current.is_empty() {
            format!(
                "No CI runs found for target commit (required trust: {})",
                floor.as_str()
            )
        } else {
            format!(
                "Found {} CI run(s), but none meet required trust floor '{}'",
                current.len(),
                floor.as_str()
            )
        };
        return CiGateEvaluation {
            passed: false,
            state,
            conclusion: None,
            matching_run_count: 0,
            reason: Some(reason),
        };
    }

    let latest = latest_runs_per_workflow(&trusted);
    let conclusion = rollup_ci_statuses(latest.iter().map(|r| r.run.status));
    let any_pending = latest
        .iter()
        .any(|r| r.run.status == CiCheckStatus::Pending);
    let state = if any_pending {
        CiState::Running
    } else {
        CiState::Concluded
    };

    let passed = state == CiState::Concluded && conclusion == Some(CiCheckStatus::Success);
    let reason = if passed {
        None
    } else if any_pending {
        Some("CI is still running".to_string())
    } else {
        Some(format!(
            "CI did not pass (conclusion: {})",
            conclusion.map_or("none", CiCheckStatus::as_str)
        ))
    };

    CiGateEvaluation {
        passed,
        state,
        conclusion,
        matching_run_count: latest.len(),
        reason,
    }
}

pub fn ci_workflow_name(workflow_path: Option<&str>) -> &str {
    let Some(path) = workflow_path.filter(|p| !p.is_empty()) else {
        return "(workflow)";
    };
    let file = path.rsplit('/').next().unwrap_or(path);
    file.strip_suffix(".yml")
        .or_else(|| file.strip_suffix(".yaml"))
        .filter(|s| !s.is_empty())
        .unwrap_or(file)
}

/// Build a signed `ngit-ci` Manual Trigger event (kind `9840`).
#[allow(clippy::too_many_arguments)]
pub fn build_ci_manual_trigger_event(
    keys: &Keys,
    repo_owner_pubkey: &str,
    repo_name: &str,
    workflow_path: &str,
    commit_sha: &str,
    branch_ref: Option<&str>,
    pr_root_id: Option<&str>,
    coordinator_pubkey: Option<&str>,
) -> Result<Event> {
    let workflow_path = workflow_path.trim();
    if workflow_path.is_empty() {
        anyhow::bail!("Workflow path cannot be empty");
    }
    let commit = commit_sha.trim();
    if !is_hex_len(commit, 40) {
        anyhow::bail!(
            "Invalid commit SHA '{}': expected a 40-character hex Git commit SHA",
            commit
        );
    }
    let repo_address = format!(
        "{}:{}:{}",
        KIND_REPO_ANNOUNCEMENT,
        repo_owner_pubkey.to_ascii_lowercase(),
        repo_name
    );

    let mut tags = vec![
        Tag::custom(TagKind::custom("a"), vec![repo_address]),
        Tag::custom(TagKind::custom("c"), vec![commit.to_ascii_lowercase()]),
        Tag::custom(TagKind::custom("w"), vec![workflow_path.to_string()]),
        Tag::custom(TagKind::custom("o"), vec!["manual".to_string()]),
    ];

    if let Some(git_ref) = branch_ref.map(str::trim).filter(|s| !s.is_empty()) {
        tags.push(Tag::custom(TagKind::custom("r"), vec![git_ref.to_string()]));
    }
    if let Some(pr_id) = pr_root_id.map(str::trim).filter(|s| !s.is_empty()) {
        if !is_hex_len(pr_id, 64) {
            anyhow::bail!("Invalid PR event ID '{}': expected 64-character hex", pr_id);
        }
        let lower = pr_id.to_ascii_lowercase();
        tags.push(Tag::custom(TagKind::custom("E"), vec![lower.clone()]));
        tags.push(Tag::custom(TagKind::custom("e"), vec![lower]));
    }
    if let Some(coord) = coordinator_pubkey.map(str::trim).filter(|s| !s.is_empty()) {
        if !is_hex_len(coord, 64) {
            anyhow::bail!(
                "Invalid coordinator pubkey '{}': expected 64-character hex",
                coord
            );
        }
        tags.push(Tag::custom(
            TagKind::custom("p"),
            vec![coord.to_ascii_lowercase()],
        ));
    }

    EventBuilder::new(Kind::Custom(KIND_CI_MANUAL_TRIGGER), "")
        .tags(tags)
        .sign_with_keys(keys)
        .map_err(|e| anyhow::anyhow!("Failed to sign CI trigger event: {}", e))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn merge_relay_reports(reports: &[RelayQueryReport]) -> (Vec<String>, Vec<String>) {
    let mut completed = BTreeSet::new();
    let mut failed = BTreeSet::new();
    for report in reports {
        for r in &report.completed_relays {
            completed.insert(r.clone());
        }
        for r in &report.failed_relays {
            failed.insert(r.clone());
        }
    }
    for r in &completed {
        failed.remove(r);
    }
    (
        completed.into_iter().collect(),
        failed.into_iter().collect(),
    )
}

fn extract_maintainers_from_announcement(
    owner_pubkey: &str,
    announcement: Option<&Event>,
) -> Vec<String> {
    let mut maintainers = vec![owner_pubkey.to_ascii_lowercase()];
    if let Some(event) = announcement {
        for tag in event.tags.iter() {
            let slice = tag.as_slice();
            if slice.first().map(String::as_str) == Some("maintainers") {
                for pk in slice.iter().skip(1) {
                    let lower = pk.trim().to_ascii_lowercase();
                    if is_hex_len(&lower, 64) && !maintainers.contains(&lower) {
                        maintainers.push(lower);
                    }
                }
            }
        }
    }
    maintainers
}

fn build_repo_coords(maintainers: &[String], repo_name: &str) -> Vec<String> {
    maintainers
        .iter()
        .map(|pk| format!("{KIND_REPO_ANNOUNCEMENT}:{pk}:{repo_name}"))
        .collect()
}

fn collect_missing_referenced_ids(events: &[Event]) -> Vec<EventId> {
    let seen: HashSet<String> = events.iter().map(|e| e.id.to_hex()).collect();
    let mut missing = HashSet::new();
    for event in events {
        let kind = event.kind.as_u16();
        if kind != KIND_CI_WORKFLOW_RESULT && kind != KIND_CI_WORKFLOW_PROGRESS {
            continue;
        }
        for job_ref in extract_job_refs(event) {
            if !seen.contains(&job_ref.event_id) {
                if let Ok(id) = EventId::from_hex(&job_ref.event_id) {
                    missing.insert(id);
                }
            }
        }
        if let Some(ref manual_ref) = extract_marked_quote(event, "manual-trigger") {
            if !seen.contains(&manual_ref.event_id) {
                if let Ok(id) = EventId::from_hex(&manual_ref.event_id) {
                    missing.insert(id);
                }
            }
        }
        if let Some(ref service_ref) = extract_marked_quote(event, "service-request") {
            if !seen.contains(&service_ref.event_id) {
                if let Ok(id) = EventId::from_hex(&service_ref.event_id) {
                    missing.insert(id);
                }
            }
        }
    }
    missing.into_iter().collect()
}

fn extract_latest_pr_update_commit(
    events: &[Event],
    pr_root_id: &str,
    pr_author: Option<&str>,
    confirmed_maintainers: &[String],
) -> Option<String> {
    let allowed: HashSet<String> = confirmed_maintainers
        .iter()
        .cloned()
        .chain(pr_author.map(|a| a.to_ascii_lowercase()))
        .collect();
    let latest_update = events
        .iter()
        .filter(|e| {
            e.kind.as_u16() == KIND_PR_UPDATE
                && tag_value(e, "E").is_some_and(|root| root.eq_ignore_ascii_case(pr_root_id))
                && (allowed.is_empty() || allowed.contains(&e.pubkey.to_hex()))
        })
        .max_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| b.id.cmp(&a.id))
        })?;
    tag_value(latest_update, "c").map(|c| c.to_ascii_lowercase())
}

async fn resolve_repo_context(
    relays: &[String],
    repo: Option<(&str, &str)>,
) -> (Vec<String>, Vec<String>, Option<RelayQueryReport>) {
    let Some((owner_hex, repo_name)) = repo else {
        return (Vec::new(), Vec::new(), None);
    };
    let owner_lower = owner_hex.to_ascii_lowercase();
    let Ok(owner_pk) = PublicKey::from_hex(&owner_lower) else {
        let maintainers = vec![owner_lower];
        let coords = build_repo_coords(&maintainers, repo_name);
        return (maintainers, coords, None);
    };
    let filter = build_repo_announcement_filter(owner_pk, repo_name);
    let report = query_relays_with_status(relays, vec![filter], DEFAULT_CI_QUERY_TIMEOUT).await;
    let latest = pick_latest_event(
        report
            .events
            .iter()
            .filter(|ev| is_matching_repo_announcement(ev, owner_pk, repo_name)),
    );
    let maintainers = extract_maintainers_from_announcement(&owner_lower, latest);
    let coords = build_repo_coords(&maintainers, repo_name);
    (maintainers, coords, Some(report))
}

async fn hydrate_bundle_from_events(
    relays: &[String],
    initial_events: Vec<Event>,
    mut reports: Vec<RelayQueryReport>,
    confirmed_maintainers: Vec<String>,
    repo_coords: Vec<String>,
    filter_to_repo: bool,
    latest_pr_commit: Option<String>,
) -> CiFetchedBundle {
    let mut all_events_by_id: HashMap<EventId, Event> =
        initial_events.into_iter().map(|ev| (ev.id, ev)).collect();

    // Fetch missing quoted job results / manual triggers / service requests + standing controls.
    let mut followup_filters = Vec::new();
    let missing_ids =
        collect_missing_referenced_ids(&all_events_by_id.values().cloned().collect::<Vec<_>>());
    if !missing_ids.is_empty() {
        followup_filters.push(Filter::new().ids(missing_ids));
    }
    if !confirmed_maintainers.is_empty() && !repo_coords.is_empty() {
        let authors: Vec<PublicKey> = confirmed_maintainers
            .iter()
            .filter_map(|pk| PublicKey::from_hex(pk).ok())
            .collect();
        if !authors.is_empty() {
            followup_filters.push(
                Filter::new()
                    .kinds(vec![
                        Kind::Custom(KIND_CI_SERVICE_REQUEST),
                        Kind::Custom(KIND_CI_SERVICE_STOP),
                        Kind::Custom(KIND_CI_MANUAL_TRIGGER),
                    ])
                    .authors(authors)
                    .custom_tags(
                        SingleLetterTag::lowercase(Alphabet::A),
                        repo_coords.iter().map(String::as_str).collect::<Vec<_>>(),
                    ),
            );
        }
    }

    if !followup_filters.is_empty() {
        let report =
            query_relays_with_status(relays, followup_filters, DEFAULT_CI_QUERY_TIMEOUT).await;
        for ev in &report.events {
            all_events_by_id.insert(ev.id, ev.clone());
        }
        reports.push(report);
    }

    let mut progress_events = Vec::new();
    let mut result_events = Vec::new();
    let mut job_results = Vec::new();
    let mut service_controls = Vec::new();
    let mut manual_triggers = Vec::new();

    for event in all_events_by_id.values() {
        match event.kind.as_u16() {
            KIND_CI_JOB_RESULT => {
                if let Some(job) = parse_ci_job_result(event) {
                    job_results.push(job);
                }
            }
            KIND_CI_WORKFLOW_RESULT => {
                if let Some(result) = parse_ci_workflow_result(event) {
                    if !filter_to_repo || coords_match(&result.repo_coords, &repo_coords) {
                        result_events.push(result);
                    }
                }
            }
            KIND_CI_WORKFLOW_PROGRESS => {
                if let Some(progress) = parse_ci_workflow_progress(event) {
                    if !filter_to_repo || coords_match(&progress.repo_coords, &repo_coords) {
                        progress_events.push(progress);
                    }
                }
            }
            KIND_CI_SERVICE_REQUEST | KIND_CI_SERVICE_STOP => {
                if let Some(control) = parse_ci_service_control(event) {
                    service_controls.push(control);
                }
            }
            KIND_CI_MANUAL_TRIGGER => {
                if let Some(trigger) = parse_ci_manual_trigger(event) {
                    manual_triggers.push(trigger);
                }
            }
            _ => {}
        }
    }

    let runs = group_ci_workflow_runs(
        &progress_events,
        &result_events,
        &job_results,
        now_unix_secs(),
    );
    let (completed_relays, failed_relays) = merge_relay_reports(&reports);

    CiFetchedBundle {
        runs,
        service_controls,
        manual_triggers,
        confirmed_maintainers,
        repo_coords,
        completed_relays,
        failed_relays,
        latest_pr_commit,
    }
}

/// Fetch CI runs and trust controls for a Git commit SHA.
pub async fn fetch_ci_for_commit(
    relays: &[String],
    commit_sha: &str,
    repo: Option<(&str, &str)>,
) -> Result<CiFetchedBundle> {
    if relays.is_empty() {
        anyhow::bail!("No Nostr relays configured");
    }
    let commit_lower = commit_sha.trim().to_ascii_lowercase();
    let (maintainers, repo_coords, repo_report) = resolve_repo_context(relays, repo).await;

    let filter = Filter::new()
        .kinds(vec![
            Kind::Custom(KIND_CI_JOB_RESULT),
            Kind::Custom(KIND_CI_WORKFLOW_RESULT),
            Kind::Custom(KIND_CI_WORKFLOW_PROGRESS),
        ])
        .custom_tag(SingleLetterTag::lowercase(Alphabet::C), commit_lower);

    let ci_report = query_relays_with_status(relays, vec![filter], DEFAULT_CI_QUERY_TIMEOUT).await;
    if ci_report.completed_relays.is_empty() && ci_report.events.is_empty() {
        anyhow::bail!("Failed to query any relay ({} configured)", relays.len());
    }

    let initial_events = ci_report.events.clone();
    let mut reports = Vec::new();
    if let Some(r) = repo_report {
        reports.push(r);
    }
    reports.push(ci_report);

    Ok(hydrate_bundle_from_events(
        relays,
        initial_events,
        reports,
        maintainers,
        repo_coords,
        repo.is_some(),
        None,
    )
    .await)
}

/// Fetch CI runs and trust controls for a NIP-34 Pull Request (by root event ID, plus optional tip commit).
pub async fn fetch_ci_for_pr(
    relays: &[String],
    pr_root_id: &str,
    pr_author: Option<&str>,
    pr_tip_commit: Option<&str>,
    repo: Option<(&str, &str)>,
) -> Result<CiFetchedBundle> {
    if relays.is_empty() {
        anyhow::bail!("No Nostr relays configured");
    }
    let pr_lower = pr_root_id.trim().to_ascii_lowercase();
    let (maintainers, repo_coords, repo_report) = resolve_repo_context(relays, repo).await;

    let mut filters = vec![Filter::new()
        .kinds(vec![
            Kind::Custom(KIND_CI_JOB_RESULT),
            Kind::Custom(KIND_CI_WORKFLOW_RESULT),
            Kind::Custom(KIND_CI_WORKFLOW_PROGRESS),
            Kind::Custom(KIND_PR_UPDATE),
        ])
        .custom_tag(SingleLetterTag::uppercase(Alphabet::E), pr_lower.clone())];
    if let Some(tip) = pr_tip_commit.map(str::trim).filter(|c| !c.is_empty()) {
        filters.push(
            Filter::new()
                .kinds(vec![
                    Kind::Custom(KIND_CI_JOB_RESULT),
                    Kind::Custom(KIND_CI_WORKFLOW_RESULT),
                    Kind::Custom(KIND_CI_WORKFLOW_PROGRESS),
                ])
                .custom_tag(
                    SingleLetterTag::lowercase(Alphabet::C),
                    tip.to_ascii_lowercase(),
                ),
        );
    }

    let ci_report = query_relays_with_status(relays, filters, DEFAULT_CI_QUERY_TIMEOUT).await;
    if ci_report.completed_relays.is_empty() && ci_report.events.is_empty() {
        anyhow::bail!("Failed to query any relay ({} configured)", relays.len());
    }

    let mut initial_events = ci_report.events.clone();
    let mut reports = Vec::new();
    if let Some(r) = repo_report {
        reports.push(r);
    }
    reports.push(ci_report);

    let updated_commit =
        extract_latest_pr_update_commit(&initial_events, &pr_lower, pr_author, &maintainers);
    let latest_pr_commit = updated_commit
        .clone()
        .or_else(|| pr_tip_commit.map(|c| c.trim().to_ascii_lowercase()));

    // If a kind 1619 PR Update moved the tip to a newer commit than the PR root's `c` tag,
    // also fetch commit-tagged CI events for that latest commit.
    if let Some(ref new_commit) = updated_commit {
        if pr_tip_commit.is_none_or(|old| !old.eq_ignore_ascii_case(new_commit)) {
            let commit_filter = Filter::new()
                .kinds(vec![
                    Kind::Custom(KIND_CI_JOB_RESULT),
                    Kind::Custom(KIND_CI_WORKFLOW_RESULT),
                    Kind::Custom(KIND_CI_WORKFLOW_PROGRESS),
                ])
                .custom_tag(SingleLetterTag::lowercase(Alphabet::C), new_commit.clone());
            let commit_report =
                query_relays_with_status(relays, vec![commit_filter], DEFAULT_CI_QUERY_TIMEOUT)
                    .await;
            initial_events.extend(commit_report.events.iter().cloned());
            reports.push(commit_report);
        }
    }

    Ok(hydrate_bundle_from_events(
        relays,
        initial_events,
        reports,
        maintainers,
        repo_coords,
        repo.is_some(),
        latest_pr_commit,
    )
    .await)
}

#[derive(Debug, Clone)]
pub enum CiInspectedEvent {
    WorkflowRun {
        run: CiWorkflowRun,
        bundle: CiFetchedBundle,
    },
    JobResult {
        job: CiJobResult,
        completed_relays: Vec<String>,
        failed_relays: Vec<String>,
    },
}

/// Fetch and inspect a single CI event (`9841`, `9842`, or `39842`) by exact hex event ID.
pub async fn fetch_ci_event_by_id(
    relays: &[String],
    event_id: &str,
    repo_hint: Option<(&str, &str)>,
) -> Result<Option<CiInspectedEvent>> {
    if relays.is_empty() {
        anyhow::bail!("No Nostr relays configured");
    }
    let parsed_id =
        EventId::from_hex(event_id).with_context(|| format!("Invalid event ID '{}'", event_id))?;
    let report = query_relays_with_status(
        relays,
        vec![Filter::new().id(parsed_id)],
        DEFAULT_CI_QUERY_TIMEOUT,
    )
    .await;
    if report.completed_relays.is_empty() && report.events.is_empty() {
        anyhow::bail!("Failed to query any relay ({} configured)", relays.len());
    }
    let Some(target) = report.events.iter().find(|e| e.id == parsed_id).cloned() else {
        return Ok(None);
    };

    match target.kind.as_u16() {
        KIND_CI_JOB_RESULT => {
            let Some(job) = parse_ci_job_result(&target) else {
                return Ok(None);
            };
            Ok(Some(CiInspectedEvent::JobResult {
                job,
                completed_relays: report.completed_relays,
                failed_relays: report.failed_relays,
            }))
        }
        KIND_CI_WORKFLOW_RESULT | KIND_CI_WORKFLOW_PROGRESS => {
            let inferred_repo = repo_hint
                .map(|(o, n)| (o.to_string(), n.to_string()))
                .or_else(|| tag_value(&target, "a").and_then(parse_repo_address));
            let repo_ref = inferred_repo
                .as_ref()
                .map(|(o, n)| (o.as_str(), n.as_str()));
            let (maintainers, repo_coords, repo_report) =
                resolve_repo_context(relays, repo_ref).await;
            let mut reports = vec![report];
            if let Some(r) = repo_report {
                reports.push(r);
            }
            let bundle = hydrate_bundle_from_events(
                relays,
                vec![target],
                reports,
                maintainers,
                repo_coords,
                false,
                None,
            )
            .await;
            let Some(run) = bundle.runs.first().cloned() else {
                return Ok(None);
            };
            Ok(Some(CiInspectedEvent::WorkflowRun { run, bundle }))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nostr_client::nip34::publish_event_to_relays;
    use futures::{SinkExt, StreamExt};
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    async fn spawn_ci_relay() -> (String, Arc<Mutex<Vec<Event>>>, tokio::task::JoinHandle<()>) {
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
    fn rollup_follows_ngit_ci_precedence() {
        assert_eq!(rollup_ci_statuses([]), None);
        assert_eq!(
            rollup_ci_statuses([CiCheckStatus::Skipped, CiCheckStatus::Neutral]),
            Some(CiCheckStatus::Neutral)
        );
        assert_eq!(
            rollup_ci_statuses([CiCheckStatus::Neutral, CiCheckStatus::Success]),
            Some(CiCheckStatus::Success)
        );
        assert_eq!(
            rollup_ci_statuses([CiCheckStatus::Success, CiCheckStatus::Cancelled]),
            Some(CiCheckStatus::Cancelled)
        );
        assert_eq!(
            rollup_ci_statuses([CiCheckStatus::Cancelled, CiCheckStatus::Pending]),
            Some(CiCheckStatus::Pending)
        );
        assert_eq!(
            rollup_ci_statuses([CiCheckStatus::Pending, CiCheckStatus::Failure]),
            Some(CiCheckStatus::Failure)
        );
        assert_eq!(
            rollup_ci_statuses([CiCheckStatus::Failure, CiCheckStatus::TimedOut]),
            Some(CiCheckStatus::TimedOut)
        );
        assert_eq!(
            rollup_ci_statuses([CiCheckStatus::TimedOut, CiCheckStatus::StartupFailure]),
            Some(CiCheckStatus::StartupFailure)
        );
    }

    #[test]
    fn grouping_suppresses_completed_and_expired_progress_and_attaches_quoted_jobs() {
        let coord = Keys::generate();
        let provider = Keys::generate();
        let owner = Keys::generate();
        let repo_coord = format!("30617:{}:hashtree", owner.public_key().to_hex());
        let commit = "1111111111111111111111111111111111111111";

        let job_ev = EventBuilder::new(Kind::Custom(KIND_CI_JOB_RESULT), "test ok\n")
            .custom_created_at(Timestamp::from(1050))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                Tag::custom(
                    TagKind::custom("w"),
                    vec![".ngit/act/workflows/ci.yml".to_string()],
                ),
                Tag::custom(TagKind::custom("job"), vec!["test".to_string()]),
                Tag::custom(TagKind::custom("name"), vec!["Unit tests".to_string()]),
                Tag::custom(TagKind::custom("conclusion"), vec!["success".to_string()]),
                Tag::custom(TagKind::custom("started_at"), vec!["1010".to_string()]),
                Tag::custom(TagKind::custom("exit_code"), vec!["0".to_string()]),
                Tag::custom(
                    TagKind::custom("logs"),
                    vec!["https://blossom.example/abc.log".to_string()],
                ),
                Tag::custom(
                    TagKind::custom("artifact"),
                    vec![
                        "htree://nhash1qqs9example/dist".to_string(),
                        "dist".to_string(),
                        "preview".to_string(),
                    ],
                ),
                Tag::custom(
                    TagKind::custom("output"),
                    vec![
                        "preview_url".to_string(),
                        "htree://nhash1qqs9example".to_string(),
                    ],
                ),
            ])
            .sign_with_keys(&provider)
            .unwrap();

        let unquoted_job_ev = EventBuilder::new(Kind::Custom(KIND_CI_JOB_RESULT), "unquoted")
            .custom_created_at(Timestamp::from(1060))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                Tag::custom(TagKind::custom("job"), vec!["rogue".to_string()]),
                Tag::custom(TagKind::custom("conclusion"), vec!["failure".to_string()]),
            ])
            .sign_with_keys(&provider)
            .unwrap();

        let progress_completed_ev = EventBuilder::new(Kind::Custom(KIND_CI_WORKFLOW_PROGRESS), "")
            .custom_created_at(Timestamp::from(1010))
            .tags([
                Tag::custom(TagKind::custom("d"), vec!["run-1".to_string()]),
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                Tag::custom(
                    TagKind::custom("w"),
                    vec![".ngit/act/workflows/ci.yml".to_string()],
                ),
                Tag::custom(TagKind::custom("status"), vec!["in_progress".to_string()]),
                Tag::custom(TagKind::custom("expiration"), vec!["2000".to_string()]),
                Tag::custom(TagKind::custom("in-progress"), vec!["test".to_string()]),
            ])
            .sign_with_keys(&coord)
            .unwrap();

        let progress_expired_ev = EventBuilder::new(Kind::Custom(KIND_CI_WORKFLOW_PROGRESS), "")
            .custom_created_at(Timestamp::from(900))
            .tags([
                Tag::custom(TagKind::custom("d"), vec!["run-expired".to_string()]),
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                Tag::custom(TagKind::custom("status"), vec!["queued".to_string()]),
                Tag::custom(TagKind::custom("expiration"), vec!["950".to_string()]),
            ])
            .sign_with_keys(&coord)
            .unwrap();

        let progress_live_ev = EventBuilder::new(Kind::Custom(KIND_CI_WORKFLOW_PROGRESS), "")
            .custom_created_at(Timestamp::from(1100))
            .tags([
                Tag::custom(TagKind::custom("d"), vec!["run-live".to_string()]),
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                Tag::custom(
                    TagKind::custom("w"),
                    vec![".ngit/act/workflows/e2e.yml".to_string()],
                ),
                Tag::custom(TagKind::custom("status"), vec!["in_progress".to_string()]),
                Tag::custom(TagKind::custom("expiration"), vec!["2000".to_string()]),
                Tag::custom(TagKind::custom("in-progress"), vec!["browser".to_string()]),
            ])
            .sign_with_keys(&coord)
            .unwrap();

        let result_ev = EventBuilder::new(Kind::Custom(KIND_CI_WORKFLOW_RESULT), "All green")
            .custom_created_at(Timestamp::from(1060))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord]),
                Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                Tag::custom(
                    TagKind::custom("w"),
                    vec![".ngit/act/workflows/ci.yml".to_string()],
                ),
                Tag::custom(TagKind::custom("r"), vec!["run-1".to_string()]),
                Tag::custom(TagKind::custom("r"), vec!["refs/heads/master".to_string()]),
                Tag::custom(TagKind::custom("conclusion"), vec!["success".to_string()]),
                Tag::custom(TagKind::custom("started_at"), vec!["1010".to_string()]),
                Tag::custom(
                    TagKind::custom("q"),
                    vec![
                        job_ev.id.to_hex(),
                        String::new(),
                        provider.public_key().to_hex(),
                        "test".to_string(),
                        "success".to_string(),
                    ],
                ),
            ])
            .sign_with_keys(&coord)
            .unwrap();

        let runs = group_ci_workflow_runs(
            &[
                parse_ci_workflow_progress(&progress_completed_ev).unwrap(),
                parse_ci_workflow_progress(&progress_expired_ev).unwrap(),
                parse_ci_workflow_progress(&progress_live_ev).unwrap(),
            ],
            &[parse_ci_workflow_result(&result_ev).unwrap()],
            &[
                parse_ci_job_result(&job_ev).unwrap(),
                parse_ci_job_result(&unquoted_job_ev).unwrap(),
            ],
            1200,
        );

        assert_eq!(
            runs.len(),
            2,
            "completed and expired progress markers dropped"
        );
        assert_eq!(runs[0].status, CiCheckStatus::Pending);
        assert_eq!(runs[0].in_progress_jobs, vec!["browser"]);
        assert_eq!(runs[1].status, CiCheckStatus::Success);
        assert_eq!(runs[1].branch_ref.as_deref(), Some("refs/heads/master"));
        assert_eq!(runs[1].workflow_run_id.as_deref(), Some("run-1"));
        assert_eq!(runs[1].jobs.len(), 1, "unquoted rogue job must not attach");
        assert_eq!(runs[1].jobs[0].job_id, "test");
        assert_eq!(runs[1].jobs[0].duration_secs, Some(40));
        assert_eq!(
            runs[1].jobs[0].artifacts[0].url,
            "htree://nhash1qqs9example/dist"
        );
        assert_eq!(
            runs[1].jobs[0].outputs[0].value,
            "htree://nhash1qqs9example"
        );
    }

    #[test]
    fn trust_verification_enforces_standing_history_and_rejects_forged_quotes() {
        let maintainer = Keys::generate();
        let coord = Keys::generate();
        let stranger = Keys::generate();
        let repo_coord = format!("30617:{}:hashtree", maintainer.public_key().to_hex());
        let commit = "2222222222222222222222222222222222222222";

        // Standing request at t=100, stopped at t=300.
        let req_ev = EventBuilder::new(Kind::Custom(KIND_CI_SERVICE_REQUEST), "")
            .custom_created_at(Timestamp::from(100))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("p"), vec![coord.public_key().to_hex()]),
            ])
            .sign_with_keys(&maintainer)
            .unwrap();
        let stop_ev = EventBuilder::new(Kind::Custom(KIND_CI_SERVICE_STOP), "")
            .custom_created_at(Timestamp::from(300))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("p"), vec![coord.public_key().to_hex()]),
            ])
            .sign_with_keys(&maintainer)
            .unwrap();
        // Stranger tries to forge a service request at t=400.
        let forged_req_ev = EventBuilder::new(Kind::Custom(KIND_CI_SERVICE_REQUEST), "")
            .custom_created_at(Timestamp::from(400))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("p"), vec![coord.public_key().to_hex()]),
            ])
            .sign_with_keys(&stranger)
            .unwrap();

        let controls = vec![
            parse_ci_service_control(&req_ev).unwrap(),
            parse_ci_service_control(&stop_ev).unwrap(),
            parse_ci_service_control(&forged_req_ev).unwrap(),
        ];

        // Run started at t=200 (while standing request was active).
        let run_during = parse_ci_workflow_result(
            &EventBuilder::new(Kind::Custom(KIND_CI_WORKFLOW_RESULT), "")
                .custom_created_at(Timestamp::from(220))
                .tags([
                    Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                    Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                    Tag::custom(TagKind::custom("conclusion"), vec!["success".to_string()]),
                    Tag::custom(TagKind::custom("started_at"), vec!["200".to_string()]),
                ])
                .sign_with_keys(&coord)
                .unwrap(),
        )
        .unwrap();

        // Run started at t=500 (after stop), falsely quoting an unverified manual-trigger ID.
        let fake_trigger_id = "f".repeat(64);
        let run_after_stop = parse_ci_workflow_result(
            &EventBuilder::new(Kind::Custom(KIND_CI_WORKFLOW_RESULT), "")
                .custom_created_at(Timestamp::from(520))
                .tags([
                    Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                    Tag::custom(TagKind::custom("c"), vec![commit.to_string()]),
                    Tag::custom(TagKind::custom("conclusion"), vec!["success".to_string()]),
                    Tag::custom(TagKind::custom("started_at"), vec!["500".to_string()]),
                    Tag::custom(
                        TagKind::custom("q"),
                        vec![
                            fake_trigger_id,
                            String::new(),
                            maintainer.public_key().to_hex(),
                            "manual-trigger".to_string(),
                        ],
                    ),
                ])
                .sign_with_keys(&coord)
                .unwrap(),
        )
        .unwrap();

        let grouped = group_ci_workflow_runs(&[], &[run_during, run_after_stop], &[], 600);
        let maintainers = vec![maintainer.public_key().to_hex()];
        let coords = vec![repo_coord];

        // grouped[0] is t=520 (after stop), grouped[1] is t=220 (during active request)
        let after_trust =
            evaluate_run_trust(&grouped[0], &maintainers, &coords, &controls, &[], |_| {
                false
            });
        assert_eq!(after_trust.level, CiTrustLevel::NoKnownContext);

        let during_trust =
            evaluate_run_trust(&grouped[1], &maintainers, &coords, &controls, &[], |_| {
                false
            });
        assert_eq!(during_trust.level, CiTrustLevel::MaintainerDirected);

        // Network fallback when coordinator is followed.
        let network_trust =
            evaluate_run_trust(&grouped[0], &maintainers, &coords, &controls, &[], |_| true);
        assert_eq!(network_trust.level, CiTrustLevel::SeenInYourNetwork);
    }

    #[tokio::test]
    async fn fetch_ci_for_pr_and_commit_and_inspect_roundtrip_over_local_relay() {
        let (relay_url, _store, handle) = spawn_ci_relay().await;
        let relays = vec![relay_url];
        let owner = Keys::generate();
        let coord = Keys::generate();
        let provider = Keys::generate();
        let contributor = Keys::generate();
        let owner_hex = owner.public_key().to_hex();
        let repo_coord = format!("30617:{owner_hex}:hashtree");
        let commit_v1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let commit_v2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        // Publish standing service request by owner for coordinator.
        let service_req = EventBuilder::new(Kind::Custom(KIND_CI_SERVICE_REQUEST), "")
            .custom_created_at(Timestamp::from(100))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("p"), vec![coord.public_key().to_hex()]),
            ])
            .sign_with_keys(&owner)
            .unwrap();
        publish_event_to_relays(&relays, &service_req)
            .await
            .unwrap();

        let pr_root_id = "9".repeat(64);
        // PR Update moves tip to commit_v2.
        let pr_update = EventBuilder::new(Kind::Custom(KIND_PR_UPDATE), "")
            .custom_created_at(Timestamp::from(150))
            .tags([
                Tag::custom(TagKind::custom("E"), vec![pr_root_id.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit_v2.to_string()]),
            ])
            .sign_with_keys(&contributor)
            .unwrap();
        publish_event_to_relays(&relays, &pr_update).await.unwrap();

        // Job result (without #E tag, only quoted by 9842 -> tests 2nd-pass hydration!)
        let job_ev = EventBuilder::new(Kind::Custom(KIND_CI_JOB_RESULT), "cargo test passed")
            .custom_created_at(Timestamp::from(210))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit_v2.to_string()]),
                Tag::custom(
                    TagKind::custom("w"),
                    vec![".ngit/act/workflows/ci.yml".to_string()],
                ),
                Tag::custom(TagKind::custom("job"), vec!["rust".to_string()]),
                Tag::custom(TagKind::custom("conclusion"), vec!["success".to_string()]),
                Tag::custom(TagKind::custom("started_at"), vec!["200".to_string()]),
            ])
            .sign_with_keys(&provider)
            .unwrap();
        publish_event_to_relays(&relays, &job_ev).await.unwrap();

        // Workflow result for commit_v2 quoting job_ev.
        let wf_ev = EventBuilder::new(Kind::Custom(KIND_CI_WORKFLOW_RESULT), "Passed")
            .custom_created_at(Timestamp::from(215))
            .tags([
                Tag::custom(TagKind::custom("a"), vec![repo_coord.clone()]),
                Tag::custom(TagKind::custom("E"), vec![pr_root_id.clone()]),
                Tag::custom(TagKind::custom("c"), vec![commit_v2.to_string()]),
                Tag::custom(
                    TagKind::custom("w"),
                    vec![".ngit/act/workflows/ci.yml".to_string()],
                ),
                Tag::custom(TagKind::custom("conclusion"), vec!["success".to_string()]),
                Tag::custom(TagKind::custom("started_at"), vec!["200".to_string()]),
                Tag::custom(
                    TagKind::custom("q"),
                    vec![
                        job_ev.id.to_hex(),
                        String::new(),
                        provider.public_key().to_hex(),
                        "rust".to_string(),
                        "success".to_string(),
                    ],
                ),
            ])
            .sign_with_keys(&coord)
            .unwrap();
        publish_event_to_relays(&relays, &wf_ev).await.unwrap();

        let bundle = fetch_ci_for_pr(
            &relays,
            &pr_root_id,
            Some(&contributor.public_key().to_hex()),
            Some(commit_v1),
            Some((&owner_hex, "hashtree")),
        )
        .await
        .unwrap();

        assert_eq!(bundle.latest_pr_commit.as_deref(), Some(commit_v2));
        assert_eq!(bundle.runs.len(), 1);
        assert_eq!(bundle.runs[0].jobs.len(), 1);
        assert_eq!(bundle.runs[0].jobs[0].job_id, "rust");

        let trusted_runs: Vec<CiRunWithTrust> = bundle
            .runs
            .iter()
            .map(|r| CiRunWithTrust {
                trust: evaluate_run_trust(
                    r,
                    &bundle.confirmed_maintainers,
                    &bundle.repo_coords,
                    &bundle.service_controls,
                    &bundle.manual_triggers,
                    |_| false,
                ),
                run: r.clone(),
            })
            .collect();
        let (current, older) =
            split_runs_by_commit(trusted_runs, bundle.latest_pr_commit.as_deref());
        let gate = evaluate_ci_gate(&current, &older, CiTrustFloor::MaintainerDirected);
        assert!(gate.passed);
        assert_eq!(gate.state, CiState::Concluded);
        assert_eq!(gate.conclusion, Some(CiCheckStatus::Success));

        // Inspect by workflow result event ID.
        let inspected = fetch_ci_event_by_id(&relays, &wf_ev.id.to_hex(), None)
            .await
            .unwrap()
            .expect("must find workflow result");
        match inspected {
            CiInspectedEvent::WorkflowRun { run, .. } => {
                assert_eq!(run.jobs.len(), 1);
                assert_eq!(run.jobs[0].log_tail, "cargo test passed");
            }
            other => panic!("expected WorkflowRun, got {:?}", other),
        }

        // Inspect by job event ID.
        let inspected_job = fetch_ci_event_by_id(&relays, &job_ev.id.to_hex(), None)
            .await
            .unwrap()
            .expect("must find job result");
        match inspected_job {
            CiInspectedEvent::JobResult { job, .. } => {
                assert_eq!(job.job_id, "rust");
            }
            other => panic!("expected JobResult, got {:?}", other),
        }

        // Manual trigger builder check.
        let trigger = build_ci_manual_trigger_event(
            &owner,
            &owner_hex,
            "hashtree",
            ".ngit/act/workflows/ci.yml",
            commit_v2,
            Some("refs/heads/master"),
            Some(&pr_root_id),
            Some(&coord.public_key().to_hex()),
        )
        .unwrap();
        let parsed_trigger = parse_ci_manual_trigger(&trigger).unwrap();
        assert_eq!(parsed_trigger.commit_id.as_deref(), Some(commit_v2));
        assert_eq!(
            parsed_trigger.pr_root_id.as_deref(),
            Some(pr_root_id.as_str())
        );
        assert_eq!(
            parsed_trigger.coordinator_pubkey.as_deref(),
            Some(coord.public_key().to_hex().as_str())
        );

        handle.abort();
    }
}
