//! Canonical binary packed page encoder/decoder (`IRISP5PG` v1).

use hashtree_core::{sha256, Hash, Store};
use serde::{Deserialize, Serialize};

use super::{compare_utf16, Result, RoutedError};

pub const PACKED_PAGE_FORMAT: &str = "iris-social/post-search-v5-packed-page@1";
pub const PACKED_PAGE_MAX_BYTES: usize = 1_048_576;
pub const PACKED_PAGE_MAX_ENTRIES: usize = 16_384;
pub const PACKED_PAGE_MAX_KEY_BYTES: usize = 4_096;
pub const PACKED_PAGE_MAX_VALUE_BYTES: usize = 262_144;
pub const PACKED_PAGE_HEADER_BYTES: usize = 20;

const MAGIC: &[u8; 8] = b"IRISP5PG";
const WIRE_VERSION: u8 = 1;
const ENTRY_HEADER_BYTES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackedPageKind {
    Documents,
    Postings,
    Terms,
    Visibility,
}

impl PackedPageKind {
    pub fn wire_code(self) -> u8 {
        match self {
            Self::Documents => 1,
            Self::Postings => 2,
            Self::Terms => 3,
            Self::Visibility => 4,
        }
    }

    pub fn from_wire_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Documents),
            2 => Some(Self::Postings),
            3 => Some(Self::Terms),
            4 => Some(Self::Visibility),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Documents => "documents",
            Self::Postings => "postings",
            Self::Terms => "terms",
            Self::Visibility => "visibility",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedPage {
    pub kind: PackedPageKind,
    pub entries: Vec<(String, String)>,
}

/// Exact encoded contribution of one entry, including its 8-byte key/value length header.
pub fn packed_page_entry_byte_length(key: &str, value: &str) -> Result<usize> {
    if key.is_empty() {
        return Err(RoutedError::Invalid(
            "packed page entry has an empty key".into(),
        ));
    }
    if key.len() > PACKED_PAGE_MAX_KEY_BYTES {
        return Err(RoutedError::Invalid(format!(
            "packed page key exceeds {PACKED_PAGE_MAX_KEY_BYTES} bytes"
        )));
    }
    if value.len() > PACKED_PAGE_MAX_VALUE_BYTES {
        return Err(RoutedError::Invalid(format!(
            "packed page value exceeds {PACKED_PAGE_MAX_VALUE_BYTES} bytes"
        )));
    }
    Ok(ENTRY_HEADER_BYTES + key.len() + value.len())
}

