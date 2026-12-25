//! MessagePack encoding/decoding for tree nodes
//!
//! Blobs are stored raw (not wrapped) for efficiency.
//! Tree nodes are MessagePack-encoded.
//!
//! **Determinism:** Hashtree defines its own deterministic MessagePack profile.
//! We ensure deterministic output by:
//! 1. Using fixed struct field order (Rust declaration order via serde)
//! 2. Recursively sorting metadata maps and normalizing numeric encodings
//! 3. Sorting directory links by BUD-16 name order before encoding
//!
//! File-node link order is preserved because chunk order is semantic.
//!
//! Format uses short keys for compact encoding:
//! - t: type (1 = File, 2 = Dir, 3 = Fanout) - node type
//! - l: links array
//! - h: hash (in link)
//! - t: type (in link, 0 = Blob, 1 = File, 2 = Dir, 3 = Fanout)
//! - n: name (in link, optional)
//! - s: size (in link)
//! - m: metadata (optional)

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::encryption::ObjectKey;
use crate::hash::sha256;
use crate::types::{Hash, Link, LinkType, TreeNode};

/// Error type for codec operations
#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("Invalid encryption key: {0}")]
    InvalidEncryptionKey(String),
    #[error("Invalid node type: {0}")]
    InvalidNodeType(u8),
    #[error("Invalid link type: {0}")]
    InvalidLinkType(u8),
    #[error("Missing required field: {0}")]
    MissingField(&'static str),
    #[error("Invalid field type for {0}")]
    InvalidFieldType(&'static str),
    #[error("MessagePack encoding error: {0}")]
    MsgpackEncode(String),
    #[error("MessagePack decoding error: {0}")]
    MsgpackDecode(String),
    #[error("Invalid hash length: expected 32, got {0}")]
    InvalidHashLength(usize),
}

/// Borrowed wire format for encoding a link without cloning hashes, names, keys, or metadata.
/// Fields are ordered alphabetically for canonical encoding: h, k?, m?, n?, s, t
#[derive(Serialize)]
struct WireLinkRef<'a> {
    #[serde(with = "serde_bytes")]
    h: &'a [u8],
    #[serde(skip_serializing_if = "Option::is_none", with = "option_bytes_ref")]
    k: Option<&'a [u8]>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::canonical::serialize_metadata_map"
    )]
    m: Option<&'a HashMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    n: Option<&'a str>,
    s: u64,
    t: u8,
}

#[derive(Serialize)]
struct WireTreeNodeRef<'a> {
    l: Vec<WireLinkRef<'a>>,
    t: u8,
}

mod option_bytes_ref {
    use serde::Serializer;

    pub fn serialize<S>(data: &Option<&[u8]>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match data {
            Some(bytes) => serde_bytes::serialize(*bytes, serializer),
            None => serializer.serialize_none(),
        }
    }
}

/// Zero-allocation hash decoder that borrows the MessagePack binary slice directly into `[u8; 32]`
/// (preserving invalid lengths for exact `CodecError::InvalidHashLength` reporting).
enum DecodedHash {
    Valid(Hash),
    InvalidLen(usize),
}

impl<'de> Deserialize<'de> for DecodedHash {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct HashVisitor;
        impl<'de> serde::de::Visitor<'de> for HashVisitor {
            type Value = DecodedHash;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a byte slice")
            }

            fn visit_bytes<E>(self, v: &[u8]) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if v.len() == 32 {
                    let mut hash = [0u8; 32];
                    hash.copy_from_slice(v);
                    Ok(DecodedHash::Valid(hash))
                } else {
                    Ok(DecodedHash::InvalidLen(v.len()))
                }
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut hash = [0u8; 32];
                let mut len = 0usize;
                while let Some(byte) = seq.next_element::<u8>()? {
                    if len < 32 {
                        hash[len] = byte;
                    }
                    len += 1;
                }
                if len == 32 {
                    Ok(DecodedHash::Valid(hash))
                } else {
                    Ok(DecodedHash::InvalidLen(len))
                }
            }
        }
        deserializer.deserialize_bytes(HashVisitor)
    }
}

