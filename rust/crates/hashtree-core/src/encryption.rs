//! Explicit encryption suites with legacy CHK key compatibility and optional
//! raw DEFLATE leaf compression (`chk-deflate-v1` / `rnd-deflate-v1`).

use std::io::{Read, Write};

use flate2::{read::DeflateDecoder, write::DeflateEncoder, Compression};

use crate::crypto::{self, CryptoError, EncryptionKey};

/// Fixed maximum uncompressed byte length allowed for compressed leaf suites
/// (`chk-deflate-v1` and `rnd-deflate-v1`), per hashtree-spec.
pub const MAX_COMPRESSED_CHUNK_OUTPUT: usize = 8 * 1024 * 1024;

/// Pinned leaf writer compression policy:
/// - skip tiny chunks (< 2 KiB) where per-file browser decode overhead dominates
/// - for chunks >= 64 KiB, probe the first 32 KiB before compressing the whole chunk
/// - compress with pinned `flate2` pure-Rust (`miniz_oxide`) level 6
/// - emit compressed suite only when raw DEFLATE is at least 1/8 smaller
const COMPRESS_MIN_BYTES: usize = 2048;
const COMPRESS_PROBE_MIN_BYTES: usize = 64 * 1024;
const COMPRESS_PROBE_BYTES: usize = 32 * 1024;
const COMPRESS_LEVEL: u32 = 6;

/// Writer selection. New writes use versioned CHK keys by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EncryptionMode {
    LegacyChk,
    #[default]
    ChkV1,
    RndV1,
    ChkDeflateV1,
    RndDeflateV1,
}

impl EncryptionMode {
    pub const fn is_compressed(self) -> bool {
        matches!(self, Self::ChkDeflateV1 | Self::RndDeflateV1)
    }

    pub const fn is_randomized(self) -> bool {
        matches!(self, Self::RndV1 | Self::RndDeflateV1)
    }

    pub const fn uncompressed(self) -> Self {
        match self {
            Self::ChkDeflateV1 => Self::ChkV1,
            Self::RndDeflateV1 => Self::RndV1,
            other => other,
        }
    }

    pub const fn compressed(self) -> Self {
        match self {
            Self::ChkV1 | Self::ChkDeflateV1 => Self::ChkDeflateV1,
            Self::RndV1 | Self::RndDeflateV1 => Self::RndDeflateV1,
            Self::LegacyChk => Self::LegacyChk,
        }
    }
}

/// A validated legacy 32-byte key or a 33-byte suite-prefixed key.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectKey {
    bytes: [u8; 33],
    length: u8,
}

impl std::fmt::Debug for ObjectKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectKey")
            .field("mode", &self.mode())
            .finish_non_exhaustive()
    }
}

impl ObjectKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        match bytes.len() {
            32 => {}
            33 if matches!(bytes[0], 1..=4) => {}
            33 => return Err(CryptoError::UnsupportedSuite(bytes[0])),
            _ => return Err(CryptoError::InvalidKeyLength),
        }
        let mut stored = [0; 33];
        stored[..bytes.len()].copy_from_slice(bytes);
        Ok(Self {
            bytes: stored,
            length: bytes.len() as u8,
        })
    }

    pub fn from_hex(value: &str) -> Result<Self, CryptoError> {
        let bytes = hex::decode(value).map_err(|_| CryptoError::InvalidKeyLength)?;
        Self::from_bytes(&bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.length as usize]
    }

    pub fn mode(&self) -> EncryptionMode {
        if self.length == 32 {
            EncryptionMode::LegacyChk
        } else {
            match self.bytes[0] {
                1 => EncryptionMode::ChkV1,
                2 => EncryptionMode::RndV1,
                3 => EncryptionMode::ChkDeflateV1,
                4 => EncryptionMode::RndDeflateV1,
                _ => unreachable!("validated suite byte"),
            }
        }
    }

    pub fn raw_key(&self) -> EncryptionKey {
        self.as_bytes()[self.length as usize - 32..]
            .try_into()
            .expect("validated key")
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.as_bytes())
    }

    fn versioned(suite: u8, key: EncryptionKey) -> Self {
        let mut bytes = [0; 33];
        bytes[0] = suite;
        bytes[1..].copy_from_slice(&key);
        Self { bytes, length: 33 }
    }
}

