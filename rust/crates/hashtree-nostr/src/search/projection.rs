//! Nostr search event verification (libsecp256k1), usefulness filters, author quotas, and deletion extraction.

use std::sync::OnceLock;

use hashtree_index::routed::PACKED_PAGE_MAX_VALUE_BYTES;
use nostr::Event as NostrEvent;
use regex::Regex;

use crate::StoredNostrEvent;

/// Conservative margin for `StoredDocument { lengths, value }` envelope overhead around the
/// double-JSON-escaped `PostSearchDocumentValue` payload.
const MAX_STORED_DOCUMENT_INNER_VALUE_MARGIN: usize = 1_024;

/// Non-post Nostr protocol noise kinds skipped at the B-tree key level.
pub const PROTOCOL_NOISE_KINDS: &[u32] = &[0, 3, 5, 6, 7, 16, 9_735, 10_000, 10_002, 30_000];

pub fn is_protocol_noise_kind(kind: u32) -> bool {
    PROTOCOL_NOISE_KINDS.contains(&kind)
}

pub fn author_cap_for_distance(distance: Option<u32>) -> u64 {
    match distance {
        Some(0) => u64::MAX,
        Some(1) => 5_000,
        Some(2) => 2_000,
        Some(3) => 500,
        _ => 150,
    }
}

pub fn non_kind1_cap_for_distance(distance: Option<u32>) -> u64 {
    let cap = author_cap_for_distance(distance);
    if cap == u64::MAX {
        return cap;
    }
    cap.min((cap / 4).max(25))
}

pub fn can_admit_author_event(
    kind: u32,
    total_count: u64,
    non_kind1_count: u64,
    distance: Option<u32>,
) -> bool {
    if total_count >= author_cap_for_distance(distance) {
        return false;
    }
    if kind != 1 && non_kind1_count >= non_kind1_cap_for_distance(distance) {
        return false;
    }
    true
}

fn has_searchable_word_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)[\p{L}\p{N}].*[\p{L}\p{N}]").expect("valid word regex"))
}

pub fn is_useful_search_event(event: &StoredNostrEvent) -> bool {
    if event.kind == 5 {
        return false;
    }
    // Reject events too large to fit inside a single 256 KiB packed page entry value
    // once double-JSON-encoded inside `StoredDocument { lengths, value }`.
    let raw_bytes: usize = event.content.len()
        + event
            .tags
            .iter()
            .map(|t| t.iter().map(String::len).sum::<usize>() + t.len() * 4)
            .sum::<usize>();
    if raw_bytes > PACKED_PAGE_MAX_VALUE_BYTES.saturating_sub(16_384) {
        return false;
    }
    if raw_bytes > 96_000 {
        let Ok(inner) = serde_json::to_string(event) else {
            return false;
        };
        let Ok(double_escaped) = serde_json::to_string(&inner) else {
            return false;
        };
        if double_escaped.len() + MAX_STORED_DOCUMENT_INNER_VALUE_MARGIN
            > PACKED_PAGE_MAX_VALUE_BYTES
        {
            return false;
        }
    }
    let trimmed = event.content.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return false;
    }
    if trimmed.contains("?iv=") {
        return false;
    }
    for tag in &event.tags {
        if let (Some(k), Some(v)) = (tag.first().map(String::as_str), tag.get(1)) {
            if matches!(k, "title" | "subject" | "summary" | "alt" | "t") && !v.trim().is_empty() {
                return true;
            }
        }
    }
    if trimmed.len() < 2 {
        return false;
    }
    has_searchable_word_regex().is_match(trimmed)
}

pub fn estimate_event_tokens(event: &StoredNostrEvent) -> usize {
    let est = ((event.content.len() as f64 / 2.2).ceil() as usize) + event.tags.len() * 4;
    est.clamp(16, 8_192)
}

pub fn extract_valid_deletion_keys(event: &StoredNostrEvent) -> Vec<String> {
    let pubkey = event.pubkey.to_lowercase();
    let mut keys = Vec::new();
    for tag in &event.tags {
        if tag.first().map(String::as_str) == Some("e") {
            if let Some(target) = tag.get(1) {
                let lower = target.to_lowercase();
                if lower.len() == 64 && lower.bytes().all(|b| b.is_ascii_hexdigit()) {
                    keys.push(format!("{lower}:{pubkey}"));
                }
            }
        }
    }
    keys
}

/// Fast cryptographic ID + Schnorr signature verification via `nostr` (`libsecp256k1`).
pub fn verify_stored_event(event: &StoredNostrEvent) -> bool {
    let Ok(json) = serde_json::to_string(event) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<NostrEvent>(&json) else {
        return false;
    };
    parsed.verify().is_ok()
}