/// Zero-allocation optional key decoder directly into `ObjectKey` (up to 33 bytes on stack).
enum DecodedOptKey {
    None,
    Valid(ObjectKey),
    Invalid(crate::crypto::CryptoError),
}

impl Default for DecodedOptKey {
    fn default() -> Self {
        Self::None
    }
}

impl<'de> Deserialize<'de> for DecodedOptKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct OptKeyVisitor;
        impl<'de> serde::de::Visitor<'de> for OptKeyVisitor {
            type Value = DecodedOptKey;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("an optional encryption key byte slice")
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(DecodedOptKey::None)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(DecodedOptKey::None)
            }

            fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
            where
                D2: serde::Deserializer<'de>,
            {
                struct KeyBytesVisitor;
                impl<'de> serde::de::Visitor<'de> for KeyBytesVisitor {
                    type Value = DecodedOptKey;

                    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                        formatter.write_str("encryption key bytes")
                    }

                    fn visit_bytes<E>(self, v: &[u8]) -> Result<Self::Value, E>
                    where
                        E: serde::de::Error,
                    {
                        Ok(match ObjectKey::from_bytes(v) {
                            Ok(k) => DecodedOptKey::Valid(k),
                            Err(e) => DecodedOptKey::Invalid(e),
                        })
                    }

                    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
                    where
                        A: serde::de::SeqAccess<'de>,
                    {
                        let mut buf = Vec::with_capacity(33);
                        while let Some(b) = seq.next_element::<u8>()? {
                            buf.push(b);
                        }
                        Ok(match ObjectKey::from_bytes(&buf) {
                            Ok(k) => DecodedOptKey::Valid(k),
                            Err(e) => DecodedOptKey::Invalid(e),
                        })
                    }
                }
                deserializer.deserialize_bytes(KeyBytesVisitor)
            }
        }
        deserializer.deserialize_option(OptKeyVisitor)
    }
}

/// Wire format for decoding a link without per-hash/per-key heap allocations.
#[derive(Deserialize)]
struct WireLinkDe {
    h: DecodedHash,
    #[serde(default)]
    k: DecodedOptKey,
    #[serde(default)]
    m: Option<HashMap<String, serde_json::Value>>,
    #[serde(default)]
    n: Option<String>,
    s: u64,
    #[serde(default)]
    t: u8,
}

/// Wire format for decoding a tree node.
#[derive(Deserialize)]
struct WireTreeNodeDe {
    l: Vec<WireLinkDe>,
    t: u8,
}

/// Loose tree shape used to distinguish raw blobs from unsupported tree types.
#[derive(Deserialize)]
#[allow(dead_code)]
struct WireLinkShape {
    h: DecodedHash,
    #[serde(default)]
    t: u8,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct WireTreeShape {
    l: Vec<WireLinkShape>,
    t: u8,
}

/// Encode a tree node to MessagePack
pub fn encode_tree_node(node: &TreeNode) -> Result<Vec<u8>, CodecError> {
    for link in &node.links {
        if link.link_type != LinkType::Blob
            && link.key.is_some_and(|key| key.mode().is_compressed())
        {
            return Err(CodecError::InvalidEncryptionKey(
                "compressed encryption suites are only allowed on leaf blob links".into(),
            ));
        }
    }
    let needs_sort = node.node_type == LinkType::Dir
        && node.links.len() > 1
        && !node
            .links
            .windows(2)
            .all(|pair| dir_link_sort_name(&pair[0]) <= dir_link_sort_name(&pair[1]));

    let wire_links: Vec<WireLinkRef<'_>> = if needs_sort {
        let mut links = node.links.iter().collect::<Vec<_>>();
        links.sort_by(|left, right| dir_link_sort_name(left).cmp(dir_link_sort_name(right)));
        links
            .into_iter()
            .map(|link| WireLinkRef {
                h: &link.hash,
                t: link.link_type as u8,
                n: link.name.as_deref(),
                s: link.size,
                k: link.key.as_ref().map(|k| k.as_bytes()),
                m: link.meta.as_ref(),
            })
            .collect()
    } else {
        node.links
            .iter()
            .map(|link| WireLinkRef {
                h: &link.hash,
                t: link.link_type as u8,
                n: link.name.as_deref(),
                s: link.size,
                k: link.key.as_ref().map(|k| k.as_bytes()),
                m: link.meta.as_ref(),
            })
            .collect()
    };

