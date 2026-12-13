//! Git object types, hashing (SHA1DC / SHA-256), and serialization
//!
//! Git has four object types: blob, tree, commit, and tag.
//! Each is content-addressed by the hash of: "{type} {size}\0{content}"
//! using either SHA-1 (collision-detected via SHA1DC) or SHA-256.

use super::{Error, Result};
use flate2::read::ZlibDecoder;
use sha1collisiondetection::Sha1CD;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::{fmt, str::FromStr};

/// Git repository object hash format (`extensions.objectFormat`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ObjectFormat {
    #[default]
    Sha1,
    Sha256,
}

impl ObjectFormat {
    pub const fn as_str(&self) -> &'static str {
        match self {
            ObjectFormat::Sha1 => "sha1",
            ObjectFormat::Sha256 => "sha256",
        }
    }

    pub const fn oid_byte_len(&self) -> usize {
        match self {
            ObjectFormat::Sha1 => 20,
            ObjectFormat::Sha256 => 32,
        }
    }

    pub const fn oid_hex_len(&self) -> usize {
        self.oid_byte_len() * 2
    }

    pub const fn loose_suffix_len(&self) -> usize {
        self.oid_hex_len() - 2
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "sha1" => Some(ObjectFormat::Sha1),
            "sha256" => Some(ObjectFormat::Sha256),
            _ => None,
        }
    }

    pub const fn from_hex_len(len: usize) -> Option<Self> {
        match len {
            40 => Some(ObjectFormat::Sha1),
            64 => Some(ObjectFormat::Sha256),
            _ => None,
        }
    }

    pub const fn from_byte_len(len: usize) -> Option<Self> {
        match len {
            20 => Some(ObjectFormat::Sha1),
            32 => Some(ObjectFormat::Sha256),
            _ => None,
        }
    }

    /// Parse `extensions.objectformat` from `.git/config` contents.
    /// Defaults to `Sha1` when absent. Rejects unknown object formats.
    pub fn parse_git_config(config_text: &str) -> Result<Self> {
        let mut in_extensions = false;
        let mut found: Option<Self> = None;

        for raw_line in config_text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let section = line[1..line.len() - 1].trim().to_ascii_lowercase();
                in_extensions = section == "extensions";
                continue;
            }
            if !in_extensions {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                if key.trim().eq_ignore_ascii_case("objectformat") {
                    let value = value
                        .split(['#', ';'])
                        .next()
                        .unwrap_or("")
                        .trim()
                        .trim_matches('"');
                    let format = Self::from_name(value).ok_or_else(|| {
                        Error::InvalidObjectFormat(format!(
                            "unsupported Git objectFormat: {value}"
                        ))
                    })?;
                    found = Some(format);
                }
            }
        }

        Ok(found.unwrap_or(ObjectFormat::Sha1))
    }
}

impl fmt::Display for ObjectFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ObjectFormat {
    type Err = ();

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::from_name(s).ok_or(())
    }
}

/// Streaming Git object/checksum hasher using SHA1DC (for SHA-1) or SHA-256.
pub enum GitHasher {
    Sha1(Box<Sha1CD>),
    Sha256(Sha256),
}

impl GitHasher {
    pub fn new(format: ObjectFormat) -> Self {
        match format {
            ObjectFormat::Sha1 => Self::Sha1(Box::new(Sha1CD::default())),
            ObjectFormat::Sha256 => Self::Sha256(Sha256::new()),
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha1(hasher) => hasher.update(data),
            Self::Sha256(hasher) => hasher.update(data),
        }
    }

    pub fn finalize(self) -> Result<ObjectId> {
        match self {
            Self::Sha1(hasher) => {
                let digest = hasher
                    .finalize_cd()
                    .map_err(|err| Error::CollisionDetected(err.to_string()))?;
                let mut id = [0u8; 20];
                id.copy_from_slice(digest.as_slice());
                Ok(ObjectId::Sha1(id))
            }
            Self::Sha256(hasher) => {
                let digest = hasher.finalize();
                let mut id = [0u8; 32];
                id.copy_from_slice(digest.as_slice());
                Ok(ObjectId::Sha256(id))
            }
        }
    }
}