impl From<EncryptionKey> for ObjectKey {
    fn from(key: EncryptionKey) -> Self {
        let mut bytes = [0; 33];
        bytes[..32].copy_from_slice(&key);
        Self { bytes, length: 32 }
    }
}

impl AsRef<[u8]> for ObjectKey {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

fn deflate_raw(plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
    if plaintext.len() > MAX_COMPRESSED_CHUNK_OUTPUT {
        return Err(CryptoError::CompressionFailed(format!(
            "chunk size {} exceeds max compressed chunk output {}",
            plaintext.len(),
            MAX_COMPRESSED_CHUNK_OUTPUT
        )));
    }
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(COMPRESS_LEVEL));
    encoder
        .write_all(plaintext)
        .map_err(|e| CryptoError::CompressionFailed(e.to_string()))?;
    encoder
        .finish()
        .map_err(|e| CryptoError::CompressionFailed(e.to_string()))
}

fn inflate_raw_bounded(
    compressed: &[u8],
    max_len: usize,
    expected_len: Option<usize>,
) -> Result<Vec<u8>, CryptoError> {
    let cap = max_len.min(MAX_COMPRESSED_CHUNK_OUTPUT);
    if let Some(expected) = expected_len {
        if expected > cap {
            return Err(CryptoError::DecompressionFailed(format!(
                "expected uncompressed size {} exceeds limit {}",
                expected, cap
            )));
        }
    }
    let mut decoder = DeflateDecoder::new(compressed);
    let mut out = Vec::with_capacity(expected_len.unwrap_or(0).min(64 * 1024));
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = decoder
            .read(&mut buf)
            .map_err(|e| CryptoError::DecompressionFailed(e.to_string()))?;
        if n == 0 {
            break;
        }
        let next_len = out.len().saturating_add(n);
        if next_len > cap {
            return Err(CryptoError::DecompressionFailed(format!(
                "decompressed output exceeds limit {}",
                cap
            )));
        }
        out.extend_from_slice(&buf[..n]);
    }
    if decoder.total_in() != compressed.len() as u64 {
        return Err(CryptoError::DecompressionFailed(
            "trailing bytes after deflate stream".into(),
        ));
    }
    if let Some(expected) = expected_len {
        if out.len() != expected {
            return Err(CryptoError::DecompressionFailed(format!(
                "decompressed size {} does not match expected {}",
                out.len(),
                expected
            )));
        }
    }
    Ok(out)
}

#[inline]
fn saves_enough(original_len: usize, compressed_len: usize) -> bool {
    (compressed_len as u128) * 8 <= (original_len as u128) * 7
}

/// Encrypt an object using the exact suite specified by `mode`.
pub fn encrypt_object(
    plaintext: &[u8],
    mode: EncryptionMode,
) -> Result<(Vec<u8>, ObjectKey), CryptoError> {
    match mode {
        EncryptionMode::LegacyChk | EncryptionMode::ChkV1 => {
            let (bytes, key) = crypto::encrypt_chk(plaintext)?;
            let key = if mode == EncryptionMode::LegacyChk {
                key.into()
            } else {
                ObjectKey::versioned(1, key)
            };
            Ok((bytes, key))
        }
        EncryptionMode::RndV1 => {
            let key = crypto::generate_key();
            Ok((
                crypto::encrypt(plaintext, &key)?,
                ObjectKey::versioned(2, key),
            ))
        }
        EncryptionMode::ChkDeflateV1 => {
            let deflated = deflate_raw(plaintext)?;
            let (bytes, key) = crypto::encrypt_chk(&deflated)?;
            Ok((bytes, ObjectKey::versioned(3, key)))
        }
        EncryptionMode::RndDeflateV1 => {
            let deflated = deflate_raw(plaintext)?;
            let key = crypto::generate_key();
            Ok((
                crypto::encrypt(&deflated, &key)?,
                ObjectKey::versioned(4, key),
            ))
        }
    }
}