/// Encode one canonical page. Entries are sorted by UTF-16 code-unit order so
/// input order cannot affect its content hash.
pub fn encode_packed_page(kind: PackedPageKind, entries: &[(String, String)]) -> Result<Vec<u8>> {
    if entries.is_empty() {
        return Err(RoutedError::Invalid(
            "packed page requires at least one entry".into(),
        ));
    }
    if entries.len() > PACKED_PAGE_MAX_ENTRIES {
        return Err(RoutedError::Invalid(format!(
            "packed page entry count exceeds {PACKED_PAGE_MAX_ENTRIES}"
        )));
    }

    let mut order: Vec<usize> = (0..entries.len()).collect();
    let already_sorted = entries
        .windows(2)
        .all(|w| compare_utf16(&w[0].0, &w[1].0).is_lt());
    if !already_sorted {
        order.sort_by(|&a, &b| compare_utf16(&entries[a].0, &entries[b].0));
    }

    let mut byte_length = PACKED_PAGE_HEADER_BYTES;
    let mut prev_key: Option<&str> = None;
    for &idx in &order {
        let (key, value) = &entries[idx];
        if prev_key == Some(key.as_str()) {
            return Err(RoutedError::Invalid(format!(
                "duplicate key in packed page: {key}"
            )));
        }
        byte_length += packed_page_entry_byte_length(key, value)?;
        if byte_length > PACKED_PAGE_MAX_BYTES {
            return Err(RoutedError::Invalid(format!(
                "packed page exceeds {PACKED_PAGE_MAX_BYTES} bytes"
            )));
        }
        prev_key = Some(key.as_str());
    }

    let mut out = Vec::with_capacity(byte_length);
    out.extend_from_slice(MAGIC);
    out.push(WIRE_VERSION);
    out.push(kind.wire_code());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&(order.len() as u32).to_be_bytes());
    out.extend_from_slice(&((byte_length - PACKED_PAGE_HEADER_BYTES) as u32).to_be_bytes());
    for idx in order {
        let (key, value) = &entries[idx];
        out.extend_from_slice(&(key.len() as u32).to_be_bytes());
        out.extend_from_slice(&(value.len() as u32).to_be_bytes());
        out.extend_from_slice(key.as_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    debug_assert_eq!(out.len(), byte_length);
    Ok(out)
}

/// Strictly decode and validate a canonical `IRISP5PG` v1 page.
pub fn decode_packed_page(bytes: &[u8]) -> Result<PackedPage> {
    if bytes.len() < PACKED_PAGE_HEADER_BYTES || bytes.len() > PACKED_PAGE_MAX_BYTES {
        return Err(RoutedError::Invalid(
            "invalid packed page byte length".into(),
        ));
    }
    if &bytes[..8] != MAGIC {
        return Err(RoutedError::Invalid("invalid packed page magic".into()));
    }
    if bytes[8] != WIRE_VERSION {
        return Err(RoutedError::Invalid(format!(
            "unsupported packed page version: {}",
            bytes[8]
        )));
    }
    let kind = PackedPageKind::from_wire_code(bytes[9])
        .ok_or_else(|| RoutedError::Invalid("invalid packed page kind".into()))?;
    if u16::from_be_bytes([bytes[10], bytes[11]]) != 0 {
        return Err(RoutedError::Invalid("unsupported packed page flags".into()));
    }
    let count = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
    if count == 0 || count > PACKED_PAGE_MAX_ENTRIES {
        return Err(RoutedError::Invalid(
            "invalid packed page entry count".into(),
        ));
    }
    let body_len = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as usize;
    if body_len != bytes.len() - PACKED_PAGE_HEADER_BYTES {
        return Err(RoutedError::Invalid(
            "invalid packed page body length".into(),
        ));
    }

    let mut entries: Vec<(String, String)> = Vec::with_capacity(count);
    let mut offset = PACKED_PAGE_HEADER_BYTES;
    for index in 0..count {
        if bytes.len() - offset < ENTRY_HEADER_BYTES {
            return Err(RoutedError::Invalid(
                "truncated packed page entry header".into(),
            ));
        }
        let key_len = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let val_len = u32::from_be_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        offset += ENTRY_HEADER_BYTES;
        if key_len == 0 || key_len > PACKED_PAGE_MAX_KEY_BYTES {
            return Err(RoutedError::Invalid(format!(
                "invalid packed page key byte length at {index}"
            )));
        }
        if val_len > PACKED_PAGE_MAX_VALUE_BYTES {
            return Err(RoutedError::Invalid(format!(
                "invalid packed page value byte length at {index}"
            )));
        }
        if key_len.saturating_add(val_len) > bytes.len() - offset {
            return Err(RoutedError::Invalid("truncated packed page entry".into()));
        }
        let key = std::str::from_utf8(&bytes[offset..offset + key_len])
            .map_err(|_| RoutedError::Invalid(format!("invalid UTF-8 key at {index}")))?
            .to_owned();
        offset += key_len;
        let value = std::str::from_utf8(&bytes[offset..offset + val_len])
            .map_err(|_| RoutedError::Invalid(format!("invalid UTF-8 value at {index}")))?
            .to_owned();
        offset += val_len;
        if let Some((prev_key, _)) = entries.last() {
            if !compare_utf16(prev_key, &key).is_lt() {
                return Err(RoutedError::Invalid(
                    "packed page keys are not strictly sorted".into(),
                ));
            }
        }
        entries.push((key, value));
    }
    if offset != bytes.len() {
        return Err(RoutedError::Invalid(
            "packed page has trailing bytes".into(),
        ));
    }
    Ok(PackedPage { kind, entries })
}

pub async fn write_packed_page<S: Store>(
    store: &S,
    kind: PackedPageKind,
    entries: &[(String, String)],
) -> Result<(Hash, usize)> {
    let bytes = encode_packed_page(kind, entries)?;
    let len = bytes.len();
    let hash = sha256(&bytes);
    store.put(hash, bytes).await?;
    Ok((hash, len))
}

pub async fn read_packed_page<S: Store>(store: &S, hash: &Hash) -> Result<PackedPage> {
    let bytes = store
        .get(hash)
        .await?
        .ok_or_else(|| RoutedError::Invalid("missing packed page block".into()))?;
    if sha256(&bytes) != *hash {
        return Err(RoutedError::Invalid(
            "packed page block hash mismatch".into(),
        ));
    }
    decode_packed_page(&bytes)
}