/// The four git object types
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectType {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl ObjectType {
    pub fn as_str(&self) -> &'static str {
        match self {
            ObjectType::Blob => "blob",
            ObjectType::Tree => "tree",
            ObjectType::Commit => "commit",
            ObjectType::Tag => "tag",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "blob" => Some(ObjectType::Blob),
            "tree" => Some(ObjectType::Tree),
            "commit" => Some(ObjectType::Commit),
            "tag" => Some(ObjectType::Tag),
            _ => None,
        }
    }
}

impl FromStr for ObjectType {
    type Err = ();

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::parse(s).ok_or(())
    }
}

impl fmt::Display for ObjectType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// A Git object ID (20-byte SHA-1 or 32-byte SHA-256)
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectId {
    Sha1([u8; 20]),
    Sha256([u8; 32]),
}

impl ObjectId {
    pub fn format(&self) -> ObjectFormat {
        match self {
            ObjectId::Sha1(_) => ObjectFormat::Sha1,
            ObjectId::Sha256(_) => ObjectFormat::Sha256,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            ObjectId::Sha1(bytes) => bytes,
            ObjectId::Sha256(bytes) => bytes,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        match bytes.len() {
            20 => {
                let mut arr = [0u8; 20];
                arr.copy_from_slice(bytes);
                Some(ObjectId::Sha1(arr))
            }
            32 => {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(bytes);
                Some(ObjectId::Sha256(arr))
            }
            _ => None,
        }
    }

    pub fn from_hex(hex_str: &str) -> Option<Self> {
        if !matches!(hex_str.len(), 40 | 64) {
            return None;
        }
        let bytes = hex::decode(hex_str).ok()?;
        Self::from_bytes(&bytes)
    }

    pub fn from_hex_for_format(hex_str: &str, format: ObjectFormat) -> Option<Self> {
        if hex_str.len() != format.oid_hex_len() {
            return None;
        }
        Self::from_hex(hex_str)
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.as_bytes())
    }

    /// Compute SHA-1 object ID from raw object data (type + content) with SHA1DC.
    ///
    /// Prefer [`Self::try_hash_object`] in production paths so SHA-1 collision
    /// attacks return an explicit error instead of a safe-hashed digest.
    pub fn hash_object(obj_type: ObjectType, content: &[u8]) -> Self {
        match Self::try_hash_object(ObjectFormat::Sha1, obj_type, content) {
            Ok(id) => id,
            Err(_) => {
                // Safe-hash fallback when collision is detected via the infallible helper
                let header = format!("{} {}\0", obj_type.as_str(), content.len());
                let mut hasher = Sha1CD::default();
                hasher.update(header.as_bytes());
                hasher.update(content);
                let mut out = sha1collisiondetection::Output::default();
                let _ = hasher.finalize_into_dirty_cd(&mut out);
                let mut id = [0u8; 20];
                id.copy_from_slice(out.as_slice());
                ObjectId::Sha1(id)
            }
        }
    }

    /// Compute object ID from raw object data for the given format, failing
    /// closed if SHA1DC detects a SHA-1 collision attack.
    pub fn try_hash_object(
        format: ObjectFormat,
        obj_type: ObjectType,
        content: &[u8],
    ) -> Result<Self> {
        let header = format!("{} {}\0", obj_type.as_str(), content.len());
        let mut hasher = GitHasher::new(format);
        hasher.update(header.as_bytes());
        hasher.update(content);
        hasher.finalize()
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({})", self.to_hex())
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_hex())
    }
}

