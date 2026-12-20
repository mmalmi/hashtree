use axum::http::StatusCode;
use hashtree_core::is_tree_node;
use nostr::Event;

/// Minimum plausible encrypted CHK blob size.
const MIN_CHK_SIZE: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestRejection {
    pub status: StatusCode,
    pub reason: String,
}

#[inline]
pub fn content_type_base(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

pub fn is_chk_content_type(content_type: &str) -> bool {
    let base = content_type_base(content_type);
    base.is_empty() || base == "application/octet-stream"
}

/// Returns true when an uploaded payload is plaintext / raw media rather than
/// encrypted CHK ciphertext (either a non-CHK content type such as `image/png`,
/// a known unencrypted container/text header, or low-entropy data that fails
/// the untrusted ciphertext check).
pub fn is_plaintext_upload_payload(data: &[u8], content_type: &str) -> bool {
    if !is_chk_content_type(content_type) {
        return true;
    }
    validate_untrusted_blob(data, true).is_err() || has_known_unencrypted_header(data)
}

#[inline]
pub fn looks_random(data: &[u8]) -> (bool, usize, usize) {
    let len = data.len();

    if len < MIN_CHK_SIZE {
        return (false, 0, MIN_CHK_SIZE);
    }

    let sample_size = if len > 256 { 256 } else { len };

    if sample_size < 64 {
        return (true, sample_size, 0);
    }

    let threshold = if sample_size >= 256 {
        140
    } else {
        (sample_size * 55) / 100
    };

    let mut seen = [0u32; 8];
    let mut unique = 0usize;

    for &b in data.iter().take(sample_size) {
        let idx = (b >> 5) as usize;
        let bit = 1u32 << (b & 31);
        if (seen[idx] & bit) == 0 {
            seen[idx] |= bit;
            unique += 1;
            if unique >= threshold {
                return (true, unique, threshold);
            }
        }
    }

    (unique >= threshold, unique, threshold)
}

pub fn validate_untrusted_blob(data: &[u8], require_random: bool) -> Result<(), IngestRejection> {
    // Filesystem-style content-addressed trees legitimately contain empty and
    // short blobs (e.g. 0-byte markers or 8-byte PkgInfo files), and blobs
    // under 64 bytes already bypass the entropy threshold.
    if !require_random || data.len() < 64 {
        return Ok(());
    }

    if is_tree_node(data) || is_signed_nostr_event(data) {
        return Ok(());
    }

    let (is_random, unique, threshold) = looks_random(data);
    if is_random {
        return Ok(());
    }

    Err(IngestRejection {
        status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
        reason: format!("Data not encrypted. Unique: {unique} (min: {threshold})"),
    })
}

fn is_signed_nostr_event(data: &[u8]) -> bool {
    serde_json::from_slice::<Event>(data).is_ok_and(|event| event.verify().is_ok())
}

fn is_printable_ascii_byte(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\r' | 0x20..=0x7e)
}

pub fn has_known_unencrypted_header(data: &[u8]) -> bool {
    if data.len() < 4 {
        return false;
    }

    // Well-known >=4-byte container/media/archive/document/executable headers.
    // Every signature here is >=4 bytes so accidental match probability on
    // uniform AES-256-GCM ciphertext is < 2^-32 (~2.3e-10).
    const PREFIXES: &[&[u8]] = &[
        b"\x89PNG\r\n\x1a\n",       // PNG
        b"GIF87a",                  // GIF87a
        b"GIF89a",                  // GIF89a
        b"%PDF-",                   // PDF
        b"PK\x03\x04",              // ZIP / DOCX / APK
        b"\x1a\x45\xdf\xa3",        // Matroska / MKV / WebM
        b"OggS",                    // Ogg / Opus / Vorbis
        b"fLaC",                    // FLAC
        b"7z\xbc\xaf\x27\x1c",      // 7-Zip
        b"Rar!\x1a\x07",            // RAR
        b"\x7fELF",                 // ELF executable
        b"\x00asm\x01\x00\x00\x00", // WebAssembly binary module (v1)
        b"SQLite format 3\0",       // SQLite DB
        b"\xef\xbb\xbf<",           // UTF-8 BOM + markup
        b"<!DOCTYPE",               // HTML
        b"<!doctype",               // HTML
        b"<html",                   // HTML
        b"<?xml",                   // XML
    ];
    if PREFIXES.iter().any(|magic| data.starts_with(magic)) {
        return true;
    }

    // JPEG SOI + standard marker (4 bytes: FF D8 FF E0..EF / DB / FE).
    if data[0] == 0xff
        && data[1] == 0xd8
        && data[2] == 0xff
        && (matches!(data[3], 0xe0..=0xef | 0xdb | 0xfe))
    {
        return true;
    }

    // ISO Base Media (MP4 / MOV / M4A / M4V / AVIF): `????ftyp<4 ASCII brand>`.
    if data.len() >= 12
        && &data[4..8] == b"ftyp"
        && data[8..12]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b' ' || *b == b'_')
    {
        return true;
    }

    // RIFF container (WEBP / AVI / WAVE): `RIFF????<4 ASCII fourcc>`.
    if data.len() >= 12
        && &data[0..4] == b"RIFF"
        && matches!(&data[8..12], b"WEBP" | b"AVI " | b"WAVE")
    {
        return true;
    }

    // GZIP with standard deflate method (1F 8B 08) and valid flags byte (reserved bits 5..7 zero).
    if data.len() >= 10
        && data[0] == 0x1f
        && data[1] == 0x8b
        && data[2] == 0x08
        && (data[3] & 0xe0) == 0
    {
        return true;
    }

    // BitTorrent bencoded dict (`d<digits>:<ascii>...`), e.g. BEP 52 `info` dict.
    if data[0] == b'd' && data[1].is_ascii_digit() {
        let mut idx = 1;
        while idx < data.len().min(8) && data[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx > 1 && idx + 3 < data.len() && data[idx] == b':' {
            let key_preview = &data[idx + 1..data.len().min(idx + 5)];
            if key_preview
                .iter()
                .all(|b| b.is_ascii_graphic() || *b == b' ')
            {
                return true;
            }
        }
    }

    // Pure printable-ASCII prefix (first 32 bytes, or whole blob if 16..64 bytes):
    // catches plaintext JSON, text, bencode, scripts, etc. Probability on uniform
    // ciphertext is (98/256)^16 < 3e-7 and (98/256)^32 < 1e-13.
    let ascii_check_len = if data.len() < 64 { data.len() } else { 32 };
    if data[..ascii_check_len]
        .iter()
        .all(|&b| is_printable_ascii_byte(b))
    {
        return true;
    }

    false
}

/// Strict ciphertext-only check for untrusted paid-cache storage.
///
/// Unlike [`validate_untrusted_blob`] (which permits public unencrypted Hashtree
/// directory nodes and signed Nostr events on Blossom uploads), this rejects
/// **all** obvious plaintext, unencrypted `TreeNode`s (which would expose
/// filenames), signed Nostr events, BitTorrent bencoded `info` dicts, and
/// unencrypted container/media headers so nodes opting into ciphertext-only paid
/// caching never persist readable metadata or plaintext files.
pub fn validate_ciphertext_only_blob(data: &[u8]) -> Result<(), IngestRejection> {
    if data.len() < MIN_CHK_SIZE {
        return Err(IngestRejection {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            reason: "Blob too small".to_string(),
        });
    }

    if is_tree_node(data) {
        return Err(IngestRejection {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            reason: "Unencrypted tree node rejected by ciphertext-only cache".to_string(),
        });
    }

    if has_known_unencrypted_header(data) {
        return Err(IngestRejection {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            reason: "Unencrypted header or plaintext rejected by ciphertext-only cache".to_string(),
        });
    }

    if is_signed_nostr_event(data) {
        return Err(IngestRejection {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            reason: "Plaintext Nostr event rejected by ciphertext-only cache".to_string(),
        });
    }

    let (is_random, unique, threshold) = looks_random(data);
    if !is_random {
        return Err(IngestRejection {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            reason: format!("Data not encrypted. Unique: {unique} (min: {threshold})"),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::{encode_tree_node, encrypt_chk, Link, LinkType, TreeNode};

    #[test]
    fn accepts_empty_and_small_blobs() {
        for sample in [
            &[][..],
            b"x",
            b"APPL????",
            &[0u8; 12],
            &[0u8; 15],
            &[0u8; 63],
        ] {
            assert!(
                validate_untrusted_blob(sample, true).is_ok(),
                "expected len {} accepted when require_random=true",
                sample.len()
            );
            assert!(
                validate_untrusted_blob(sample, false).is_ok(),
                "expected len {} accepted when require_random=false",
                sample.len()
            );
        }
    }

    #[test]
    fn accepts_tiny_plausible_blobs() {
        let data: Vec<u8> = (0..32).collect();
        assert!(validate_untrusted_blob(&data, true).is_ok());
    }

    #[test]
    fn accepts_high_entropy_sample() {
        let data: Vec<u8> = (0..=255).collect();
        assert!(validate_untrusted_blob(&data, true).is_ok());
    }

    #[test]
    fn accepts_low_entropy_hashtree_metadata_node() {
        let links = (0..20)
            .map(|_| {
                Link::new([0u8; 32])
                    .with_name("root.json")
                    .with_link_type(LinkType::File)
            })
            .collect();
        let data = encode_tree_node(&TreeNode::dir(links)).expect("tree node");

        assert!(data.len() >= 64);
        assert!(!looks_random(&data).0);
        assert!(validate_untrusted_blob(&data, true).is_ok());
    }

    #[test]
    fn accepts_signed_nostr_event_snapshots() {
        let keys = nostr::Keys::generate();
        let hash = "11".repeat(32);
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(30078), "")
            .tags([
                nostr::Tag::parse(["d", "metal-catalog"]).expect("d tag"),
                nostr::Tag::parse(["l", "hashtree"]).expect("label tag"),
                nostr::Tag::parse(vec!["hash".to_string(), hash.clone()]).expect("hash tag"),
            ])
            .sign_with_keys(&keys)
            .expect("signed event");
        let data = serde_json::to_vec(&event).expect("event json");

        assert!(!looks_random(&data).0);
        assert!(validate_untrusted_blob(&data, true).is_ok());
    }

    #[test]
    fn rejects_plain_text() {
        let data = b"Hello world! This is plain text that should be rejected because it has low entropy. The quick brown fox jumps over the lazy dog. Lorem ipsum dolor sit amet, consectetur adipiscing elit.";
        let err = validate_untrusted_blob(data, true).expect_err("rejected");
        assert_eq!(err.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(err.reason.starts_with("Data not encrypted."));
    }

    #[test]
    fn accepts_when_filter_disabled() {
        assert!(validate_untrusted_blob(&[0u8; 256], false).is_ok());
    }

    #[test]
    fn ciphertext_only_rejects_too_small_blobs() {
        for sample in [&[][..], b"APPL????", &[0u8; 12]] {
            let err = validate_ciphertext_only_blob(sample).expect_err("rejected");
            assert_eq!(err.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
            assert_eq!(err.reason, "Blob too small");
        }
    }

    #[test]
    fn ciphertext_only_accepts_real_chk_encrypted_blobs() {
        // Test across diverse sizes and plaintext types (text, JSON, zeroed buffers,
        // media headers, and small chunks).
        let samples: Vec<Vec<u8>> = vec![
            b"hello world".to_vec(),
            b"{\"name\":\"movie.mkv\",\"size\":123456}".to_vec(),
            vec![0u8; 16 * 1024],
            [b"\x00\x00\x00\x18ftypisom".as_slice(), &[0x42u8; 4096]].concat(),
            b"d4:name10:ubuntu.iso12:piece lengthi262144ee".to_vec(),
        ];
        for sample in samples {
            let (ciphertext, _key) = encrypt_chk(&sample).expect("chk encrypt");
            assert!(
                validate_ciphertext_only_blob(&ciphertext).is_ok(),
                "real CHK ciphertext of len {} should pass",
                ciphertext.len()
            );
        }

        // Sweep 500 distinct CHK blobs to confirm negligible false-positive rate.
        let mut accepted = 0usize;
        for i in 0u32..500 {
            let mut plain = vec![0u8; 1024];
            plain[..4].copy_from_slice(&i.to_le_bytes());
            let (ciphertext, _) = encrypt_chk(&plain).expect("chk encrypt");
            if validate_ciphertext_only_blob(&ciphertext).is_ok() {
                accepted += 1;
            }
        }
        assert!(
            accepted >= 498,
            "expected >=498/500 genuine CHK blobs accepted, got {accepted}"
        );
    }

    #[test]
    fn ciphertext_only_rejects_unencrypted_trees_bencode_and_headers() {
        // Unencrypted Hashtree directory node (even high-entropy hashes inside links).
        let mut links = Vec::new();
        for i in 0u8..4 {
            let mut hash = [0u8; 32];
            for (j, b) in hash.iter_mut().enumerate() {
                *b = i.wrapping_mul(53).wrapping_add(j as u8 * 7);
            }
            links.push(
                Link::new(hash)
                    .with_name("secret-file.mkv")
                    .with_link_type(LinkType::File),
            );
        }
        let tree_bytes = encode_tree_node(&TreeNode::dir(links)).expect("encode tree");
        assert!(validate_ciphertext_only_blob(&tree_bytes).is_err());

        // Raw BEP 52 bencoded info dict (even padded with high-entropy binary piece hashes).
        let mut bencode = b"d4:name9:video.mp46:pieces256:".to_vec();
        bencode.extend(0u8..=255);
        bencode.push(b'e');
        assert!(validate_ciphertext_only_blob(&bencode).is_err());

        // Common unencrypted media/archive/doc headers even when body is high-entropy.
        let high_entropy_tail: Vec<u8> = (0u8..=255).collect();
        let headers: &[&[u8]] = &[
            b"\x89PNG\r\n\x1a\n",
            b"\xff\xd8\xff\xe0",
            b"\x00\x00\x00\x18ftypisom",
            b"\x1a\x45\xdf\xa3",
            b"PK\x03\x04",
            b"%PDF-1.7\n",
            b"RIFF\x24\x00\x00\x00WEBP",
            b"<!DOCTYPE html><html><body>hi</body></html>",
        ];
        for header in headers {
            let mut blob = header.to_vec();
            blob.extend_from_slice(&high_entropy_tail);
            assert!(
                validate_ciphertext_only_blob(&blob).is_err(),
                "header {:?} should be rejected",
                header
            );
        }

        // Short printable ASCII plaintext (16..64 bytes).
        assert!(validate_ciphertext_only_blob(b"{\"plain\":\"short json text\"}").is_err());
    }
}