    let wire = WireTreeNodeRef {
        l: wire_links,
        t: node.node_type as u8,
    };
    let mut buf = Vec::with_capacity(node.links.len().saturating_mul(112).saturating_add(16));
    rmp_serde::encode::write_named(&mut buf, &wire)
        .map_err(|e| CodecError::MsgpackEncode(e.to_string()))?;
    Ok(buf)
}

fn dir_link_sort_name(link: &Link) -> &str {
    link.name.as_deref().unwrap_or("")
}

/// Decode MessagePack to a tree node
pub fn decode_tree_node(data: &[u8]) -> Result<TreeNode, CodecError> {
    let wire: WireTreeNodeDe =
        rmp_serde::from_slice(data).map_err(|e| CodecError::MsgpackDecode(e.to_string()))?;

    // Validate node type (must be File=1, Dir=2, or Fanout=3)
    let node_type = LinkType::from_u8(wire.t)
        .filter(|t| t.is_tree())
        .ok_or(CodecError::InvalidNodeType(wire.t))?;

    let mut links = Vec::with_capacity(wire.l.len());
    for wl in wire.l {
        let hash = match wl.h {
            DecodedHash::Valid(h) => h,
            DecodedHash::InvalidLen(len) => return Err(CodecError::InvalidHashLength(len)),
        };

        let key = match wl.k {
            DecodedOptKey::None => None,
            DecodedOptKey::Valid(k) => Some(k),
            DecodedOptKey::Invalid(e) => {
                return Err(CodecError::InvalidEncryptionKey(e.to_string()))
            }
        };

        let link_type = LinkType::from_u8(wl.t).ok_or(CodecError::InvalidLinkType(wl.t))?;
        if link_type != LinkType::Blob && key.is_some_and(|k| k.mode().is_compressed()) {
            return Err(CodecError::InvalidEncryptionKey(
                "compressed encryption suites are only allowed on leaf blob links".into(),
            ));
        }

        links.push(Link {
            hash,
            name: wl.n,
            size: wl.s,
            key,
            link_type,
            meta: wl.m,
        });
    }

    Ok(TreeNode { node_type, links })
}

/// Decode a tree node in a single pass, distinguishing valid tree nodes (`Ok(Some)`),
/// non-tree raw blobs (`Ok(None)`), and malformed tree-shaped payloads (`Err`).
pub(crate) fn decode_tree_node_or_raw(data: &[u8]) -> Result<Option<TreeNode>, CodecError> {
    match decode_tree_node(data) {
        Ok(node) => Ok(Some(node)),
        Err(err) => {
            if rmp_serde::from_slice::<WireTreeShape>(data).is_ok() {
                Err(err)
            } else {
                Ok(None)
            }
        }
    }
}

/// Encode a tree node and compute its hash
pub fn encode_and_hash(node: &TreeNode) -> Result<(Vec<u8>, Hash), CodecError> {
    let data = encode_tree_node(node)?;
    let hash = sha256(&data);
    Ok((data, hash))
}

/// Try to decode data as a tree node
/// Returns Some(TreeNode) if valid tree node, None otherwise
/// This is preferred over is_tree_node() to avoid double decoding
pub fn try_decode_tree_node(data: &[u8]) -> Option<TreeNode> {
    decode_tree_node(data).ok()
}