/// Stream-decompress and verify a zlib-compressed loose Git object against
/// `expected_oid` using SHA1DC (for SHA-1) or SHA-256 without buffering the
/// full uncompressed payload in memory.
pub fn verify_compressed_loose_object(
    expected_oid: &ObjectId,
    compressed_data: &[u8],
) -> Result<()> {
    const MAX_HEADER_BYTES: usize = 64;
    let mut decoder = ZlibDecoder::new(compressed_data);
    let mut header = Vec::with_capacity(32);
    let mut byte = [0u8; 1];

    loop {
        let n = decoder.read(&mut byte).map_err(|e| {
            Error::InvalidObjectFormat(format!("invalid zlib stream for {expected_oid}: {e}"))
        })?;
        if n == 0 {
            return Err(Error::InvalidObjectFormat(format!(
                "missing NUL header terminator for {expected_oid}"
            )));
        }
        header.push(byte[0]);
        if byte[0] == 0 {
            break;
        }
        if header.len() > MAX_HEADER_BYTES {
            return Err(Error::InvalidObjectFormat(format!(
                "oversized loose object header for {expected_oid}"
            )));
        }
    }

    let header_str = std::str::from_utf8(&header[..header.len() - 1]).map_err(|_| {
        Error::InvalidObjectFormat(format!("non-UTF-8 loose object header for {expected_oid}"))
    })?;
    let (type_str, size_str) = header_str.split_once(' ').ok_or_else(|| {
        Error::InvalidObjectFormat(format!("malformed loose object header for {expected_oid}"))
    })?;
    if ObjectType::parse(type_str).is_none() {
        return Err(Error::InvalidObjectType(type_str.to_string()));
    }
    if size_str.is_empty()
        || !size_str.bytes().all(|b| b.is_ascii_digit())
        || (size_str.len() > 1 && size_str.starts_with('0'))
    {
        return Err(Error::InvalidObjectFormat(format!(
            "invalid loose object size {size_str:?} for {expected_oid}"
        )));
    }
    let declared_size: u64 = size_str.parse().map_err(|_| {
        Error::InvalidObjectFormat(format!(
            "invalid loose object size {size_str:?} for {expected_oid}"
        ))
    })?;

    let mut hasher = GitHasher::new(expected_oid.format());
    hasher.update(&header);

    let mut buf = [0u8; 64 * 1024];
    let mut actual_size: u64 = 0;
    loop {
        let n = decoder.read(&mut buf).map_err(|e| {
            Error::InvalidObjectFormat(format!("corrupt zlib body for {expected_oid}: {e}"))
        })?;
        if n == 0 {
            break;
        }
        actual_size = actual_size.checked_add(n as u64).ok_or_else(|| {
            Error::InvalidObjectFormat(format!("size overflow for {expected_oid}"))
        })?;
        if actual_size > declared_size {
            return Err(Error::InvalidObjectFormat(format!(
                "loose object size mismatch for {expected_oid}: declared {declared_size}, got > {declared_size}"
            )));
        }
        hasher.update(&buf[..n]);
    }

    if actual_size != declared_size {
        return Err(Error::InvalidObjectFormat(format!(
            "loose object size mismatch for {expected_oid}: declared {declared_size}, got {actual_size}"
        )));
    }

    let computed = hasher.finalize()?;
    if computed != *expected_oid {
        return Err(Error::InvalidObjectFormat(format!(
            "loose object hash mismatch: expected {expected_oid}, got {computed}"
        )));
    }

    Ok(())
}

/// A git object with type and content
#[derive(Debug, Clone)]
pub struct GitObject {
    pub obj_type: ObjectType,
    pub content: Vec<u8>,
}

impl GitObject {
    pub fn new(obj_type: ObjectType, content: Vec<u8>) -> Self {
        Self { obj_type, content }
    }

    pub fn id(&self) -> ObjectId {
        ObjectId::hash_object(self.obj_type, &self.content)
    }

    pub fn try_id(&self, format: ObjectFormat) -> Result<ObjectId> {
        ObjectId::try_hash_object(format, self.obj_type, &self.content)
    }

