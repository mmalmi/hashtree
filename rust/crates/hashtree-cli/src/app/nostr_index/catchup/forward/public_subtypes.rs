use hashtree_nostr::StoredNostrEvent;
use serde_json::Value;
use std::collections::BTreeMap;

fn is_hash(value: &str) -> bool {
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
            is_hash(hash) && (event.content.is_empty() || event.content.as_str() == *hash)
        })
        && fields.get("key").is_none_or(|key| {
            is_hash(key)
                || key
                    .strip_prefix("01")
                    .or_else(|| key.strip_prefix("02"))
                    .is_some_and(is_hash)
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
            !extension && is_hash(release) && record["release"] == *release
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
    facts.get("d").is_some_and(|subject| is_hash(subject))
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

// Keep the mixed public/private event profiles in sync with the forward collector.
pub(super) fn allows_public_subtype(event: &StoredNostrEvent) -> bool {
    match event.kind {
        30064 => is_public_root(event),
        30078 => is_public_root(event) || is_haps_record(event),
        37368 => is_haps_attestation(event),
        _ => true,
    }
}
