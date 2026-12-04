//! Structural privacy and durability filter for public Nostr archiving.
//!
//! Blacklist-only (no kind allowlist): retains all durable public event kinds
//! (`0..=65535`) while excluding ephemeral kinds (`20000..30000`), private/DM,
//! wallet, draft, protected-tag, encrypted-list, and non-public subtype events.
//! Shared by historical catch-up (when `policy.kinds` is empty) and the forward
//! archive ingestor so both enforce the exact same public boundary.
use std::collections::BTreeMap;

use serde_json::Value;

use crate::StoredNostrEvent;

fn is_hex_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_public_root(event: &StoredNostrEvent) -> bool {
    let mut fields = BTreeMap::new();
    let mut hashtree_label = false;
    for tag in &event.tags {
        let [name, value] = tag.as_slice() else {
            return false;
        };
        match name.as_str() {
            "l" => hashtree_label |= value == "hashtree",
            "d" | "hash" | "key" if fields.insert(name.as_str(), value.as_str()).is_none() => {}
            _ => return false,
        }
    }
    hashtree_label
        && fields.get("d").is_some_and(|value| !value.is_empty())
        && fields.get("hash").is_some_and(|hash| {
            is_hex_hash(hash) && (event.content.is_empty() || event.content.as_str() == *hash)
        })
        && fields.get("key").is_none_or(|key| {
            is_hex_hash(key)
                || key
                    .strip_prefix("01")
                    .or_else(|| key.strip_prefix("02"))
                    .is_some_and(is_hex_hash)
        })
}

fn is_haps_record(event: &StoredNostrEvent) -> bool {
    let mut coordinate = None;
    let mut extension = false;
    for tag in &event.tags {
        let [name, value] = tag.as_slice() else {
            return false;
        };
        match name.as_str() {
            "d" if coordinate.is_none() => coordinate = Some(value.as_str()),
            "haps/windows-desktop-v1" if !extension => extension = true,
            _ => return false,
        }
    }
    let Some(coordinate) = coordinate else {
        return false;
    };
    let parts: Vec<_> = coordinate.split('/').collect();
    if parts.contains(&"") {
        return false;
    }
    let Ok(record) = serde_json::from_str::<Value>(&event.content) else {
        return false;
    };
    match (parts.as_slice(), record["schema"].as_str()) {
        (["haps", "release", name, version, target], Some("haps.release.v1")) => {
            let package = &record["package"];
            record["manifest"].is_string()
                && package["name"] == *name
                && package["version"] == *version
                && package["target"] == *target
                && (!extension || target.ends_with("-windows-msvc"))
        }
        (["haps", "catalog", "v1"], Some("haps.catalog.v1")) => {
            !extension && record["root"].is_string()
        }
        (["haps", "package", name], Some("haps.package.v1")) => {
            !extension && record["name"] == *name
        }
        (["haps", "attestation", release], Some("haps.attestation.v1")) => {
            !extension && is_hex_hash(release) && record["release"] == *release
        }
        _ => false,
    }
}

fn is_haps_attestation(event: &StoredNostrEvent) -> bool {
    if !event.content.is_empty() {
        return false;
    }
    let mut facts = BTreeMap::new();
    for tag in &event.tags {
        let (name, value) = match tag.as_slice() {
            [name, value, role] if name == "i" && role == "subject" => (name, value),
            [name, value]
                if matches!(
                    name.as_str(),
                    "d" | "ms" | "type" | "schema" | "approved" | "warning" | "note" | "audit"
                ) =>
            {
                (name, value)
            }
            _ => return false,
        };
        if facts.insert(name.as_str(), value.as_str()).is_some() {
            return false;
        }
    }
    let approved = facts.get("approved").copied();
    facts.get("d").is_some_and(|subject| is_hex_hash(subject))
        && facts.get("i") == facts.get("d")
        && facts.get("type") == Some(&"haps_release_attestation")
        && facts.get("schema") == Some(&"1")
        && facts.contains_key("note")
        && matches!(approved, Some("true" | "false"))
        && match facts.get("warning").copied() {
            None | Some("false") => true,
            Some("true") => approved == Some("false"),
            _ => false,
        }
}

fn allows_public_subtype(event: &StoredNostrEvent) -> bool {
    match event.kind {
        30064 => is_public_root(event),
        30078 => is_public_root(event) || is_haps_record(event),
        37368 => is_haps_attestation(event),
        _ => true,
    }
}

/// Returns true iff `event` is a durable, non-ephemeral, public Nostr event.
///
/// Uses a blacklist of ephemeral/private kinds and tags rather than a kind
/// allowlist so new public Nostr kinds are retained automatically.
pub fn is_durable_public_event(event: &StoredNostrEvent) -> bool {
    event.kind <= 65_535
        && !(20_000..30_000).contains(&event.kind)
        && !matches!(
            event.kind,
            4 | 13
                | 14
                | 15
                | 44
                | 1059
                | 1060
                | 1234
                | 7375
                | 7376
                | 10013
                | 17375
                | 30024
                | 31234
        )
        && !event.tags.iter().any(|tag| {
            matches!(
                tag.first().map(String::as_str),
                Some("h" | "private" | "encrypted" | "-")
            ) || (event.kind == 9734 && tag.first().map(String::as_str) == Some("anon"))
        })
        && (event.content.is_empty()
            || !matches!(
                event.kind,
                10000
                    | 10001
                    | 10003
                    | 10004
                    | 10005
                    | 10006
                    | 10007
                    | 10009
                    | 10012
                    | 10015
                    | 10017
                    | 10018
                    | 10020
                    | 10021
                    | 10030
                    | 10050
                    | 10054
                    | 10063
                    | 10064
                    | 10101
                    | 10102
                    | 10992
                    | 30000
                    | 30002
                    | 30003
                    | 30004
                    | 30005
                    | 30006
                    | 30007
                    | 30008
                    | 30015
                    | 30030
                    | 30063
            ))
        && allows_public_subtype(event)
}