    /// Serialize to loose object format (for storage)
    pub fn to_loose_format(&self) -> Vec<u8> {
        let header = format!("{} {}\0", self.obj_type.as_str(), self.content.len());
        let mut data = header.into_bytes();
        data.extend_from_slice(&self.content);
        data
    }

    /// Parse from loose object format
    #[allow(dead_code)]
    pub fn from_loose_format(data: &[u8]) -> Result<Self> {
        let null_pos = data
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| Error::InvalidObjectFormat("missing null byte".into()))?;

        let header = std::str::from_utf8(&data[..null_pos])
            .map_err(|_| Error::InvalidObjectFormat("invalid header".into()))?;

        let mut parts = header.split(' ');
        let type_str = parts
            .next()
            .ok_or_else(|| Error::InvalidObjectFormat("missing type".into()))?;
        let size_str = parts
            .next()
            .ok_or_else(|| Error::InvalidObjectFormat("missing size".into()))?;

        let obj_type = type_str
            .parse::<ObjectType>()
            .map_err(|_| Error::InvalidObjectType(type_str.into()))?;
        let size: usize = size_str
            .parse()
            .map_err(|_| Error::InvalidObjectFormat("invalid size".into()))?;

        let content = data[null_pos + 1..].to_vec();
        if content.len() != size {
            return Err(Error::InvalidObjectFormat(format!(
                "size mismatch: expected {}, got {}",
                size,
                content.len()
            )));
        }

        Ok(Self { obj_type, content })
    }
}

/// Tree entry (mode, name, object id)
#[derive(Debug, Clone)]
pub struct TreeEntry {
    pub mode: u32,
    pub name: String,
    pub oid: ObjectId,
}

impl TreeEntry {
    pub fn is_tree(&self) -> bool {
        self.mode == 0o40000
    }
}

/// Parse SHA-1 tree content into entries
#[allow(dead_code)]
pub fn parse_tree(content: &[u8]) -> Result<Vec<TreeEntry>> {
    parse_tree_with_format(content, ObjectFormat::Sha1)
}

/// Parse tree content into entries for the given Git object format
pub fn parse_tree_with_format(content: &[u8], format: ObjectFormat) -> Result<Vec<TreeEntry>> {
    let oid_len = format.oid_byte_len();
    let mut entries = Vec::new();
    let mut pos = 0;

    while pos < content.len() {
        let space_pos = content[pos..]
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| Error::InvalidObjectFormat("tree: missing space".into()))?;
        let mode_str = std::str::from_utf8(&content[pos..pos + space_pos])
            .map_err(|_| Error::InvalidObjectFormat("tree: invalid mode".into()))?;
        let mode = u32::from_str_radix(mode_str, 8)
            .map_err(|_| Error::InvalidObjectFormat("tree: invalid mode octal".into()))?;
        pos += space_pos + 1;

        let null_pos = content[pos..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| Error::InvalidObjectFormat("tree: missing null".into()))?;
        let name = std::str::from_utf8(&content[pos..pos + null_pos])
            .map_err(|_| Error::InvalidObjectFormat("tree: invalid name".into()))?
            .to_string();
        pos += null_pos + 1;

        if pos + oid_len > content.len() {
            return Err(Error::InvalidObjectFormat("tree: truncated oid".into()));
        }
        let oid = ObjectId::from_bytes(&content[pos..pos + oid_len])
            .ok_or_else(|| Error::InvalidObjectFormat("tree: invalid oid".into()))?;
        pos += oid_len;

        entries.push(TreeEntry { mode, name, oid });
    }

    Ok(entries)
}

// Test helpers
#[cfg(test)]
pub use test_helpers::*;

#[cfg(test)]
mod test_helpers {
    use super::*;

    impl TreeEntry {
        pub fn new(mode: u32, name: String, oid: ObjectId) -> Self {
            Self { mode, name, oid }
        }
    }

