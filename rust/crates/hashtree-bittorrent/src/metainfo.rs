//! Pure-Rust magnet URI parser, `.torrent` v1/v2/hybrid parser, `info` dict parser,
//! and canonical `.torrent` creator from Hashtree `Snapshot`s.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4};

use serde::Serialize;
use sha1::Sha1;
use sha2_10::{Digest, Sha256};
use url::Url;

use crate::bencode::{self, BencodeValue};
use crate::config::{validate_component, validate_path, MAX_FILES};
use crate::merkle::{compute_file_v2_hashes, FileMerkleVerifier, MERKLE_BLOCK_SIZE};
use crate::{Error, File, Result, Snapshot, MAX_METADATA_BYTES, MAX_READ_BYTES};

pub const MAX_TORRENT_FILE_BYTES: usize = 20 * 1024 * 1024;
const MAX_MAGNET_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize)]
pub enum PureFormat {
    V1,
    V2,
    #[default]
    Hybrid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum TorrentVersion {
    V1,
    V2,
    Hybrid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedMagnet {
    pub info_hash_v1: Option<[u8; 20]>,
    pub info_hash_v2: Option<[u8; 32]>,
    pub display_name: Option<String>,
    pub trackers: Vec<String>,
    pub web_seeds: Vec<String>,
    pub peers: Vec<SocketAddrV4>,
}

impl ParsedMagnet {
    pub fn primary_info_hash_20(&self) -> [u8; 20] {
        if let Some(v1) = self.info_hash_v1 {
            v1
        } else {
            let v2 = self.info_hash_v2.expect("magnet has at least one hash");
            let mut out = [0u8; 20];
            out.copy_from_slice(&v2[..20]);
            out
        }
    }

    pub fn info_hash_v2_trunc(&self) -> Option<[u8; 20]> {
        self.info_hash_v2.map(|v2| {
            let mut out = [0u8; 20];
            out.copy_from_slice(&v2[..20]);
            out
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct TorrentFileEntry {
    pub index: usize,
    pub path: String,
    pub length: u64,
    pub offset: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pieces_root: Option<[u8; 32]>,
}

#[derive(Clone, Debug)]
pub struct RawSpanFile {
    pub path: String,
    pub length: u64,
    pub offset: u64,
    pub is_pad: bool,
}

#[derive(Clone, Debug)]
pub struct V2PieceInfo {
    pub file_index: usize,
    pub rel_piece: usize,
    pub piece_length: usize,
}

#[derive(Clone, Debug)]
pub struct PureMetadata {
    pub name: String,
    pub version: TorrentVersion,
    pub is_multi_file: bool,
    pub is_private: bool,
    pub piece_length: usize,
    pub num_pieces: usize,
    pub total_length: u64,
    pub info_hash_v1: Option<[u8; 20]>,
    pub info_hash_v2: Option<[u8; 32]>,
    pub files: Vec<TorrentFileEntry>,
    pub raw_span_files: Vec<RawSpanFile>,
    pub piece_hashes_v1: Option<Vec<[u8; 20]>>,
    pub v2_verifiers: HashMap<usize, FileMerkleVerifier>,
    pub v2_piece_map: HashMap<usize, V2PieceInfo>,
    pub trackers: Vec<String>,
    pub web_seeds: Vec<String>,
    pub raw_info_bytes: Vec<u8>,
    pub raw_torrent_bytes: Option<Vec<u8>>,
}

impl PureMetadata {
    pub fn files_public(&self) -> Vec<File> {
        self.files
            .iter()
            .map(|f| File {
                index: f.index,
                path: f.path.clone(),
                size: f.length,
            })
            .collect()
    }

    pub fn file(&self, index: usize) -> Result<&TorrentFileEntry> {
        self.files
            .get(index)
            .ok_or_else(|| Error::Invalid(format!("unknown torrent file index {index}")))
    }

    pub fn piece_byte_length(&self, piece_index: usize) -> usize {
        if piece_index >= self.num_pieces {
            return 0;
        }
        if matches!(self.version, TorrentVersion::V2 | TorrentVersion::Hybrid) {
            if let Some(p) = self.v2_piece_map.get(&piece_index) {
                return p.piece_length;
            }
        }
        self.v1_piece_byte_length(piece_index)
    }

    pub fn v1_piece_byte_length(&self, piece_index: usize) -> usize {
        if piece_index >= self.num_pieces {
            return 0;
        }
        let start = (piece_index as u64).saturating_mul(self.piece_length as u64);
        if start >= self.total_length {
            return 0;
        }
        (self.total_length - start).min(self.piece_length as u64) as usize
    }

    pub fn magnet(&self) -> String {
        let mut params = Vec::new();
        if let Some(v1) = self.info_hash_v1 {
            params.push(format!("xt=urn:btih:{}", hex::encode(v1)));
        }
        if let Some(v2) = self.info_hash_v2 {
            params.push(format!("xt=urn:btmh:1220{}", hex::encode(v2)));
        }
        if !self.name.is_empty() {
            params.push(format!("dn={}", percent_encode(&self.name)));
        }
        for tr in &self.trackers {
            params.push(format!("tr={}", percent_encode(tr)));
        }
        format!("magnet:?{}", params.join("&"))
    }

    pub fn torrent_bytes(&self) -> Result<&[u8]> {
        self.raw_torrent_bytes
            .as_deref()
            .filter(|b| !b.is_empty())
            .ok_or_else(|| {
                Error::Invalid(
                    "use the source magnet; complete .torrent metadata is not available".into(),
                )
            })
    }

    pub fn has_v1(&self) -> bool {
        self.info_hash_v1.is_some()
    }

    pub fn has_v2(&self) -> bool {
        self.info_hash_v2.is_some()
    }

    pub fn is_v2_or_hybrid(&self) -> bool {
        matches!(self.version, TorrentVersion::V2 | TorrentVersion::Hybrid) && self.has_v2()
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn decode_base32_20(input: &str) -> Option<[u8; 20]> {
    let trimmed = input.trim().trim_end_matches('=').to_ascii_uppercase();
    if trimmed.len() != 32 {
        return None;
    }
    let mut out = [0u8; 20];
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    let mut idx = 0usize;
    for ch in trimmed.bytes() {
        let val = match ch {
            b'A'..=b'Z' => (ch - b'A') as u32,
            b'2'..=b'7' => (ch - b'2' + 26) as u32,
            _ => return None,
        };
        buffer = (buffer << 5) | val;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            if idx >= 20 {
                return None;
            }
            out[idx] = ((buffer >> bits) & 0xff) as u8;
            idx += 1;
        }
    }
    if idx == 20 {
        Some(out)
    } else {
        None
    }
}

/// Parse a `magnet:?...` URI or raw 40-hex (v1) / 64-hex (v2) infohash.
pub fn parse_magnet(raw: &str) -> Result<ParsedMagnet> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_MAGNET_BYTES {
        return Err(Error::Invalid("invalid or oversized magnet URI".into()));
    }
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut h = [0u8; 20];
        hex::decode_to_slice(trimmed, &mut h)
            .map_err(|_| Error::Invalid("invalid v1 infohash hex".into()))?;
        return Ok(ParsedMagnet {
            info_hash_v1: Some(h),
            info_hash_v2: None,
            display_name: None,
            trackers: Vec::new(),
            web_seeds: Vec::new(),
            peers: Vec::new(),
        });
    }
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut h = [0u8; 32];
        hex::decode_to_slice(trimmed, &mut h)
            .map_err(|_| Error::Invalid("invalid v2 infohash hex".into()))?;
        return Ok(ParsedMagnet {
            info_hash_v1: None,
            info_hash_v2: Some(h),
            display_name: None,
            trackers: Vec::new(),
            web_seeds: Vec::new(),
            peers: Vec::new(),
        });
    }

    if trimmed.len() < 8 || !trimmed[..8].eq_ignore_ascii_case("magnet:?") {
        return Err(Error::Invalid(
            "source must be a magnet:? URI, 40/64-char hex infohash, or .torrent path".into(),
        ));
    }

    let url =
        Url::parse(trimmed).map_err(|e| Error::Invalid(format!("invalid magnet URI: {e}")))?;
    let mut info_hash_v1 = None;
    let mut info_hash_v2 = None;
    let mut display_name = None;
    let mut trackers = Vec::new();
    let mut seen_tr = HashSet::new();
    let mut web_seeds = Vec::new();
    let mut seen_ws = HashSet::new();
    let mut peers = Vec::new();

    for (k, v) in url.query_pairs() {
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match k.as_ref() {
            "xt" => {
                let lower = val.to_ascii_lowercase();
                if let Some(rest) = lower.strip_prefix("urn:btih:") {
                    if rest.len() == 40 && rest.bytes().all(|b| b.is_ascii_hexdigit()) {
                        let mut h = [0u8; 20];
                        if hex::decode_to_slice(rest, &mut h).is_ok() {
                            info_hash_v1 = Some(h);
                        }
                    } else if let Some(h) = decode_base32_20(rest) {
                        info_hash_v1 = Some(h);
                    }
                } else if let Some(rest) = lower.strip_prefix("urn:btmh:1220") {
                    if rest.len() == 64 && rest.bytes().all(|b| b.is_ascii_hexdigit()) {
                        let mut h = [0u8; 32];
                        if hex::decode_to_slice(rest, &mut h).is_ok() {
                            info_hash_v2 = Some(h);
                        }
                    }
                }
            }
            "dn" => {
                if display_name.is_none() {
                    display_name = Some(val.chars().take(200).collect());
                }
            }
            "tr" => {
                if trackers.len() < 64 && seen_tr.insert(val.to_string()) {
                    trackers.push(val.to_string());
                }
            }
            "ws" => {
                if web_seeds.len() < 16 && seen_ws.insert(val.to_string()) {
                    web_seeds.push(val.to_string());
                }
            }
            "x.pe" => {
                if let Some((ip_s, port_s)) = val.rsplit_once(':') {
                    if let (Ok(ip), Ok(port)) = (ip_s.parse::<Ipv4Addr>(), port_s.parse::<u16>()) {
                        if port > 0 {
                            peers.push(SocketAddrV4::new(ip, port));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if info_hash_v1.is_none() && info_hash_v2.is_none() {
        return Err(Error::Invalid(
            "magnet URI contains no valid btih or btmh infohash".into(),
        ));
    }

    Ok(ParsedMagnet {
        info_hash_v1,
        info_hash_v2,
        display_name,
        trackers,
        web_seeds,
        peers,
    })
}

/// Returns `true` if `s` looks like a magnet URI or raw hex infohash (rather than a `.torrent` file path).
pub fn is_magnet_or_infohash(s: &str) -> bool {
    let t = s.trim();
    (t.len() >= 8 && t[..8].eq_ignore_ascii_case("magnet:?"))
        || ((t.len() == 40 || t.len() == 64) && t.bytes().all(|b| b.is_ascii_hexdigit()))
}

struct WalkedV2File {
    path: String,
    length: u64,
    pieces_root: Option<[u8; 32]>,
}

fn walk_v2_file_tree(
    node: &BTreeMap<Vec<u8>, BencodeValue>,
    prefix: &[String],
    depth: usize,
    out: &mut Vec<WalkedV2File>,
) -> Result<()> {
    if depth > 64 {
        return Err(Error::Invalid("v2 file tree exceeds max depth".into()));
    }
    for (k, v) in node {
        let Some(child_dict) = v.as_dict() else {
            continue;
        };
        if k.is_empty() {
            continue;
        }
        let seg = std::str::from_utf8(k)
            .map_err(|_| Error::Invalid("non-UTF8 v2 torrent path component".into()))?;
        validate_component(seg)?;

        let mut next_prefix = prefix.to_vec();
        next_prefix.push(seg.to_string());

        // Leaf node iff child_dict contains "" dict and no other entries.
        if child_dict.len() == 1 && child_dict.contains_key(b"".as_slice()) {
            let Some(leaf) = child_dict
                .get(b"".as_slice())
                .and_then(BencodeValue::as_dict)
            else {
                continue;
            };
            if let Some(attr) = leaf.get(b"attr".as_slice()).and_then(BencodeValue::as_str) {
                if attr.contains('l') {
                    return Err(Error::Invalid("symlink torrents are rejected".into()));
                }
            }
            let length = leaf
                .get(b"length".as_slice())
                .and_then(BencodeValue::as_u64)
                .ok_or_else(|| Error::Invalid("v2 file leaf missing length".into()))?;
            let pieces_root = if length > 0 {
                let raw = leaf
                    .get(b"pieces root".as_slice())
                    .and_then(BencodeValue::as_bytes)
                    .ok_or_else(|| {
                        Error::Invalid("non-empty v2 file missing pieces root".into())
                    })?;
                if raw.len() != 32 {
                    return Err(Error::Invalid("v2 pieces root must be 32 bytes".into()));
                }
                let mut arr = [0u8; 32];
                arr.copy_from_slice(raw);
                Some(arr)
            } else {
                None
            };
            let path = next_prefix.join("/");
            validate_path(&path)?;
            if out.len() >= MAX_FILES {
                return Err(Error::Invalid("torrent exceeds max file limit".into()));
            }
            out.push(WalkedV2File {
                path,
                length,
                pieces_root,
            });
        } else {
            walk_v2_file_tree(child_dict, &next_prefix, depth + 1, out)?;
        }
    }
    Ok(())
}

/// Parse a raw bencoded `info` dictionary (e.g. from BEP 9 `ut_metadata` or inside `.torrent`),
/// validating hashes against `expected_v1` / `expected_v2` if supplied.
pub fn parse_info_dict(
    raw_info_bytes: &[u8],
    expected_v1: Option<[u8; 20]>,
    expected_v2: Option<[u8; 32]>,
) -> Result<PureMetadata> {
    if raw_info_bytes.is_empty() || raw_info_bytes.len() > MAX_METADATA_BYTES {
        return Err(Error::Invalid("info dict empty or exceeds 16 MiB".into()));
    }
    let val = bencode::decode(raw_info_bytes)?;
    let info = val
        .as_dict()
        .ok_or_else(|| Error::Invalid("torrent info is not a bencode dict".into()))?;

    let meta_version = info
        .get(b"meta version".as_slice())
        .and_then(BencodeValue::as_int)
        .unwrap_or(1);
    let file_tree = info
        .get(b"file tree".as_slice())
        .and_then(BencodeValue::as_dict);
    let has_v2 = meta_version >= 2 && file_tree.is_some();

    let v1_pieces_raw = info
        .get(b"pieces".as_slice())
        .and_then(BencodeValue::as_bytes);
    let has_v1 = v1_pieces_raw.is_some_and(|p| !p.is_empty());

    if !has_v1 && !has_v2 {
        return Err(Error::Invalid(
            "torrent info has neither v1 pieces nor v2 file tree".into(),
        ));
    }

    let computed_v1: Option<[u8; 20]> = if has_v1 {
        Some(Sha1::digest(raw_info_bytes).into())
    } else {
        None
    };
    let computed_v2: Option<[u8; 32]> = if has_v2 {
        Some(Sha256::digest(raw_info_bytes).into())
    } else {
        None
    };

    if let Some(exp1) = expected_v1 {
        if computed_v1 != Some(exp1) {
            return Err(Error::Invalid("v1 infohash SHA-1 mismatch".into()));
        }
    }
    if let Some(exp2) = expected_v2 {
        if computed_v2 != Some(exp2) {
            return Err(Error::Invalid("v2 infohash SHA-256 mismatch".into()));
        }
    }

    let piece_length = info
        .get(b"piece length".as_slice())
        .and_then(BencodeValue::as_u64)
        .ok_or_else(|| Error::Invalid("torrent info missing piece length".into()))?
        as usize;
    let max_piece = if has_v2 {
        MAX_PACKED_PIECE
    } else {
        MAX_READ_BYTES
    };
    if !(MERKLE_BLOCK_SIZE..=max_piece).contains(&piece_length) {
        return Err(Error::Invalid(format!(
            "piece length {piece_length} outside 16 KiB..={max_piece} bytes"
        )));
    }
    if has_v2 && !piece_length.is_power_of_two() {
        return Err(Error::Invalid(
            "v2 piece length must be a power of two".into(),
        ));
    }

    let name_bytes = info
        .get(b"name.utf-8".as_slice())
        .or_else(|| info.get(b"name".as_slice()))
        .and_then(BencodeValue::as_bytes)
        .ok_or_else(|| Error::Invalid("torrent info missing name".into()))?;
    let name = std::str::from_utf8(name_bytes)
        .map_err(|_| Error::Invalid("non-UTF8 torrent name".into()))?
        .trim()
        .to_string();
    validate_component(&name)?;

    let is_private = info
        .get(b"private".as_slice())
        .and_then(BencodeValue::as_int)
        == Some(1);

    let version = match (has_v1, has_v2) {
        (true, true) => TorrentVersion::Hybrid,
        (true, false) => TorrentVersion::V1,
        (false, true) => TorrentVersion::V2,
        (false, false) => unreachable!(),
    };

    let mut files = Vec::new();
    let mut raw_span_files = Vec::new();
    let mut v2_verifiers = HashMap::new();
    let mut v2_piece_map = HashMap::new();
    let is_multi_file: bool;
    let piece_hashes_v1: Option<Vec<[u8; 20]>>;
    let num_pieces: usize;
    let total_length: u64;

    if has_v2 && !has_v1 {
        let mut walked = Vec::new();
        walk_v2_file_tree(file_tree.unwrap(), &[], 0, &mut walked)?;
        if walked.is_empty() {
            return Err(Error::Invalid(
                "v2 torrent file tree contains no files".into(),
            ));
        }
        // In v2, a single file has 1 entry at top-level with no subdirectory or matching name;
        // multi-file if >1 entries or nested path.
        is_multi_file = walked.len() > 1 || walked[0].path.contains('/');
        let mut piece_cursor = 0usize;
        let mut offset = 0u64;
        for (idx, wf) in walked.iter().enumerate() {
            let file_offset = if wf.length > 0 {
                (piece_cursor as u64) * (piece_length as u64)
            } else {
                offset
            };
            let full_path = if is_multi_file {
                format!("{name}/{}", wf.path)
            } else {
                wf.path.clone()
            };
            validate_path(&full_path)?;
            files.push(TorrentFileEntry {
                index: idx,
                path: full_path.clone(),
                length: wf.length,
                offset: file_offset,
                pieces_root: wf.pieces_root,
            });
            raw_span_files.push(RawSpanFile {
                path: wf.path.clone(),
                length: wf.length,
                offset: file_offset,
                is_pad: false,
            });
            if wf.length > 0 {
                let root = wf.pieces_root.unwrap();
                let verifier = FileMerkleVerifier::new(root, wf.length, piece_length)?;
                for rp in 0..verifier.file_num_pieces {
                    let rem = wf.length - (rp as u64) * (piece_length as u64);
                    let plen = rem.min(piece_length as u64) as usize;
                    v2_piece_map.insert(
                        piece_cursor + rp,
                        V2PieceInfo {
                            file_index: idx,
                            rel_piece: rp,
                            piece_length: plen,
                        },
                    );
                }
                piece_cursor += verifier.file_num_pieces;
                v2_verifiers.insert(idx, verifier);
                let aligned_end = (piece_cursor as u64) * (piece_length as u64);
                let file_end = file_offset + wf.length;
                if walked.len() > 1 && aligned_end > file_end {
                    raw_span_files.push(RawSpanFile {
                        path: format!(".pad/{}", aligned_end - file_end),
                        length: aligned_end - file_end,
                        offset: file_end,
                        is_pad: true,
                    });
                    offset = aligned_end;
                } else {
                    offset = file_end;
                }
            }
        }
        piece_hashes_v1 = None;
        num_pieces = piece_cursor;
        total_length = offset;
    } else {
        let pieces_raw = v1_pieces_raw.unwrap();
        if pieces_raw.len() % 20 != 0 {
            return Err(Error::Invalid(
                "v1 pieces length is not a multiple of 20".into(),
            ));
        }
        let mut hashes = Vec::with_capacity(pieces_raw.len() / 20);
        for chunk in pieces_raw.chunks_exact(20) {
            let mut h = [0u8; 20];
            h.copy_from_slice(chunk);
            hashes.push(h);
        }
        num_pieces = hashes.len();
        piece_hashes_v1 = Some(hashes);

        let mut offset = 0u64;
        if let Some(file_list) = info
            .get(b"files".as_slice())
            .and_then(BencodeValue::as_list)
        {
            is_multi_file = true;
            if file_list.len() > MAX_FILES {
                return Err(Error::Invalid("torrent exceeds max file limit".into()));
            }
            for item in file_list {
                let fd = item
                    .as_dict()
                    .ok_or_else(|| Error::Invalid("torrent files entry is not a dict".into()))?;
                let len = fd
                    .get(b"length".as_slice())
                    .and_then(BencodeValue::as_u64)
                    .ok_or_else(|| Error::Invalid("torrent file missing length".into()))?;
                let attr = fd
                    .get(b"attr".as_slice())
                    .and_then(BencodeValue::as_str)
                    .unwrap_or_default();
                if attr.contains('l') {
                    return Err(Error::Invalid("symlink torrents are rejected".into()));
                }
                let path_list = fd
                    .get(b"path.utf-8".as_slice())
                    .or_else(|| fd.get(b"path".as_slice()))
                    .and_then(BencodeValue::as_list)
                    .ok_or_else(|| Error::Invalid("torrent file missing path".into()))?;
                let mut parts = Vec::with_capacity(path_list.len());
                for seg_val in path_list {
                    let seg_bytes = seg_val.as_bytes().ok_or_else(|| {
                        Error::Invalid("torrent path segment is not bytes".into())
                    })?;
                    let seg = std::str::from_utf8(seg_bytes)
                        .map_err(|_| Error::Invalid("non-UTF8 torrent path segment".into()))?;
                    if !seg.is_empty() {
                        validate_component(seg)?;
                        parts.push(seg.to_string());
                    }
                }
                if parts.is_empty() {
                    return Err(Error::Invalid("empty torrent file path".into()));
                }
                let is_pad = attr.contains('p') || parts[0] == ".pad";
                let rel_path = parts.join("/");
                raw_span_files.push(RawSpanFile {
                    path: rel_path.clone(),
                    length: len,
                    offset,
                    is_pad,
                });
                if !is_pad {
                    let full_path = format!("{name}/{rel_path}");
                    validate_path(&full_path)?;
                    files.push(TorrentFileEntry {
                        index: files.len(),
                        path: full_path,
                        length: len,
                        offset,
                        pieces_root: None,
                    });
                }
                offset = offset
                    .checked_add(len)
                    .ok_or_else(|| Error::Invalid("torrent total size overflow".into()))?;
            }
        } else {
            is_multi_file = false;
            let len = info
                .get(b"length".as_slice())
                .and_then(BencodeValue::as_u64)
                .ok_or_else(|| Error::Invalid("single-file torrent missing length".into()))?;
            files.push(TorrentFileEntry {
                index: 0,
                path: name.clone(),
                length: len,
                offset: 0,
                pieces_root: None,
            });
            raw_span_files.push(RawSpanFile {
                path: name.clone(),
                length: len,
                offset: 0,
                is_pad: false,
            });
            offset = len;
        }
        total_length = offset;

        // Hybrid overlay: attach v2 Merkle verifiers if file tree matches piece alignment.
        if has_v2 {
            if let Some(ft) = file_tree {
                let mut walked = Vec::new();
                if walk_v2_file_tree(ft, &[], 0, &mut walked).is_ok() {
                    let by_rel: HashMap<String, Option<[u8; 32]>> = walked
                        .iter()
                        .map(|w| (w.path.clone(), w.pieces_root))
                        .collect();
                    let single_root = if walked.len() == 1 {
                        walked[0].pieces_root
                    } else {
                        None
                    };
                    for f in &mut files {
                        let rel = f.path.strip_prefix(&format!("{name}/")).unwrap_or(&f.path);
                        let root_opt = by_rel.get(rel).copied().flatten().or(single_root);
                        if let Some(root) = root_opt {
                            if f.length > 0 && f.offset % (piece_length as u64) == 0 {
                                if let Ok(v) = FileMerkleVerifier::new(root, f.length, piece_length)
                                {
                                    let start_piece = (f.offset / (piece_length as u64)) as usize;
                                    for rp in 0..v.file_num_pieces {
                                        let rem = f.length - (rp as u64) * (piece_length as u64);
                                        v2_piece_map.insert(
                                            start_piece + rp,
                                            V2PieceInfo {
                                                file_index: f.index,
                                                rel_piece: rp,
                                                piece_length: rem.min(piece_length as u64) as usize,
                                            },
                                        );
                                    }
                                    f.pieces_root = Some(root);
                                    v2_verifiers.insert(f.index, v);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if files.is_empty() {
        return Err(Error::Invalid(
            "torrent contains no non-padding files".into(),
        ));
    }

    Ok(PureMetadata {
        name,
        version,
        is_multi_file,
        is_private,
        piece_length,
        num_pieces,
        total_length,
        info_hash_v1: computed_v1,
        info_hash_v2: computed_v2,
        files,
        raw_span_files,
        piece_hashes_v1,
        v2_verifiers,
        v2_piece_map,
        trackers: Vec::new(),
        web_seeds: Vec::new(),
        raw_info_bytes: raw_info_bytes.to_vec(),
        raw_torrent_bytes: None,
    })
}

/// Parse a complete `.torrent` file (v1, v2, or hybrid), including trackers, web seeds, and v2 piece layers.
pub fn parse_torrent_bytes(bytes: &[u8]) -> Result<PureMetadata> {
    if bytes.is_empty() || bytes.len() > MAX_TORRENT_FILE_BYTES {
        return Err(Error::Invalid(
            "torrent file is empty or exceeds 20 MiB limit".into(),
        ));
    }
    let (root_val, info_range) = bencode::decode_with_info_range(bytes)?;
    let root = root_val
        .as_dict()
        .ok_or_else(|| Error::Invalid(".torrent root is not a bencode dict".into()))?;
    let (info_start, info_end) =
        info_range.ok_or_else(|| Error::Invalid(".torrent missing info dict".into()))?;
    let raw_info = &bytes[info_start..info_end];

    let mut meta = parse_info_dict(raw_info, None, None)?;

    // Trackers: announce + announce-list
    let mut seen_tr = HashSet::new();
    if let Some(a) = root
        .get(b"announce".as_slice())
        .and_then(BencodeValue::as_str)
    {
        let t = a.trim().to_string();
        if !t.is_empty() && seen_tr.insert(t.clone()) {
            meta.trackers.push(t);
        }
    }
    if let Some(list) = root
        .get(b"announce-list".as_slice())
        .and_then(BencodeValue::as_list)
    {
        for tier in list {
            if let Some(inner) = tier.as_list() {
                for item in inner {
                    if let Some(s) = item.as_str() {
                        let t = s.trim().to_string();
                        if !t.is_empty() && seen_tr.insert(t.clone()) {
                            meta.trackers.push(t);
                        }
                    }
                }
            } else if let Some(s) = tier.as_str() {
                let t = s.trim().to_string();
                if !t.is_empty() && seen_tr.insert(t.clone()) {
                    meta.trackers.push(t);
                }
            }
        }
    }

    // WebSeeds: url-list
    let mut seen_ws = HashSet::new();
    if let Some(ul) = root.get(b"url-list".as_slice()) {
        if let Some(s) = ul.as_str() {
            let t = s.trim().to_string();
            if !t.is_empty() && seen_ws.insert(t.clone()) {
                meta.web_seeds.push(t);
            }
        } else if let Some(items) = ul.as_list() {
            for item in items {
                if let Some(s) = item.as_str() {
                    let t = s.trim().to_string();
                    if !t.is_empty() && seen_ws.insert(t.clone()) {
                        meta.web_seeds.push(t);
                    }
                }
            }
        }
    }

    // Load v2 piece layers if present
    if let Some(layers) = root
        .get(b"piece layers".as_slice())
        .and_then(BencodeValue::as_dict)
    {
        for (root_bytes, layer_val) in layers {
            if root_bytes.len() != 32 {
                continue;
            }
            let Some(layer_bytes) = layer_val.as_bytes() else {
                continue;
            };
            let mut key = [0u8; 32];
            key.copy_from_slice(root_bytes);
            for verifier in meta.v2_verifiers.values_mut() {
                if verifier.pieces_root == key {
                    verifier.load_piece_layer(layer_bytes)?;
                }
            }
        }
    }

    meta.raw_torrent_bytes = Some(bytes.to_vec());
    Ok(meta)
}

fn insert_v2_file_tree_entry(
    tree: &mut BTreeMap<Vec<u8>, BencodeValue>,
    segments: &[&str],
    length: u64,
    pieces_root: Option<[u8; 32]>,
) {
    if segments.len() == 1 {
        let mut leaf_meta = BTreeMap::new();
        leaf_meta.insert(b"length".to_vec(), BencodeValue::Int(length as i64));
        if let Some(root) = pieces_root {
            leaf_meta.insert(b"pieces root".to_vec(), BencodeValue::Bytes(root.to_vec()));
        }
        let mut leaf_wrap = BTreeMap::new();
        leaf_wrap.insert(Vec::new(), BencodeValue::Dict(leaf_meta));
        tree.insert(
            segments[0].as_bytes().to_vec(),
            BencodeValue::Dict(leaf_wrap),
        );
    } else {
        let entry = tree
            .entry(segments[0].as_bytes().to_vec())
            .or_insert_with(|| BencodeValue::Dict(BTreeMap::new()));
        if let BencodeValue::Dict(ref mut sub) = entry {
            insert_v2_file_tree_entry(sub, &segments[1..], length, pieces_root);
        }
    }
}

/// Model Packing Standard v1.1 uses the same layout for any local folder.
/// A pinned repository is explicit. Never infer a revision from file contents.
pub fn packing_name(input: &str) -> String {
    let Some((repo, commit)) = input.rsplit_once('@') else {
        return input.to_owned();
    };
    if !matches!(commit.len(), 12 | 40)
        || !commit.bytes().all(|c| c.is_ascii_hexdigit())
        || repo.split('/').count() > 2
        || !repo.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        })
    {
        return input.to_owned();
    }
    format!(
        "{}@{}",
        repo.replace('/', "--"),
        commit[..12].to_ascii_lowercase()
    )
}

const MAX_PACKED_PIECE: usize = 1 << 28;

fn packing_piece_length(total: u64) -> usize {
    let mut size = 1u64 << 18;
    while size < 1 << 26 && total > 2000 * size {
        size *= 2;
    }
    while size < MAX_PACKED_PIECE as u64 && total > 57_000 * size {
        size *= 2;
    }
    size as usize
}

/// Create v1, v2 or hybrid metadata. Pass None for standard hybrid packing.
/// Explicit piece sizes preserve the previous layout for rebuilding existing swarms.
pub async fn create_torrent_from_snapshot(
    snapshot: &Snapshot,
    format: PureFormat,
    piece_length: impl Into<Option<usize>>,
) -> Result<PureMetadata> {
    let piece_length = piece_length.into();
    let packed = format == PureFormat::Hybrid && piece_length.is_none();
    let mut files: Vec<_> = snapshot.files().iter().collect();
    let loose = files.len() == 1 && !files[0].path.contains('/');
    if packed {
        files.retain(|file| file.path.split('/').nth(1) != Some(".pad"));
        files.sort_by(|a, b| a.path.split('/').cmp(b.path.split('/')));
    }
    let total = files
        .iter()
        .try_fold(0u64, |sum, f| sum.checked_add(f.size))
        .ok_or_else(|| Error::Invalid("torrent total size overflow".into()))?;
    if total == 0 {
        return Err(Error::Invalid(
            "cannot export an empty snapshot or one containing only empty files".into(),
        ));
    }
    let piece_length = piece_length.unwrap_or_else(|| {
        if packed {
            packing_piece_length(total)
        } else {
            262144
        }
    });
    if !packed
        && (!(MERKLE_BLOCK_SIZE..=MAX_READ_BYTES).contains(&piece_length)
            || !piece_length.is_power_of_two())
    {
        return Err(Error::Invalid(
            "piece size must be a power of two between 16 KiB and 16 MiB".into(),
        ));
    }
    let is_single = loose && !packed;
    let root_name = files[0].path.split('/').next().unwrap().to_string();

    let want_v1 = matches!(format, PureFormat::V1 | PureFormat::Hybrid);
    let want_v2 = matches!(format, PureFormat::V2 | PureFormat::Hybrid);
    let align_files_to_piece = matches!(format, PureFormat::Hybrid);

    let mut v1_pieces = Vec::new();
    let mut sha1 = Sha1::new();
    let mut filled = 0usize;
    let mut pad_index = 0;
    let mut v1_file_dicts = Vec::new();
    let mut v2_file_tree: BTreeMap<Vec<u8>, BencodeValue> = BTreeMap::new();
    let mut piece_layers: BTreeMap<Vec<u8>, BencodeValue> = BTreeMap::new();

    for (idx, f) in files.iter().enumerate() {
        let rel_path = if loose {
            f.path.as_str()
        } else {
            f.path
                .strip_prefix(&format!("{root_name}/"))
                .unwrap_or(&f.path)
        };
        let segs: Vec<&str> = rel_path.split('/').collect();

        // Stream file in chunks to compute v1 SHA-1 pieces and/or v2 16 KiB Merkle blocks.
        let mut v2_blocks = Vec::new();
        let mut pos = 0u64;
        while pos < f.size {
            let chunk_len = ((f.size - pos).min(piece_length.min(1024 * 1024) as u64)) as usize;
            let bytes = snapshot.source.read(f.index, pos, chunk_len).await?;
            if bytes.len() != chunk_len {
                return Err(Error::Content);
            }
            if want_v2 {
                let mut off = 0;
                while off < bytes.len() {
                    let end = (off + MERKLE_BLOCK_SIZE).min(bytes.len());
                    v2_blocks.push(Sha256::digest(&bytes[off..end]).into());
                    off = end;
                }
            }
            if want_v1 {
                let mut rest = bytes.as_slice();
                while !rest.is_empty() {
                    let take = (piece_length - filled).min(rest.len());
                    sha1.update(&rest[..take]);
                    rest = &rest[take..];
                    filled += take;
                    if filled == piece_length {
                        v1_pieces.extend_from_slice(&sha1.finalize_reset());
                        filled = 0;
                    }
                }
            }
            pos += chunk_len as u64;
        }

        if want_v2 {
            let pieces_root = if f.size > 0 {
                let (root, layer) = compute_file_v2_hashes(&v2_blocks, f.size, piece_length)?;
                if let Some(lb) = layer {
                    piece_layers.insert(root.to_vec(), BencodeValue::Bytes(lb));
                }
                Some(root)
            } else {
                None
            };
            insert_v2_file_tree_entry(&mut v2_file_tree, &segs, f.size, pieces_root);
        }

        if want_v1 && !is_single {
            let mut fd = BTreeMap::new();
            fd.insert(b"length".to_vec(), BencodeValue::Int(f.size as i64));
            fd.insert(
                b"path".to_vec(),
                BencodeValue::List(
                    segs.iter()
                        .map(|s| BencodeValue::Bytes(s.as_bytes().to_vec()))
                        .collect(),
                ),
            );
            v1_file_dicts.push(BencodeValue::Dict(fd));

            // Standard packing pads every unaligned file (including the last)
            // in a multi-file set. Only pads get a consecutive number.
            if align_files_to_piece
                && filled > 0
                && (idx + 1 < files.len() || (packed && files.len() > 1))
            {
                let pad_len = piece_length - filled;
                let mut remaining = pad_len;
                const ZEROES: [u8; MERKLE_BLOCK_SIZE] = [0; MERKLE_BLOCK_SIZE];
                while remaining > 0 {
                    let take = remaining.min(ZEROES.len());
                    sha1.update(&ZEROES[..take]);
                    remaining -= take;
                }
                v1_pieces.extend_from_slice(&sha1.finalize_reset());
                filled = 0;
                pad_index += 1;
                let pad_name = if packed {
                    format!("{pad_index}-{pad_len}")
                } else {
                    pad_len.to_string()
                };
                let mut pad_fd = BTreeMap::new();
                pad_fd.insert(b"attr".to_vec(), BencodeValue::Bytes(b"p".to_vec()));
                pad_fd.insert(b"length".to_vec(), BencodeValue::Int(pad_len as i64));
                pad_fd.insert(
                    b"path".to_vec(),
                    BencodeValue::List(vec![
                        BencodeValue::Bytes(b".pad".to_vec()),
                        BencodeValue::Bytes(pad_name.into_bytes()),
                    ]),
                );
                v1_file_dicts.push(BencodeValue::Dict(pad_fd));
            }
        }
    }

    if want_v1 && filled > 0 {
        v1_pieces.extend_from_slice(&sha1.finalize());
    }

    let mut info = BTreeMap::new();
    info.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(root_name.into_bytes()),
    );
    info.insert(
        b"piece length".to_vec(),
        BencodeValue::Int(piece_length as i64),
    );
    if want_v1 {
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(v1_pieces));
        if is_single {
            info.insert(b"length".to_vec(), BencodeValue::Int(files[0].size as i64));
        } else {
            info.insert(b"files".to_vec(), BencodeValue::List(v1_file_dicts));
        }
    }
    if want_v2 {
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(v2_file_tree));
    }

    let mut root = BTreeMap::new();
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));
    if want_v2 && !piece_layers.is_empty() {
        root.insert(b"piece layers".to_vec(), BencodeValue::Dict(piece_layers));
    }
    let bytes = bencode::encode(&BencodeValue::Dict(root));
    parse_torrent_bytes(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::{HashTree, HashTreeConfig, MemoryStore};
    use std::sync::Arc;

    #[tokio::test]
    async fn standard_packing_matches_pirateface_and_preserves_source_paths() {
        use hashtree_core::{DirEntry, LinkType};
        let store = Arc::new(MemoryStore::new());
        let tree = HashTree::new(HashTreeConfig::new(store.clone()).public());
        let (x, _) = tree.put_file(&vec![b'x'; 16385]).await.unwrap();
        let (hello, _) = tree.put_file(b"hello").await.unwrap();
        let a = tree
            .put_directory(vec![DirEntry::from_cid("b", &x).with_size(16385)])
            .await
            .unwrap();
        let root = tree
            .put_directory(vec![
                DirEntry::from_cid("a.txt", &hello).with_size(5),
                DirEntry::from_cid("a", &a)
                    .with_size(16385)
                    .with_link_type(LinkType::Dir),
            ])
            .await
            .unwrap();
        let name =
            packing_name("unsloth/Qwen4-35B-A3B-GGUF@3EF64303ABD0e81681d257437fc35d1ab0d49519");
        assert_eq!(name, "unsloth--Qwen4-35B-A3B-GGUF@3ef64303abd0");
        let snap = Snapshot::new(store.clone(), root, &name, false)
            .await
            .unwrap();
        let meta = create_torrent_from_snapshot(&snap, PureFormat::Hybrid, None)
            .await
            .unwrap();
        assert_eq!(meta.raw_info_bytes.len(), 477);
        assert_eq!(
            hex::encode(meta.info_hash_v1.unwrap()),
            "74315edc8eadb7c1473b4d10134190175f932a36"
        );
        assert_eq!(
            hex::encode(meta.info_hash_v2.unwrap()),
            "d0ec013e7d72f63c5e181f81e1d0defffdb2a0343fb1d72621c678af412d0815"
        );
        crate::store_v2_torrent_from_snapshot(store.as_ref(), &snap, &meta)
            .await
            .unwrap();
        #[cfg(feature = "libtorrent")]
        {
            let native = crate::Metadata::create(snap, crate::Format::Hybrid, None)
                .await
                .unwrap();
            assert_eq!(
                native.torrent_bytes().unwrap(),
                meta.torrent_bytes().unwrap()
            );
        }
        let single = Snapshot::new(store.clone(), hello, "hello.txt", false)
            .await
            .unwrap();
        let one = create_torrent_from_snapshot(&single, PureFormat::Hybrid, None)
            .await
            .unwrap();
        assert!(one.is_multi_file);
        assert_eq!(one.files[0].path, "hello.txt/hello.txt");
        assert_eq!(one.total_length, 5);
        assert_eq!(one.raw_span_files.len(), 1);
        crate::store_v2_torrent_from_snapshot(store.as_ref(), &single, &one)
            .await
            .unwrap();
        #[cfg(feature = "libtorrent")]
        {
            let native = crate::Metadata::create(single, crate::Format::Hybrid, None)
                .await
                .unwrap();
            assert_eq!(native.files()[0].path, one.files[0].path);
        }
    }

    #[test]
    fn canonical_piece_lengths_and_names() {
        for (limit, shift) in [
            (2000u64, 18),
            (2000, 24),
            (2000, 25),
            (57000, 26),
            (57000, 27),
        ] {
            let n = limit << shift;
            assert_eq!(packing_piece_length(n), 1 << shift);
            assert_eq!(packing_piece_length(n + 1), 2 << shift);
        }
        assert_eq!(packing_piece_length(u64::MAX), 1 << 28);
        assert_eq!(packing_name("Music - Live"), "Music - Live");
        assert_eq!(packing_name("org/repo@main"), "org/repo@main");
    }

    #[test]
    fn parses_v1_v2_and_hybrid_magnets() {
        let m = parse_magnet(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&xt=urn:btmh:1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=hello%20world&tr=udp://t.example:1337&x.pe=1.2.3.4:6881",
        )
        .unwrap();
        assert!(m.info_hash_v1.is_some());
        assert!(m.info_hash_v2.is_some());
        assert_eq!(m.display_name.as_deref(), Some("hello world"));
        assert_eq!(m.trackers, vec!["udp://t.example:1337"]);
        assert_eq!(
            m.peers,
            vec![SocketAddrV4::new(Ipv4Addr::new(1, 2, 3, 4), 6881)]
        );

        // Base32 magnet (32 'A's = 20 zero bytes)
        let m32 = parse_magnet("magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").unwrap();
        assert_eq!(m32.info_hash_v1, Some([0u8; 20]));
    }

    #[tokio::test]
    async fn creates_and_parses_v1_v2_and_hybrid_torrents_from_snapshot() {
        let store = Arc::new(MemoryStore::new());
        let tree = HashTree::new(HashTreeConfig::new(store.clone()).public());
        let data = vec![0x5au8; 40_000];
        let (cid, _size) = tree.put_file(&data).await.unwrap();
        let snap = Snapshot::new(store, cid, "sample.bin", false)
            .await
            .unwrap();

        for fmt in [PureFormat::V1, PureFormat::V2, PureFormat::Hybrid] {
            let meta = create_torrent_from_snapshot(&snap, fmt, 16 * 1024)
                .await
                .unwrap();
            let raw = meta.torrent_bytes().unwrap();
            let reparsed = parse_torrent_bytes(raw).unwrap();
            assert_eq!(reparsed.files.len(), 1);
            assert_eq!(reparsed.files[0].path, "sample.bin");
            assert_eq!(reparsed.files[0].length, 40_000);
            assert_eq!(reparsed.info_hash_v1, meta.info_hash_v1);
            assert_eq!(reparsed.info_hash_v2, meta.info_hash_v2);
            if matches!(fmt, PureFormat::V2 | PureFormat::Hybrid) {
                let v = reparsed.v2_verifiers.get(&0).expect("v2 verifier");
                assert!(v.verify_piece(0, &data[0..16384]).unwrap());
                assert!(v.verify_piece(1, &data[16384..32768]).unwrap());
                assert!(v.verify_piece(2, &data[32768..]).unwrap());
            }
        }
    }
}
