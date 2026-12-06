use hashtree_core::store::StoreError;
use hashtree_core::types::Hash;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::path::Path;

use crate::read_exact_at_offset;

pub const PACK_FOOTER_MAGIC: &[u8; 8] = b"HTPACKF1";
pub const PACK_FOOTER_VERSION: u32 = 1;
pub const PACK_FOOTER_ENTRY_BYTES: usize = 32 + 8 + 8;
pub const PACK_FOOTER_TRAILER_BYTES: usize = 8 + 4 + 4 + 32 + 8;
// Safety cap: 4M entries (~192 MiB footer) well above any realistic 64 MiB pack.
const MAX_PACK_FOOTER_ENTRIES: u32 = 4_194_304;

/// One self-describing blob locator stored inside a pack file's trailing footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackFooterEntry {
    pub hash: Hash,
    pub offset: u64,
    pub len: u64,
}

/// Encode the trailing footer bytes appended after the concatenated payloads of
/// an external pack file.
///
/// Layout:
/// - `entries`: `entry_count * 48` bytes (`hash[32] | offset_le[8] | len_le[8]`)
/// - `trailer` (56 bytes):
///   - `entries_offset` (`u64` LE, equals `payload_end`)
///   - `entry_count` (`u32` LE)
///   - `version` (`u32` LE, `1`)
///   - `entries_sha256` (`[u8; 32]`): SHA-256 of `entries || entries_offset || entry_count || version || magic`
///   - `magic` (`[u8; 8]`, `b"HTPACKF1"`)
pub fn encode_pack_footer(
    entries: &[PackFooterEntry],
    payload_end: u64,
) -> Result<Vec<u8>, StoreError> {
    let entry_count = u32::try_from(entries.len()).map_err(|_| {
        StoreError::Other("external pack entry count exceeds u32 footer limit".into())
    })?;
    if entry_count == 0 {
        return Err(StoreError::Other(
            "cannot encode external pack footer with zero entries".into(),
        ));
    }
    let table_len = entries
        .len()
        .checked_mul(PACK_FOOTER_ENTRY_BYTES)
        .ok_or_else(|| StoreError::Other("external pack footer size overflow".into()))?;
    let total_len = table_len
        .checked_add(PACK_FOOTER_TRAILER_BYTES)
        .ok_or_else(|| StoreError::Other("external pack footer size overflow".into()))?;

    let mut out = Vec::with_capacity(total_len);
    for entry in entries {
        let end = entry
            .offset
            .checked_add(entry.len)
            .ok_or_else(|| StoreError::Other("external pack entry range overflow".into()))?;
        if end > payload_end {
            return Err(StoreError::Other(
                "external pack entry exceeds payload_end".into(),
            ));
        }
        out.extend_from_slice(&entry.hash);
        out.extend_from_slice(&entry.offset.to_le_bytes());
        out.extend_from_slice(&entry.len.to_le_bytes());
    }

    let mut meta = [0u8; 16];
    meta[0..8].copy_from_slice(&payload_end.to_le_bytes());
    meta[8..12].copy_from_slice(&entry_count.to_le_bytes());
    meta[12..16].copy_from_slice(&PACK_FOOTER_VERSION.to_le_bytes());

    let mut hasher = Sha256::new();
    hasher.update(&out);
    hasher.update(meta);
    hasher.update(PACK_FOOTER_MAGIC);
    let digest: [u8; 32] = hasher.finalize().into();

    out.extend_from_slice(&meta);
    out.extend_from_slice(&digest);
    out.extend_from_slice(PACK_FOOTER_MAGIC);
    debug_assert_eq!(out.len(), total_len);
    Ok(out)
}