/// Encrypt a leaf data chunk, applying the pinned compression policy when
/// `compress` is enabled (or when `mode` is already a compressed suite).
/// Falls back to the corresponding uncompressed suite for tiny, oversized, or
/// poorly compressible chunks.
pub fn encrypt_leaf_object(
    plaintext: &[u8],
    mode: EncryptionMode,
    compress: bool,
) -> Result<(Vec<u8>, ObjectKey), CryptoError> {
    if !compress && !mode.is_compressed() {
        return encrypt_object(plaintext, mode);
    }
    let base = mode.uncompressed();
    let target = base.compressed();
    if !target.is_compressed()
        || plaintext.len() < COMPRESS_MIN_BYTES
        || plaintext.len() > MAX_COMPRESSED_CHUNK_OUTPUT
    {
        return encrypt_object(plaintext, base);
    }
    if plaintext.len() >= COMPRESS_PROBE_MIN_BYTES {
        let probe = deflate_raw(&plaintext[..COMPRESS_PROBE_BYTES])?;
        if !saves_enough(COMPRESS_PROBE_BYTES, probe.len()) {
            return encrypt_object(plaintext, base);
        }
    }
    let deflated = deflate_raw(plaintext)?;
    if !saves_enough(plaintext.len(), deflated.len()) {
        return encrypt_object(plaintext, base);
    }
    match target {
        EncryptionMode::ChkDeflateV1 => {
            let (bytes, key) = crypto::encrypt_chk(&deflated)?;
            Ok((bytes, ObjectKey::versioned(3, key)))
        }
        EncryptionMode::RndDeflateV1 => {
            let key = crypto::generate_key();
            Ok((
                crypto::encrypt(&deflated, &key)?,
                ObjectKey::versioned(4, key),
            ))
        }
        _ => encrypt_object(plaintext, base),
    }
}

pub fn decrypt_object(bytes: &[u8], key: &ObjectKey) -> Result<Vec<u8>, CryptoError> {
    decrypt_object_with_expected_size(bytes, key, None)
}

/// Decrypt an object, enforcing both the fixed 8 MiB hard cap and (when given
/// from a parent link `s`) an exact uncompressed byte length for compressed suites.
pub fn decrypt_object_with_expected_size(
    bytes: &[u8],
    key: &ObjectKey,
    expected_size: Option<u64>,
) -> Result<Vec<u8>, CryptoError> {
    match key.mode() {
        EncryptionMode::LegacyChk | EncryptionMode::ChkV1 => {
            crypto::decrypt_chk(bytes, &key.raw_key())
        }
        EncryptionMode::RndV1 => crypto::decrypt(bytes, &key.raw_key()),
        EncryptionMode::ChkDeflateV1 | EncryptionMode::RndDeflateV1 => {
            let (limit, expected) = match expected_size {
                Some(size) => {
                    if size > MAX_COMPRESSED_CHUNK_OUTPUT as u64 {
                        return Err(CryptoError::DecompressionFailed(format!(
                            "declared uncompressed size {} exceeds limit {}",
                            size, MAX_COMPRESSED_CHUNK_OUTPUT
                        )));
                    }
                    (size as usize, Some(size as usize))
                }
                None => (MAX_COMPRESSED_CHUNK_OUTPUT, None),
            };
            let deflated = if key.mode() == EncryptionMode::ChkDeflateV1 {
                crypto::decrypt_chk(bytes, &key.raw_key())?
            } else {
                crypto::decrypt(bytes, &key.raw_key())?
            };
            inflate_raw_bounded(&deflated, limit, expected)
        }
    }
}

impl std::ops::Deref for ObjectKey {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl serde::Serialize for ObjectKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_bytes().serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for ObjectKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = Vec::<u8>::deserialize(deserializer)?;
        Self::from_bytes(&bytes).map_err(serde::de::Error::custom)
    }
}
