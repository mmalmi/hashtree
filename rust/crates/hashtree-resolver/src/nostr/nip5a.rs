//! NIP-5A (nsite) static-website manifest parsing and Hashtree tree bridge.
//!
//! Supports both content-addressed Hashtree roots (`["x", "<sha256>", "hashtree"]`)
//! and legacy flat `["path", "/abs/path", "<sha256>"]` manifests so Hashtree
//! clients and local daemons can resolve and verify NIP-5A sites natively.

use super::blossom_servers::sanitize_author_blossom_server_url;
use hashtree_core::{
    from_hex, Cid, DirEntry, Hash, HashTree, HashTreeConfig, HashTreeError, LinkType, Store,
    DEFAULT_MAX_LINKS,
};
use nostr_sdk::prelude::{Alphabet, Event, Filter, Kind, PublicKey, SingleLetterTag};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// NIP-5A replaceable root site manifest (no `d` tag).
pub const NSITE_ROOT_KIND: u16 = 15128;
/// NIP-5A addressable named site manifest (`d` tag: 1-13 lowercase `[a-z0-9-]`, no trailing `-`).
pub const NSITE_NAMED_KIND: u16 = 35128;
/// NIP-5A immutable manifest snapshot.
pub const NSITE_SNAPSHOT_KIND: u16 = 5128;

const MAX_NIP5A_NAMED_ID_LEN: usize = 13;

/// Parsed NIP-5A site manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nip5aManifest {
    pub kind: u16,
    pub identifier: Option<String>,
    pub hashtree_root: Option<Hash>,
    pub paths: Vec<(String, Hash)>,
    pub servers: Vec<String>,
    pub event_id: String,
    pub created_at: u64,
}

/// Validates a canonical NIP-5A named-site `d` tag identifier (`^[a-z0-9-]{1,13}$`, no trailing `-`).
pub fn is_valid_nip5a_named_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_NIP5A_NAMED_ID_LEN
        && !id.ends_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn parse_lowercase_sha256(value: &str) -> Option<Hash> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    from_hex(value).ok()
}

fn normalize_nip5a_path(raw: &str) -> Option<String> {
    let mut segments = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." || segment.contains('\0') {
            return None;
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        return None;
    }
    Some(format!("/{}", segments.join("/")))
}

/// Builds a Nostr filter for an author's NIP-5A root (`None`) or named (`Some(id)`) site manifest.
pub fn nip5a_site_filter(author: PublicKey, identifier: Option<&str>) -> Option<Filter> {
    match identifier {
        None | Some("") => Some(
            Filter::new()
                .kind(Kind::Custom(NSITE_ROOT_KIND))
                .author(author)
                .limit(20),
        ),
        Some(id) => {
            if !is_valid_nip5a_named_id(id) {
                return None;
            }
            Some(
                Filter::new()
                    .kind(Kind::Custom(NSITE_NAMED_KIND))
                    .author(author)
                    .custom_tag(SingleLetterTag::lowercase(Alphabet::D), id.to_string())
                    .limit(20),
            )
        }
    }
}

/// Parses a NIP-5A site manifest event (`15128`, `35128`, or `5128`).
pub fn parse_nip5a_manifest(event: &Event) -> Option<Nip5aManifest> {
    let kind = event.kind.as_u16();
    if kind != NSITE_ROOT_KIND && kind != NSITE_NAMED_KIND && kind != NSITE_SNAPSHOT_KIND {
        return None;
    }

    let mut identifier: Option<String> = None;
    let mut hashtree_root: Option<Hash> = None;
    let mut path_map: HashMap<String, Hash> = HashMap::new();
    let mut servers: Vec<String> = Vec::new();

    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.len() < 2 {
            continue;
        }
        match slice[0].as_str() {
            "d" => {
                if identifier.is_none() {
                    identifier = Some(slice[1].to_string());
                }
            }
            "x" if slice.len() >= 3 && slice[2].as_str() == "hashtree" => {
                if hashtree_root.is_none() {
                    if let Some(hash) = parse_lowercase_sha256(slice[1].as_str()) {
                        hashtree_root = Some(hash);
                    }
                }
            }
            "path" if slice.len() >= 3 => {
                if let (Some(norm_path), Some(hash)) = (
                    normalize_nip5a_path(slice[1].as_str()),
                    parse_lowercase_sha256(slice[2].as_str()),
                ) {
                    path_map.insert(norm_path, hash);
                }
            }
            "server" => {
                if let Some(clean) = sanitize_author_blossom_server_url(slice[1].as_str(), false) {
                    if !servers.contains(&clean) {
                        servers.push(clean);
                    }
                }
            }
            _ => {}
        }
    }

    if kind == NSITE_ROOT_KIND && identifier.is_some() {
        return None;
    }
    if kind == NSITE_NAMED_KIND {
        let id = identifier.as_deref()?;
        if !is_valid_nip5a_named_id(id) {
            return None;
        }
    }

    if hashtree_root.is_none() && path_map.is_empty() {
        return None;
    }

    let mut paths: Vec<(String, Hash)> = path_map.into_iter().collect();
    paths.sort_by(|a, b| a.0.cmp(&b.0));

    Some(Nip5aManifest {
        kind,
        identifier,
        hashtree_root,
        paths,
        servers,
        event_id: event.id.to_hex(),
        created_at: event.created_at.as_secs(),
    })
}

