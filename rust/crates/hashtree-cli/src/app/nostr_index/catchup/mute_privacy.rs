//! The writer retains only a private minimum version for withdrawn mute lists.
use anyhow::{ensure, Context, Result};
use hashtree_cli::HashtreeStore;
use hashtree_nostr::StoredNostrEvent;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use super::{coverage, persist_json_atomic};

#[derive(Serialize, Deserialize)]
struct Head {
    id: String,
    created_at: u64,
}

impl Head {
    fn outranks(&self, event: &StoredNostrEvent) -> bool {
        self.created_at > event.created_at
            || (self.created_at == event.created_at && self.id <= event.id)
    }
}

pub(super) fn is_witness(event: &StoredNostrEvent) -> bool {
    event.kind == 10_000
        && !event.content.is_empty()
        && !event.tags.iter().any(|tag| {
            matches!(
                tag.first().map(String::as_str),
                Some("h" | "private" | "encrypted" | "-")
            )
        })
}

fn path(directory: &Path, author: &str) -> Result<PathBuf> {
    ensure!(coverage::is_sha(author), "invalid private mute author");
    Ok(directory.join("mute-watermarks").join(author))
}

fn head(file: &Path) -> Result<Option<Head>> {
    match std::fs::symlink_metadata(file) {
        Ok(_) => {
            let result: Head = serde_json::from_slice(&coverage::read_bounded(file, 1024)?)?;
            ensure!(
                coverage::is_sha(&result.id),
                "invalid private mute watermark"
            );
            Ok(Some(result))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("read private mute watermark"),
    }
}

pub(super) fn remember(
    store: &HashtreeStore,
    directory: &Path,
    event: &StoredNostrEvent,
) -> Result<()> {
    let file = path(directory, &event.pubkey)?;
    if head(&file)?.is_some_and(|prior| prior.outranks(event)) {
        return Ok(());
    }
    let value = Head {
        id: event.id.clone(),
        created_at: event.created_at,
    };
    super::super::create_dir_all_durable(file.parent().context("private watermark path")?)?;
    store.admit_checkpoint_write(&file, 1024)?;
    persist_json_atomic(&file, &value, "private mute watermark")
}

pub(super) fn filter_history(directory: &Path, events: &mut Vec<StoredNostrEvent>) -> Result<()> {
    let Some(author) = events
        .iter()
        .find(|event| event.kind == 10_000)
        .map(|event| &event.pubkey)
    else {
        return Ok(());
    };
    let restriction = head(&path(directory, author)?)?;
    events.retain(|event| {
        event.kind != 10_000
            || (event.content.is_empty()
                && !restriction
                    .as_ref()
                    .is_some_and(|head| head.outranks(event)))
    });
    Ok(())
}