/// Get the type of data (Blob, File, Dir, or Fanout)
/// Returns LinkType::Blob for raw blobs that aren't tree nodes
pub fn get_node_type(data: &[u8]) -> LinkType {
    try_decode_tree_node(data)
        .map(|n| n.node_type)
        .unwrap_or(LinkType::Blob)
}

/// Check if data is a MessagePack-encoded tree node (vs raw blob)
/// Tree-shaped data with unsupported types still counts as a tree node so
/// callers that subsequently decode it surface a codec error instead of
/// reinterpreting the bytes as a raw blob.
/// Note: Prefer try_decode_tree_node() to avoid double decoding
pub fn is_tree_node(data: &[u8]) -> bool {
    if try_decode_tree_node(data).is_some() {
        return true;
    }

    rmp_serde::from_slice::<WireTreeShape>(data).is_ok()
}

/// Check if data is a directory-like tree node (node_type == Dir or Fanout)
/// Note: Prefer try_decode_tree_node() to avoid double decoding
pub fn is_directory_node(data: &[u8]) -> bool {
    try_decode_tree_node(data)
        .map(|n| n.node_type.is_directory_like())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::to_hex;

    #[test]
    fn test_encode_decode_empty_tree() {
        let node = TreeNode::dir(vec![]);

        let encoded = encode_tree_node(&node).unwrap();
        let decoded = decode_tree_node(&encoded).unwrap();

        assert_eq!(decoded.links.len(), 0);
        assert_eq!(decoded.node_type, LinkType::Dir);
    }

    #[test]
    fn test_encode_decode_tree_with_links() {
        let hash1 = [1u8; 32];
        let hash2 = [2u8; 32];

        let node = TreeNode::dir(vec![
            Link {
                hash: hash1,
                name: Some("file1.txt".to_string()),
                size: 100,
                key: None,
                link_type: LinkType::Blob,
                meta: None,
            },
            Link {
                hash: hash2,
                name: Some("dir".to_string()),
                size: 0,
                key: None,
                link_type: LinkType::Dir,
                meta: None,
            },
        ]);

        let encoded = encode_tree_node(&node).unwrap();
        let decoded = decode_tree_node(&encoded).unwrap();

        assert_eq!(decoded.links.len(), 2);
        assert_eq!(decoded.links[0].name, Some("dir".to_string()));
        assert_eq!(decoded.links[0].size, 0);
        assert_eq!(decoded.links[0].link_type, LinkType::Dir);
        assert_eq!(to_hex(&decoded.links[0].hash), to_hex(&hash2));
        assert_eq!(decoded.links[1].name, Some("file1.txt".to_string()));
        assert_eq!(decoded.links[1].size, 100);
        assert_eq!(decoded.links[1].link_type, LinkType::Blob);
        assert_eq!(to_hex(&decoded.links[1].hash), to_hex(&hash1));
    }

    #[test]
    fn test_preserve_link_meta() {
        let mut meta = HashMap::new();
        meta.insert("createdAt".to_string(), serde_json::json!(1234567890));
        meta.insert("mimeType".to_string(), serde_json::json!("image/png"));

        let node = TreeNode::dir(vec![Link::new([1u8; 32])
            .with_name("file.png")
            .with_size(1024)
            .with_meta(meta.clone())]);

        let encoded = encode_tree_node(&node).unwrap();
        let decoded = decode_tree_node(&encoded).unwrap();

        assert!(decoded.links[0].meta.is_some());
        let m = decoded.links[0].meta.as_ref().unwrap();
        assert_eq!(m.get("createdAt"), Some(&serde_json::json!(1234567890)));
        assert_eq!(m.get("mimeType"), Some(&serde_json::json!("image/png")));
    }

    #[test]
    fn test_links_without_optional_fields() {
        let hash = [42u8; 32];

        let node = TreeNode::file(vec![Link::new(hash)]);

        let encoded = encode_tree_node(&node).unwrap();
        let decoded = decode_tree_node(&encoded).unwrap();

        assert_eq!(decoded.links[0].name, None);
        assert_eq!(decoded.links[0].size, 0);
        assert_eq!(decoded.links[0].link_type, LinkType::Blob);
        assert_eq!(decoded.links[0].meta, None);
        assert_eq!(to_hex(&decoded.links[0].hash), to_hex(&hash));
    }

    #[test]
    fn test_encode_and_hash() {
        let node = TreeNode::dir(vec![]);

        let (data, hash) = encode_and_hash(&node).unwrap();
        let expected_hash = sha256(&data);

        assert_eq!(to_hex(&hash), to_hex(&expected_hash));
    }

    #[test]
    fn test_encode_and_hash_consistent() {
        let node = TreeNode::dir(vec![Link {
            hash: [1u8; 32],
            name: Some("test".to_string()),
            size: 100,
            key: None,
            link_type: LinkType::Blob,
            meta: None,
        }]);

        let (_, hash1) = encode_and_hash(&node).unwrap();
        let (_, hash2) = encode_and_hash(&node).unwrap();

        assert_eq!(to_hex(&hash1), to_hex(&hash2));
    }

    #[test]
    fn test_is_tree_node() {
        let node = TreeNode::dir(vec![]);
        let encoded = encode_tree_node(&node).unwrap();

        assert!(is_tree_node(&encoded));
    }

    #[test]
    fn test_is_tree_node_raw_blob() {
        let blob = vec![1u8, 2, 3, 4, 5];
        assert!(!is_tree_node(&blob));
    }

    #[test]
    fn test_is_tree_node_invalid_msgpack() {
        let invalid = vec![255u8, 255, 255];
        assert!(!is_tree_node(&invalid));
    }

    #[test]
    fn test_is_tree_node_unknown_node_type() {
        let bytes = rmp_serde::to_vec_named(&WireTreeNodeRef { l: vec![], t: 99 }).unwrap();

        assert!(is_tree_node(&bytes));
        assert!(matches!(
            decode_tree_node(&bytes),
            Err(CodecError::InvalidNodeType(99))
        ));
    }

    #[test]
    fn test_is_tree_node_unknown_link_type() {
        let hash = [1u8; 32];
        let bytes = rmp_serde::to_vec_named(&WireTreeNodeRef {
            l: vec![WireLinkRef {
                h: &hash,
                k: None,
                m: None,
                n: None,
                s: 1,
                t: 99,
            }],
            t: LinkType::Dir as u8,
        })
        .unwrap();

        assert!(is_tree_node(&bytes));
        assert!(matches!(
            decode_tree_node(&bytes),
            Err(CodecError::InvalidLinkType(99))
        ));
    }

    #[test]
    fn test_is_directory_node() {
        let node = TreeNode::dir(vec![Link {
            hash: [1u8; 32],
            name: Some("file.txt".to_string()),
            size: 100,
            key: None,
            link_type: LinkType::Blob,
            meta: None,
        }]);
        let encoded = encode_tree_node(&node).unwrap();

        assert!(is_directory_node(&encoded));
    }

    #[test]
    fn test_is_directory_node_empty() {
        let node = TreeNode::dir(vec![]);
        let encoded = encode_tree_node(&node).unwrap();

        assert!(is_directory_node(&encoded));
    }

    #[test]
    fn test_is_not_directory_node() {
        // A File node is not a directory
        let node = TreeNode::file(vec![Link::new([1u8; 32])]);
        let encoded = encode_tree_node(&node).unwrap();

        assert!(!is_directory_node(&encoded));
    }

    #[test]
    fn test_encrypted_link_roundtrip() {
        let hash = [1u8; 32];
        let key = [2u8; 32];

        let node = TreeNode::dir(vec![Link {
            hash,
            name: Some("encrypted.dat".to_string()),
            size: 1024,
            key: Some(key.into()),
            link_type: LinkType::Blob,
            meta: None,
        }]);

        let encoded = encode_tree_node(&node).unwrap();
        let decoded = decode_tree_node(&encoded).unwrap();

        assert_eq!(decoded.links[0].key, Some(key.into()));
    }

    #[test]
    fn test_encoding_determinism() {
        // Test that encoding is deterministic across multiple calls
        // This is critical for content-addressed storage where hash must be stable
        let hash = [42u8; 32];

        let node = TreeNode::dir(vec![Link {
            hash,
            name: Some("file.txt".to_string()),
            size: 100,
            key: None,
            link_type: LinkType::Blob,
            meta: None,
        }]);

        // Encode multiple times and verify identical output
        let encoded1 = encode_tree_node(&node).unwrap();
        let encoded2 = encode_tree_node(&node).unwrap();
        let encoded3 = encode_tree_node(&node).unwrap();

        assert_eq!(encoded1, encoded2, "Encoding should be deterministic");
        assert_eq!(encoded2, encoded3, "Encoding should be deterministic");
    }

    #[test]
    fn test_directory_link_order_is_canonicalized() {
        let apple = Link::new([1u8; 32]).with_name("apple").with_size(1);
        let zebra = Link::new([2u8; 32]).with_name("zebra").with_size(2);

        let sorted = TreeNode::dir(vec![apple.clone(), zebra.clone()]);
        let reversed = TreeNode::dir(vec![zebra, apple]);

        let encoded_sorted = encode_tree_node(&sorted).unwrap();
        let encoded_reversed = encode_tree_node(&reversed).unwrap();
        assert_eq!(encoded_sorted, encoded_reversed);

        let decoded = decode_tree_node(&encoded_reversed).unwrap();
        let names = decoded
            .links
            .iter()
            .map(|link| link.name.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(names, vec![Some("apple"), Some("zebra")]);
    }

    #[test]
    fn test_directory_link_order_uses_utf8_bytes() {
        let bmp_private_use = Link::new([1u8; 32]).with_name("\u{E000}").with_size(1);
        let supplementary = Link::new([2u8; 32]).with_name("\u{10000}").with_size(2);

        let node = TreeNode::dir(vec![supplementary, bmp_private_use]);
        let decoded = decode_tree_node(&encode_tree_node(&node).unwrap()).unwrap();
        let names = decoded
            .links
            .iter()
            .map(|link| link.name.as_deref())
            .collect::<Vec<_>>();

        assert_eq!(names, vec![Some("\u{E000}"), Some("\u{10000}")]);
    }

    #[test]
    fn test_file_link_order_is_preserved() {
        let first = Link::new([1u8; 32]).with_size(1);
        let second = Link::new([2u8; 32]).with_size(1);

        let file = TreeNode::file(vec![first.clone(), second.clone()]);
        let reversed_file = TreeNode::file(vec![second, first]);

        assert_ne!(
            encode_tree_node(&file).unwrap(),
            encode_tree_node(&reversed_file).unwrap()
        );

        let decoded = decode_tree_node(&encode_tree_node(&reversed_file).unwrap()).unwrap();
        assert_eq!(decoded.links[0].hash, [2u8; 32]);
        assert_eq!(decoded.links[1].hash, [1u8; 32]);
    }

    #[test]
    fn test_bud17_directory_fanout_vector() {
        let mut first_meta = HashMap::new();
        first_meta.insert("count".to_string(), serde_json::json!(2));
        first_meta.insert("first".to_string(), serde_json::json!("a.txt"));
        first_meta.insert("last".to_string(), serde_json::json!("b.txt"));

        let mut second_meta = HashMap::new();
        second_meta.insert("count".to_string(), serde_json::json!(1));
        second_meta.insert("first".to_string(), serde_json::json!("c.txt"));
        second_meta.insert("last".to_string(), serde_json::json!("c.txt"));

        let node = TreeNode::fanout(vec![
            Link::new([0x11u8; 32])
                .with_size(30)
                .with_link_type(LinkType::Dir)
                .with_meta(first_meta),
            Link::new([0x22u8; 32])
                .with_size(40)
                .with_link_type(LinkType::Dir)
                .with_meta(second_meta),
        ]);

        let encoded = encode_tree_node(&node).unwrap();
        assert_eq!(
            hex::encode(&encoded),
            "82a16c9284a168c4201111111111111111111111111111111111111111111111111111111111111111a16d83a5636f756e7402a56669727374a5612e747874a46c617374a5622e747874a1731ea1740284a168c4202222222222222222222222222222222222222222222222222222222222222222a16d83a5636f756e7401a56669727374a5632e747874a46c617374a5632e747874a17328a17402a17403"
        );
        assert_eq!(
            to_hex(&sha256(&encoded)),
            "6626ab03b5468f417d888fa25fa22b48f5bcb7dfafb88eef34c638d167afc0a3"
        );

        let decoded = decode_tree_node(&encoded).unwrap();
        assert_eq!(decoded.node_type, LinkType::Fanout);
        assert!(decoded.links.iter().all(|link| link.name.is_none()));
    }

    #[test]
    fn test_link_meta_determinism() {
        // Test that link meta encoding is deterministic regardless of HashMap insertion order
        // We use BTreeMap internally to ensure sorted keys
        let hash = [1u8; 32];

        // Create meta with keys in different orders
        let mut meta1 = HashMap::new();
        meta1.insert("zebra".to_string(), serde_json::json!("last"));
        meta1.insert("alpha".to_string(), serde_json::json!("first"));
        meta1.insert("middle".to_string(), serde_json::json!("mid"));

        let mut meta2 = HashMap::new();
        meta2.insert("alpha".to_string(), serde_json::json!("first"));
        meta2.insert("middle".to_string(), serde_json::json!("mid"));
        meta2.insert("zebra".to_string(), serde_json::json!("last"));

        let node1 = TreeNode::dir(vec![Link::new(hash)
            .with_name("file")
            .with_size(100)
            .with_meta(meta1)]);
        let node2 = TreeNode::dir(vec![Link::new(hash)
            .with_name("file")
            .with_size(100)
            .with_meta(meta2)]);

        let encoded1 = encode_tree_node(&node1).unwrap();
        let encoded2 = encode_tree_node(&node2).unwrap();

        // Both should produce identical bytes (keys sorted alphabetically)
        assert_eq!(
            encoded1, encoded2,
            "Link meta encoding should be deterministic regardless of insertion order"
        );

        // Verify the hash is also identical
        let hash1 = crate::hash::sha256(&encoded1);
        let hash2 = crate::hash::sha256(&encoded2);
        assert_eq!(hash1, hash2, "Hashes should match for identical content");
    }

    #[test]
    fn test_get_node_type() {
        let dir_node = TreeNode::dir(vec![]);
        let dir_encoded = encode_tree_node(&dir_node).unwrap();
        assert_eq!(get_node_type(&dir_encoded), LinkType::Dir);

        let file_node = TreeNode::file(vec![]);
        let file_encoded = encode_tree_node(&file_node).unwrap();
        assert_eq!(get_node_type(&file_encoded), LinkType::File);

        let fanout_node = TreeNode::fanout(vec![]);
        let fanout_encoded = encode_tree_node(&fanout_node).unwrap();
        assert_eq!(get_node_type(&fanout_encoded), LinkType::Fanout);

        // Raw blob returns Blob type
        let blob = vec![1u8, 2, 3, 4, 5];
        assert_eq!(get_node_type(&blob), LinkType::Blob);
    }

    #[test]
    fn test_link_type_roundtrip() {
        let node = TreeNode::dir(vec![
            Link::new([1u8; 32]).with_link_type(LinkType::Blob),
            Link::new([2u8; 32]).with_link_type(LinkType::File),
            Link::new([3u8; 32]).with_link_type(LinkType::Dir),
        ]);

        let encoded = encode_tree_node(&node).unwrap();
        let decoded = decode_tree_node(&encoded).unwrap();

        assert_eq!(decoded.links[0].link_type, LinkType::Blob);
        assert_eq!(decoded.links[1].link_type, LinkType::File);
        assert_eq!(decoded.links[2].link_type, LinkType::Dir);
    }
}