    pub fn serialize_tree(entries: &[TreeEntry]) -> Vec<u8> {
        let mut content = Vec::new();
        for entry in entries {
            content.extend_from_slice(format!("{:o}", entry.mode).as_bytes());
            content.push(b' ');
            content.extend_from_slice(entry.name.as_bytes());
            content.push(0);
            content.extend_from_slice(entry.oid.as_bytes());
        }
        content
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn test_object_id_hex() {
        let hex = "da39a3ee5e6b4b0d3255bfef95601890afd80709";
        let oid = ObjectId::from_hex(hex).unwrap();
        assert_eq!(oid.format(), ObjectFormat::Sha1);
        assert_eq!(oid.to_hex(), hex);

        let sha256_hex = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let oid256 = ObjectId::from_hex(sha256_hex).unwrap();
        assert_eq!(oid256.format(), ObjectFormat::Sha256);
        assert_eq!(oid256.to_hex(), sha256_hex);
    }

    #[test]
    fn test_blob_hash() {
        let empty_blob_hash = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
        let oid = ObjectId::hash_object(ObjectType::Blob, &[]);
        assert_eq!(oid.to_hex(), empty_blob_hash);

        let empty_sha256_blob = "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813";
        let oid256 = ObjectId::try_hash_object(ObjectFormat::Sha256, ObjectType::Blob, &[])
            .expect("sha256 empty blob");
        assert_eq!(oid256.to_hex(), empty_sha256_blob);
    }

    #[test]
    fn test_hello_world_blob() {
        let content = b"hello world\n";
        let expected = "3b18e512dba79e4c8300dd08aeb37f8e728b8dad";
        let oid = ObjectId::hash_object(ObjectType::Blob, content);
        assert_eq!(oid.to_hex(), expected);
    }

    #[test]
    fn test_loose_format_roundtrip() {
        let obj = GitObject::new(ObjectType::Blob, b"test content".to_vec());
        let loose = obj.to_loose_format();
        let parsed = GitObject::from_loose_format(&loose).unwrap();
        assert_eq!(parsed.obj_type, ObjectType::Blob);
        assert_eq!(parsed.content, b"test content");
    }

    #[test]
    fn test_verify_compressed_loose_object_sha1_and_sha256() {
        for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
            let obj = GitObject::new(ObjectType::Blob, b"verified payload\n".to_vec());
            let oid = obj.try_id(format).expect("hash object");
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&obj.to_loose_format()).unwrap();
            let compressed = encoder.finish().unwrap();

            verify_compressed_loose_object(&oid, &compressed).expect("valid loose object");

            let wrong_oid = ObjectId::try_hash_object(format, ObjectType::Blob, b"other").unwrap();
            assert!(verify_compressed_loose_object(&wrong_oid, &compressed).is_err());
            assert!(verify_compressed_loose_object(&oid, b"not zlib").is_err());
        }
    }

    #[test]
    fn test_parse_git_config_object_format() {
        assert_eq!(
            ObjectFormat::parse_git_config("[core]\n\trepositoryformatversion = 0\n").unwrap(),
            ObjectFormat::Sha1
        );
        assert_eq!(
            ObjectFormat::parse_git_config(
                "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"
            )
            .unwrap(),
            ObjectFormat::Sha256
        );
        assert!(ObjectFormat::parse_git_config(
            "[extensions]\n\tobjectformat = blake3\n"
        )
        .is_err());
    }

    #[test]
    fn test_sha256_tree_roundtrip() {
        let blob_oid =
            ObjectId::try_hash_object(ObjectFormat::Sha256, ObjectType::Blob, b"hi").unwrap();
        let tree_bytes = serialize_tree(&[TreeEntry::new(0o100644, "hi.txt".into(), blob_oid)]);
        let parsed = parse_tree_with_format(&tree_bytes, ObjectFormat::Sha256).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "hi.txt");
        assert_eq!(parsed[0].oid, blob_oid);
    }
}
