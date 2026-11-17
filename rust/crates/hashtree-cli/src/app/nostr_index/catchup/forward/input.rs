use anyhow::{ensure, Context, Result};
use hashtree_nostr::{catchup::CatchupState, StoredNostrEvent, VerifiedStoredNostrEvent};
use serde::Deserialize;
use std::collections::BTreeSet;

use super::super::coverage;

pub(super) const MAX_BATCH: usize = 4 * 1024 * 1024;
pub(super) const KINDS: [u32; 11] = [
    5, 21, 22, 7368, 30402, 30405, 30406, 31555, 34235, 34236, 38383,
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Batch {
    format: String,
    config_sha256: String,
    since: u64,
    events: Vec<serde_json::Value>,
}

pub(super) fn validate(
    bytes: &[u8],
    batch_sha: &str,
    config_sha: &str,
    since: u64,
) -> Result<Vec<StoredNostrEvent>> {
    ensure!(
        bytes.len() <= MAX_BATCH
            && since > 0
            && coverage::is_sha(batch_sha)
            && coverage::is_sha(config_sha),
        "invalid forward batch bounds or digest"
    );
    ensure!(
        coverage::sha(bytes) == batch_sha,
        "forward batch byte digest mismatch"
    );
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    ensure!(
        coverage::canonical(&value)?.as_bytes() == bytes,
        "forward batch must be canonical compact JSON without newline"
    );
    let batch: Batch = serde_json::from_value(value)?;
    ensure!(
        batch.format == "iris-social/archive-forward-batch@1"
            && batch.config_sha256 == config_sha
            && batch.since == since,
        "forward batch configuration differs"
    );
    ensure!(
        !batch.events.is_empty() && batch.events.len() <= 32,
        "forward batch needs 1..32 events"
    );
    let latest = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        .saturating_add(60);
    let mut ids = BTreeSet::new();
    batch
        .events
        .into_iter()
        .map(|value| {
            ensure!(
                coverage::canonical(&value)?.len() <= 128 * 1024,
                "forward event exceeds 128 KiB"
            );
            let event: StoredNostrEvent = serde_json::from_value(value.clone())?;
            ensure!(
                serde_json::to_value(&event)? == value,
                "forward event has unknown or noncanonical fields"
            );
            ensure!(
                KINDS.contains(&event.kind)
                    && event.created_at >= since
                    && event.created_at <= latest,
                "forward event outside kind or time policy"
            );
            ensure!(
                ids.insert(event.id.clone()),
                "duplicate forward batch event ID"
            );
            let verified = VerifiedStoredNostrEvent::try_from(event.clone())
                .context("verify forward event ID and signature")?;
            ensure!(
                verified.as_stored() == &event,
                "noncanonical forward signed event"
            );
            Ok(event)
        })
        .collect()
}

pub(super) fn authors(bytes: &[u8], state: &CatchupState) -> Result<Vec<String>> {
    ensure!(
        bytes.len() <= 64 * 1024 * 1024 && coverage::sha(bytes) == state.policy.authors_sha256,
        "forward historical authors digest differs"
    );
    let authors = std::str::from_utf8(bytes)?
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut unique = BTreeSet::new();
    ensure!(
        authors.len() == state.policy.author_count
            && authors
                .iter()
                .all(|author| coverage::is_sha(author) && unique.insert(author)),
        "forward historical authors differ"
    );
    // Validate the saved state without preparing a new pass or changing policy.
    let checked = CatchupState::prepare(
        Some(state.clone()),
        state.policy.clone(),
        Some(state.pass_until),
        state.pass_until,
    )?;
    ensure!(checked == *state, "invalid forward historical checkpoint");
    Ok(authors)
}