/// Read and authenticate the trailing footer of an external pack file.
///
/// Returns:
/// - `Ok(Some(entries))` for a valid self-describing footer-framed pack.
/// - `Ok(None)` for a legacy raw pack without the `HTPACKF1` magic trailer.
/// - `Err(...)` if the magic trailer is present but the layout, bounds, or SHA-256 digest is corrupt.
pub fn read_pack_footer(file: &File) -> Result<Option<Vec<PackFooterEntry>>, StoreError> {
    let file_len = file
        .metadata()
        .map_err(|e| StoreError::Other(format!("stat external pack failed: {e}")))?
        .len();
    if file_len < PACK_FOOTER_TRAILER_BYTES as u64 {
        return Ok(None);
    }

    let mut trailer = [0u8; PACK_FOOTER_TRAILER_BYTES];
    read_exact_at_offset(
        file,
        &mut trailer,
        file_len - PACK_FOOTER_TRAILER_BYTES as u64,
    )?;
    if &trailer[48..56] != PACK_FOOTER_MAGIC {
        return Ok(None);
    }

    let entries_offset = u64::from_le_bytes(trailer[0..8].try_into().unwrap());
    let entry_count = u32::from_le_bytes(trailer[8..12].try_into().unwrap());
    let version = u32::from_le_bytes(trailer[12..16].try_into().unwrap());
    let expected_digest: [u8; 32] = trailer[16..48].try_into().unwrap();

    if version != PACK_FOOTER_VERSION {
        return Err(StoreError::Other(format!(
            "unsupported external pack footer version {version}"
        )));
    }
    if entry_count == 0 || entry_count > MAX_PACK_FOOTER_ENTRIES {
        return Err(StoreError::Other(format!(
            "invalid external pack footer entry count {entry_count}"
        )));
    }

    let table_len = (entry_count as u64)
        .checked_mul(PACK_FOOTER_ENTRY_BYTES as u64)
        .ok_or_else(|| StoreError::Other("external pack footer length overflow".into()))?;
    let expected_file_len = entries_offset
        .checked_add(table_len)
        .and_then(|v| v.checked_add(PACK_FOOTER_TRAILER_BYTES as u64))
        .ok_or_else(|| StoreError::Other("external pack footer offset overflow".into()))?;
    if expected_file_len != file_len {
        return Err(StoreError::Other(format!(
            "corrupt external pack footer bounds: expected file length {expected_file_len}, got {file_len}"
        )));
    }

    let table_len_usize = usize::try_from(table_len)
        .map_err(|_| StoreError::Other("external pack footer exceeds usize".into()))?;
    let mut table_bytes = vec![0u8; table_len_usize];
    read_exact_at_offset(file, &mut table_bytes, entries_offset)?;

    let mut hasher = Sha256::new();
    hasher.update(&table_bytes);
    hasher.update(&trailer[0..16]);
    hasher.update(PACK_FOOTER_MAGIC);
    let actual_digest: [u8; 32] = hasher.finalize().into();
    if actual_digest != expected_digest {
        return Err(StoreError::Other(
            "corrupt external pack footer SHA-256 checksum".into(),
        ));
    }

    let mut entries = Vec::with_capacity(entry_count as usize);
    for chunk in table_bytes.chunks_exact(PACK_FOOTER_ENTRY_BYTES) {
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&chunk[0..32]);
        let offset = u64::from_le_bytes(chunk[32..40].try_into().unwrap());
        let len = u64::from_le_bytes(chunk[40..48].try_into().unwrap());
        let end = offset.checked_add(len).ok_or_else(|| {
            StoreError::Other("corrupt external pack entry range overflow".into())
        })?;
        if end > entries_offset {
            return Err(StoreError::Other(
                "corrupt external pack entry extends past payload boundary".into(),
            ));
        }
        entries.push(PackFooterEntry { hash, offset, len });
    }
    Ok(Some(entries))
}

/// Open `path` and read/authenticate its trailing pack footer.
pub fn read_pack_footer_path(path: &Path) -> Result<Option<Vec<PackFooterEntry>>, StoreError> {
    let file = File::open(path).map_err(StoreError::Io)?;
    read_pack_footer(&file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::sha256;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn roundtrip_detects_legacy_raw_and_rejects_corrupt_or_truncated_footer() {
        let temp = TempDir::new().unwrap();

        // 1. Legacy raw pack without footer returns Ok(None).
        let legacy_path = temp.path().join("legacy.pack");
        std::fs::write(&legacy_path, b"raw legacy pack bytes without footer").unwrap();
        assert_eq!(read_pack_footer_path(&legacy_path).unwrap(), None);

        // 2. Valid footer-framed pack decodes identically.
        let p0 = b"first blob payload";
        let p1 = b"second blob payload with more bytes";
        let entries = vec![
            PackFooterEntry {
                hash: sha256(p0),
                offset: 0,
                len: p0.len() as u64,
            },
            PackFooterEntry {
                hash: sha256(p1),
                offset: p0.len() as u64,
                len: p1.len() as u64,
            },
        ];
        let payload_end = (p0.len() + p1.len()) as u64;
        let footer = encode_pack_footer(&entries, payload_end).unwrap();
        let pack_path = temp.path().join("framed.pack");
        {
            let mut f = File::create(&pack_path).unwrap();
            f.write_all(p0).unwrap();
            f.write_all(p1).unwrap();
            f.write_all(&footer).unwrap();
        }
        assert_eq!(
            read_pack_footer_path(&pack_path).unwrap(),
            Some(entries.clone())
        );

        // 3. Bit-flip in footer table is rejected by SHA-256 check.
        let mut corrupt = std::fs::read(&pack_path).unwrap();
        let flip_idx = payload_end as usize + 5;
        corrupt[flip_idx] ^= 0xFF;
        let corrupt_path = temp.path().join("corrupt.pack");
        std::fs::write(&corrupt_path, &corrupt).unwrap();
        let err = read_pack_footer_path(&corrupt_path).unwrap_err();
        assert!(err.to_string().contains("checksum"), "got: {err}");

        // 4. Truncated payload with intact magic fails bounds check.
        let mut short_payload = Vec::new();
        short_payload.extend_from_slice(&p0[..4]);
        short_payload.extend_from_slice(&footer);
        let short_path = temp.path().join("short.pack");
        std::fs::write(&short_path, &short_payload).unwrap();
        let err = read_pack_footer_path(&short_path).unwrap_err();
        assert!(err.to_string().contains("bounds"), "got: {err}");
    }
}