#[derive(Default)]
struct DirNodeBuilder {
    files: BTreeMap<String, Hash>,
    dirs: BTreeMap<String, DirNodeBuilder>,
}

fn build_dir<'a, S: Store + 'static>(
    tree: &'a HashTree<S>,
    node: &'a DirNodeBuilder,
) -> Pin<Box<dyn Future<Output = Result<(Cid, LinkType), HashTreeError>> + Send + 'a>> {
    Box::pin(async move {
        let mut entries = Vec::with_capacity(node.files.len() + node.dirs.len());
        for (name, hash) in &node.files {
            entries.push(DirEntry::new(name.clone(), *hash).with_link_type(LinkType::Blob));
        }
        for (name, child) in &node.dirs {
            let (child_cid, child_type) = build_dir(tree, child).await?;
            entries.push(DirEntry::new(name.clone(), child_cid.hash).with_link_type(child_type));
        }
        let link_type = if entries.len() > DEFAULT_MAX_LINKS {
            LinkType::Fanout
        } else {
            LinkType::Dir
        };
        let cid = tree.put_directory(entries).await?;
        Ok((cid, link_type))
    })
}

/// Converts a parsed NIP-5A manifest into a public Hashtree root [`Cid`].
///
/// - If the manifest carries `["x", "<sha256>", "hashtree"]`, returns that root directly.
/// - Otherwise synthesizes a canonical unencrypted directory tree from its flat `path` tags
///   and stores only the directory nodes in `store` (leaf blobs remain addressed by their
///   Blossom SHA-256 hashes).
pub async fn nip5a_manifest_to_cid<S: Store + 'static>(
    manifest: &Nip5aManifest,
    store: Arc<S>,
) -> Result<Option<Cid>, HashTreeError> {
    if let Some(root) = manifest.hashtree_root {
        return Ok(Some(Cid::public(root)));
    }
    if manifest.paths.is_empty() {
        return Ok(None);
    }

    let mut root = DirNodeBuilder::default();
    for (path, hash) in &manifest.paths {
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty() {
            continue;
        }
        let mut current = &mut root;
        let mut collision = false;
        for segment in &segments[..segments.len() - 1] {
            if current.files.contains_key(*segment) {
                collision = true;
                break;
            }
            current = current.dirs.entry((*segment).to_string()).or_default();
        }
        if collision {
            continue;
        }
        let leaf = segments[segments.len() - 1];
        if current.dirs.contains_key(leaf) {
            continue;
        }
        current.files.insert(leaf.to_string(), *hash);
    }

    let tree = HashTree::new(HashTreeConfig::new(store).public());
    let (cid, _) = build_dir(&tree, &root).await?;
    Ok(Some(cid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::{to_hex, MemoryStore};
    use nostr_sdk::prelude::{EventBuilder, Keys, Tag};

    fn sign_event(kind: u16, tags: Vec<Vec<&str>>) -> Event {
        let keys = Keys::generate();
        let parsed: Vec<Tag> = tags
            .into_iter()
            .map(|t| Tag::parse(t).expect("valid tag"))
            .collect();
        EventBuilder::new(Kind::Custom(kind), "")
            .tags(parsed)
            .sign_with_keys(&keys)
            .expect("sign event")
    }

    #[test]
    fn validates_canonical_named_site_ids() {
        assert!(is_valid_nip5a_named_id("docs"));
        assert!(is_valid_nip5a_named_id("my-site-123"));
        assert!(is_valid_nip5a_named_id("a234567890123"));
        assert!(!is_valid_nip5a_named_id(""));
        assert!(!is_valid_nip5a_named_id("a2345678901234"));
        assert!(!is_valid_nip5a_named_id("blog-"));
        assert!(!is_valid_nip5a_named_id("Blog"));
        assert!(!is_valid_nip5a_named_id("my_site"));
    }

    #[tokio::test]
    async fn parses_hashtree_rooted_manifest_without_writing_store() {
        let root_hex = "16121fa792b3afc72ec8bfc1dc85060518b6adba1429973ecc12891165cbe67e";
        let event = sign_event(
            NSITE_NAMED_KIND,
            vec![
                vec!["d", "docs"],
                vec!["x", root_hex, "hashtree"],
                vec!["server", "https://blossom.example.com"],
            ],
        );

        let manifest = parse_nip5a_manifest(&event).expect("parse manifest");
        assert_eq!(manifest.identifier.as_deref(), Some("docs"));
        assert_eq!(
            manifest.hashtree_root.map(|h| to_hex(&h)).as_deref(),
            Some(root_hex)
        );
        assert!(manifest.paths.is_empty());
        assert_eq!(manifest.servers, vec!["https://blossom.example.com"]);

        let store = Arc::new(MemoryStore::new());
        let cid = nip5a_manifest_to_cid(&manifest, store.clone())
            .await
            .expect("to cid")
            .expect("some cid");
        assert_eq!(to_hex(&cid.hash), root_hex);
        assert!(cid.key.is_none());
        assert_eq!(store.size(), 0);
    }

    #[tokio::test]
    async fn synthesizes_traversable_hashtree_from_flat_path_manifest() {
        let index_hash = "186ea5fd14e88fd1ac49351759e7ab906fa94892002b60bf7f5a428f28ca1c99";
        let guide_hash = "a1b2c3d4e5f6789012345678901234567890abcdef1234567890abcdef123456";
        let event = sign_event(
            NSITE_ROOT_KIND,
            vec![
                vec!["path", "/index.html", index_hash],
                vec!["path", "/docs/guide.html", guide_hash],
                vec!["path", "/bad/../escape.html", index_hash],
                vec!["path", "/upper.html", &"A".repeat(64)],
            ],
        );

        let manifest = parse_nip5a_manifest(&event).expect("parse root manifest");
        assert_eq!(manifest.paths.len(), 2);

        let store = Arc::new(MemoryStore::new());
        let cid = nip5a_manifest_to_cid(&manifest, store.clone())
            .await
            .expect("synthesize tree")
            .expect("some cid");
        assert!(cid.key.is_none());

        let tree = HashTree::new(HashTreeConfig::new(store).public());
        let resolved_index = tree
            .resolve_path(&cid, "index.html")
            .await
            .expect("resolve index")
            .expect("index exists");
        assert_eq!(to_hex(&resolved_index.hash), index_hash);

        let resolved_guide = tree
            .resolve_path(&cid, "docs/guide.html")
            .await
            .expect("resolve guide")
            .expect("guide exists");
        assert_eq!(to_hex(&resolved_guide.hash), guide_hash);
    }

    #[test]
    fn rejects_invalid_nip5a_manifests() {
        let hash = "a".repeat(64);
        // Root site (15128) must not have a d tag.
        let bad_root = sign_event(
            NSITE_ROOT_KIND,
            vec![vec!["d", "bad"], vec!["path", "/index.html", &hash]],
        );
        assert!(parse_nip5a_manifest(&bad_root).is_none());

        // Named site (35128) requires valid d tag.
        let bad_named = sign_event(
            NSITE_NAMED_KIND,
            vec![
                vec!["d", "too-long-identifier-here"],
                vec!["path", "/index.html", &hash],
            ],
        );
        assert!(parse_nip5a_manifest(&bad_named).is_none());

        // Manifest without paths or hashtree root is invalid.
        let empty = sign_event(NSITE_NAMED_KIND, vec![vec!["d", "docs"]]);
        assert!(parse_nip5a_manifest(&empty).is_none());
    }
}
