#[cfg(unix)]
use crate::unix_io;
use hashtree_core::store::StoreError;
use hashtree_core::types::Hash;
use std::cell::Cell;
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(unix))]
use std::time::{SystemTime, UNIX_EPOCH};

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
#[cfg(not(unix))]
const STACK_PATH_CAP: usize = 512;

static NEXT_THREAD_TAG: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static TEMP_SEQ: Cell<(u64, u64)> = Cell::new((
        NEXT_THREAD_TAG.fetch_add(1, Ordering::Relaxed),
        0,
    ));
}

#[inline]
fn next_temp_ids() -> (u64, u64) {
    TEMP_SEQ.with(|cell| {
        let (tid, seq) = cell.get();
        cell.set((tid, seq.wrapping_add(1)));
        (tid, seq)
    })
}

/// Encode a 32-byte hash into lowercase ASCII hex on the stack with zero heap allocations.
#[inline]
pub(crate) fn encode_hex_stack(hash: &Hash) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, &byte) in hash.iter().enumerate() {
        out[i * 2] = HEX_LOWER[(byte >> 4) as usize];
        out[i * 2 + 1] = HEX_LOWER[(byte & 0x0f) as usize];
    }
    out
}

#[inline]
fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decode 64 ASCII hex bytes (upper or lower case) directly into a 32-byte hash.
#[inline]
pub(crate) fn decode_hex_stack(hex_bytes: &[u8; 64]) -> Option<Hash> {
    let mut hash = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(hex_bytes[i * 2])?;
        let lo = hex_nibble(hex_bytes[i * 2 + 1])?;
        hash[i] = (hi << 4) | lo;
    }
    Some(hash)
}

#[inline]
pub(crate) fn decode_hex_str(s: &str) -> Option<Hash> {
    let bytes: &[u8; 64] = s.as_bytes().try_into().ok()?;
    decode_hex_stack(bytes)
}

/// Format an unsigned integer into ASCII decimal at the end of a scratch slice, returning its bytes.
#[inline]
fn format_u64_decimal(mut value: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut pos = buf.len();
    if value == 0 {
        pos -= 1;
        buf[pos] = b'0';
        return &buf[pos..];
    }
    while value > 0 {
        pos -= 1;
        buf[pos] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    &buf[pos..]
}

/// Cache of known-created shard directories (`aa` and `aa/bb`).
///
/// Always boxed so `FsBlobStore` stays compact on the stack. Entries are hints
/// only: any `NotFound` error clears the bit and recreates the directory safely.
pub(crate) struct ShardDirCache {
    l1: [AtomicU64; 4],
    l2: [AtomicU64; 1024],
}

impl ShardDirCache {
    pub(crate) fn new() -> Self {
        Self {
            l1: std::array::from_fn(|_| AtomicU64::new(0)),
            l2: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    #[inline]
    pub(crate) fn has_l1(&self, b0: u8) -> bool {
        let word = (b0 >> 6) as usize;
        let bit = 1u64 << (b0 & 63);
        (self.l1[word].load(Ordering::Relaxed) & bit) != 0
    }

    #[inline]
    pub(crate) fn set_l1(&self, b0: u8) {
        let word = (b0 >> 6) as usize;
        let bit = 1u64 << (b0 & 63);
        self.l1[word].fetch_or(bit, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn clear_l1(&self, b0: u8) {
        let word = (b0 >> 6) as usize;
        let bit = 1u64 << (b0 & 63);
        self.l1[word].fetch_and(!bit, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn has_l2(&self, b0: u8, b1: u8) -> bool {
        let idx = ((b0 as usize) << 8) | (b1 as usize);
        let word = idx >> 6;
        let bit = 1u64 << (idx & 63);
        (self.l2[word].load(Ordering::Relaxed) & bit) != 0
    }

    #[inline]
    pub(crate) fn set_l2(&self, b0: u8, b1: u8) {
        let idx = ((b0 as usize) << 8) | (b1 as usize);
        let word = idx >> 6;
        let bit = 1u64 << (idx & 63);
        self.l2[word].fetch_or(bit, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn clear_l2(&self, b0: u8, b1: u8) {
        let idx = ((b0 as usize) << 8) | (b1 as usize);
        let word = idx >> 6;
        let bit = 1u64 << (idx & 63);
        self.l2[word].fetch_and(!bit, Ordering::Relaxed);
    }
}

/// Base directory handle providing zero-allocation path & I/O operations.
///
/// On Unix, holds an `OwnedFd` to `base_path` so all blob syscalls (`openat`,
/// `fstatat`, `faccessat`, `mkdirat`, `renameat`, `unlinkat`) use short stack
/// relative C-strings without walking parent components from `/`.
/// On Windows and other platforms, formats paths into a stack UTF-8 buffer.
pub(crate) struct BasePaths {
    base_path: PathBuf,
    #[cfg(unix)]
    base_fd: OwnedFd,
    #[cfg(not(unix))]
    base_prefix_utf8: Option<Vec<u8>>,
}

impl BasePaths {
    pub(crate) fn new(base_path: PathBuf) -> Result<Self, StoreError> {
        #[cfg(unix)]
        let base_fd = unix_io::open_dir_fd(&base_path)?;

        #[cfg(not(unix))]
        let base_prefix_utf8 = base_path.to_str().map(|s| {
            let sep = std::path::MAIN_SEPARATOR as u8;
            let mut prefix = s.as_bytes().to_vec();
            while prefix.len() > 1
                && (prefix.last() == Some(&b'/') || prefix.last() == Some(&b'\\'))
                && !(prefix.len() == 3 && prefix[1] == b':')
            {
                prefix.pop();
            }
            if prefix.last() != Some(&b'/') && prefix.last() != Some(&b'\\') {
                prefix.push(sep);
            }
            prefix
        });

        Ok(Self {
            base_path,
            #[cfg(unix)]
            base_fd,
            #[cfg(not(unix))]
            base_prefix_utf8,
        })
    }

    #[inline]
    pub(crate) fn base_path(&self) -> &Path {
        &self.base_path
    }

    #[cfg(unix)]
    #[inline]
    pub(crate) fn base_fd(&self) -> RawFd {
        self.base_fd.as_raw_fd()
    }

    #[cfg(test)]
    pub(crate) fn blob_path_buf(&self, hash: &Hash) -> PathBuf {
        let hex = encode_hex_stack(hash);
        let s = std::str::from_utf8(&hex).expect("ascii hex");
        self.base_path.join(&s[..2]).join(&s[2..4]).join(&s[4..])
    }

    #[inline]
    pub(crate) fn primary_exists(&self, hex: &[u8; 64]) -> bool {
        #[cfg(unix)]
        {
            let rel = unix_io::format_primary_cstr(hex);
            unix_io::exists_rel(self.base_fd(), &rel)
        }
        #[cfg(not(unix))]
        {
            self.with_primary_path(hex, |path| fs::metadata(path).is_ok())
        }
    }

    #[inline]
    pub(crate) fn legacy_exists(&self, hex: &[u8; 64]) -> bool {
        #[cfg(unix)]
        {
            let rel = unix_io::format_legacy_cstr(hex);
            unix_io::exists_rel(self.base_fd(), &rel)
        }
        #[cfg(not(unix))]
        {
            self.with_legacy_path(hex, |path| fs::metadata(path).is_ok())
        }
    }

    #[inline]
    pub(crate) fn create_l1_dir(&self, hex: &[u8; 64]) -> std::io::Result<bool> {
        #[cfg(unix)]
        {
            let rel = unix_io::format_l1_cstr(hex);
            unix_io::mkdir_rel_reporting_new(self.base_fd(), &rel)
        }
        #[cfg(not(unix))]
        {
            self.with_l1_dir(hex, create_dir_reporting_new)
        }
    }

    #[inline]
    pub(crate) fn create_l2_dir(&self, hex: &[u8; 64]) -> std::io::Result<bool> {
        #[cfg(unix)]
        {
            let rel = unix_io::format_l2_cstr(hex);
            unix_io::mkdir_rel_reporting_new(self.base_fd(), &rel)
        }
        #[cfg(not(unix))]
        {
            self.with_l2_dir(hex, create_dir_reporting_new)
        }
    }

    #[inline]
    pub(crate) fn read_primary_if_exists(
        &self,
        hex: &[u8; 64],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        #[cfg(unix)]
        {
            let rel = unix_io::format_primary_cstr(hex);
            unix_io::read_rel_if_exists(self.base_fd(), &rel)
        }
        #[cfg(not(unix))]
        {
            self.with_primary_path(hex, read_file_if_exists)
        }
    }

    #[inline]
    pub(crate) fn read_legacy_if_exists(
        &self,
        hex: &[u8; 64],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        #[cfg(unix)]
        {
            let rel = unix_io::format_legacy_cstr(hex);
            unix_io::read_rel_if_exists(self.base_fd(), &rel)
        }
        #[cfg(not(unix))]
        {
            self.with_legacy_path(hex, read_file_if_exists)
        }
    }

    #[inline]
    pub(crate) fn read_range_if_exists(
        &self,
        hex: &[u8; 64],
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        #[cfg(unix)]
        {
            let primary = unix_io::format_primary_cstr(hex);
            if let Some(data) =
                unix_io::read_range_rel_if_exists(self.base_fd(), &primary, start, end_inclusive)?
            {
                return Ok(Some(data));
            }
            let legacy = unix_io::format_legacy_cstr(hex);
            unix_io::read_range_rel_if_exists(self.base_fd(), &legacy, start, end_inclusive)
        }
        #[cfg(not(unix))]
        {
            let file = match self.with_primary_path(hex, open_file_if_exists)? {
                Some(file) => file,
                None => match self.with_legacy_path(hex, open_file_if_exists)? {
                    Some(file) => file,
                    None => return Ok(None),
                },
            };

            let len = file.metadata()?.len();
            if len == 0 || start >= len || end_inclusive < start {
                return Ok(Some(Vec::new()));
            }

            let actual_end = end_inclusive.min(len - 1);
            let read_len = actual_end.saturating_sub(start).saturating_add(1);
            let read_len = usize::try_from(read_len)
                .map_err(|_| StoreError::Other("blob range is too large to read".to_string()))?;
            let mut data = vec![0u8; read_len];

            #[cfg(windows)]
            {
                use std::os::windows::fs::FileExt;
                let mut offset = 0usize;
                while offset < data.len() {
                    let n = file.seek_read(&mut data[offset..], start + offset as u64)?;
                    if n == 0 {
                        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
                    }
                    offset += n;
                }
            }
            #[cfg(not(windows))]
            {
                use std::io::{Read, Seek, SeekFrom};
                let mut file = file;
                file.seek(SeekFrom::Start(start))?;
                file.read_exact(&mut data)?;
            }

            Ok(Some(data))
        }
    }

    #[inline]
    pub(crate) fn blob_size_if_exists(&self, hex: &[u8; 64]) -> Result<Option<u64>, StoreError> {
        #[cfg(unix)]
        {
            let primary = unix_io::format_primary_cstr(hex);
            if let Some(st) = unix_io::stat_rel_if_exists(self.base_fd(), &primary)? {
                return Ok(Some(st.st_size.max(0) as u64));
            }
            let legacy = unix_io::format_legacy_cstr(hex);
            Ok(unix_io::stat_rel_if_exists(self.base_fd(), &legacy)?
                .map(|st| st.st_size.max(0) as u64))
        }
        #[cfg(not(unix))]
        {
            if let Some(meta) = self.with_primary_path(hex, metadata_if_exists)? {
                return Ok(Some(meta.len()));
            }
            Ok(self
                .with_legacy_path(hex, metadata_if_exists)?
                .map(|m| m.len()))
        }
    }

    #[inline]
    pub(crate) fn last_accessed_at_if_exists(
        &self,
        hex: &[u8; 64],
    ) -> Result<Option<u64>, StoreError> {
        #[cfg(unix)]
        {
            let primary = unix_io::format_primary_cstr(hex);
            if let Some(st) = unix_io::stat_rel_if_exists(self.base_fd(), &primary)? {
                return Ok(Some(unix_io::stat_atime_secs(&st)));
            }
            let legacy = unix_io::format_legacy_cstr(hex);
            Ok(unix_io::stat_rel_if_exists(self.base_fd(), &legacy)?
                .map(|st| unix_io::stat_atime_secs(&st)))
        }
        #[cfg(not(unix))]
        {
            let metadata = match self.with_primary_path(hex, metadata_if_exists)? {
                Some(meta) => meta,
                None => match self.with_legacy_path(hex, metadata_if_exists)? {
                    Some(meta) => meta,
                    None => return Ok(None),
                },
            };
            Ok(Some(system_time_to_unix_secs(
                metadata.accessed().or_else(|_| metadata.modified())?,
            )))
        }
    }

    #[inline]
    pub(crate) fn unlink_primary_if_exists(&self, hex: &[u8; 64]) -> Result<bool, StoreError> {
        #[cfg(unix)]
        {
            let rel = unix_io::format_primary_cstr(hex);
            unix_io::unlink_rel_if_exists(self.base_fd(), &rel)
        }
        #[cfg(not(unix))]
        {
            self.with_primary_path(hex, remove_file_if_exists)
        }
    }

    #[inline]
    pub(crate) fn unlink_legacy_if_exists(&self, hex: &[u8; 64]) -> Result<bool, StoreError> {
        #[cfg(unix)]
        {
            let rel = unix_io::format_legacy_cstr(hex);
            unix_io::unlink_rel_if_exists(self.base_fd(), &rel)
        }
        #[cfg(not(unix))]
        {
            self.with_legacy_path(hex, remove_file_if_exists)
        }
    }

    /// Write `data` atomically into the primary blob path for `hex`.
    pub(crate) fn write_primary_atomically(
        &self,
        hex: &[u8; 64],
        data: &[u8],
    ) -> Result<(), StoreError> {
        #[cfg(unix)]
        {
            let primary = unix_io::format_primary_cstr(hex);
            let mut temp = [0u8; 144];
            temp[..66].copy_from_slice(&primary[..66]);
            let pid = std::process::id() as u64;
            let mut pid_dec = [0u8; 20];
            let pid_bytes = format_u64_decimal(pid, &mut pid_dec);
            let mut pos = 66;
            temp[pos] = b'.';
            pos += 1;
            temp[pos..pos + pid_bytes.len()].copy_from_slice(pid_bytes);
            pos += pid_bytes.len();
            temp[pos] = b'.';
            pos += 1;
            let suffix_start = pos;

            let mut tid_dec = [0u8; 20];
            let mut seq_dec = [0u8; 20];
            let dirfd = self.base_fd();

            let (temp_len, fd) = loop {
                let (tid, seq) = next_temp_ids();
                let tid_bytes = format_u64_decimal(tid, &mut tid_dec);
                let seq_bytes = format_u64_decimal(seq, &mut seq_dec);
                let mut p = suffix_start;
                temp[p..p + tid_bytes.len()].copy_from_slice(tid_bytes);
                p += tid_bytes.len();
                temp[p] = b'.';
                p += 1;
                temp[p..p + seq_bytes.len()].copy_from_slice(seq_bytes);
                p += seq_bytes.len();
                temp[p..p + 5].copy_from_slice(b".tmp\0");
                p += 5;

                match unix_io::openat_raw(
                    dirfd,
                    temp.as_ptr().cast::<libc::c_char>(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                    0o666,
                ) {
                    Ok(fd) => break (p, fd),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error.into()),
                }
            };

            let temp_cstr = &temp[..temp_len];
            let result = (|| {
                if !data.is_empty() {
                    unix_io::write_all_fd(fd.as_raw_fd(), data)?;
                }
                drop(fd);
                unix_io::rename_rel(dirfd, temp_cstr, &primary)
            })();
            if result.is_err() {
                let _ = unix_io::unlink_rel_if_exists(dirfd, temp_cstr);
            }
            result.map_err(Into::into)
        }

        #[cfg(not(unix))]
        {
            let sep = std::path::MAIN_SEPARATOR as u8;
            let mut rel_primary = [0u8; 66];
            rel_primary[0] = hex[0];
            rel_primary[1] = hex[1];
            rel_primary[2] = sep;
            rel_primary[3] = hex[2];
            rel_primary[4] = hex[3];
            rel_primary[5] = sep;
            rel_primary[6..66].copy_from_slice(&hex[4..64]);

            if let Some(prefix) = self.base_prefix_utf8.as_deref() {
                let p_len = prefix.len();
                let primary_len = p_len + 66;
                let max_temp_len = primary_len + 1 + 20 + 1 + 20 + 1 + 20 + 4;

                if max_temp_len <= STACK_PATH_CAP {
                    let mut primary_buf = [0u8; STACK_PATH_CAP];
                    primary_buf[..p_len].copy_from_slice(prefix);
                    primary_buf[p_len..primary_len].copy_from_slice(&rel_primary);

                    let mut temp_buf = [0u8; STACK_PATH_CAP];
                    temp_buf[..primary_len].copy_from_slice(&primary_buf[..primary_len]);
                    let pid = std::process::id() as u64;
                    let mut pid_dec = [0u8; 20];
                    let pid_bytes = format_u64_decimal(pid, &mut pid_dec);
                    let mut pos = primary_len;
                    temp_buf[pos] = b'.';
                    pos += 1;
                    temp_buf[pos..pos + pid_bytes.len()].copy_from_slice(pid_bytes);
                    pos += pid_bytes.len();
                    temp_buf[pos] = b'.';
                    pos += 1;
                    let suffix_start = pos;

                    let primary_path =
                        Path::new(std::str::from_utf8(&primary_buf[..primary_len]).expect("utf-8"));
                    let mut tid_dec = [0u8; 20];
                    let mut seq_dec = [0u8; 20];

                    let (temp_len, mut file) = loop {
                        let (tid, seq) = next_temp_ids();
                        let tid_bytes = format_u64_decimal(tid, &mut tid_dec);
                        let seq_bytes = format_u64_decimal(seq, &mut seq_dec);
                        let mut p = suffix_start;
                        temp_buf[p..p + tid_bytes.len()].copy_from_slice(tid_bytes);
                        p += tid_bytes.len();
                        temp_buf[p] = b'.';
                        p += 1;
                        temp_buf[p..p + seq_bytes.len()].copy_from_slice(seq_bytes);
                        p += seq_bytes.len();
                        temp_buf[p..p + 4].copy_from_slice(b".tmp");
                        p += 4;
                        let temp_path =
                            Path::new(std::str::from_utf8(&temp_buf[..p]).expect("utf-8"));
                        match fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(temp_path)
                        {
                            Ok(file) => break (p, file),
                            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                                continue
                            }
                            Err(error) => return Err(error.into()),
                        }
                    };

                    let temp_path =
                        Path::new(std::str::from_utf8(&temp_buf[..temp_len]).expect("utf-8"));
                    let result = (|| {
                        if !data.is_empty() {
                            file.write_all(data)?;
                        }
                        drop(file);
                        rename_immutable_blob(temp_path, primary_path)
                    })();
                    if result.is_err() {
                        let _ = fs::remove_file(temp_path);
                    }
                    return result.map_err(Into::into);
                }
            }

            self.with_primary_path(hex, |path| write_blob_atomically(path, data))
        }
    }

    #[cfg(not(unix))]
    #[inline]
    fn with_ascii_suffix<R>(&self, suffix: &[u8], f: impl FnOnce(&Path) -> R) -> R {
        if let Some(prefix) = &self.base_prefix_utf8 {
            let p_len = prefix.len();
            let total = p_len + suffix.len();
            if total <= STACK_PATH_CAP {
                let mut stack = [0u8; STACK_PATH_CAP];
                stack[..p_len].copy_from_slice(prefix);
                stack[p_len..total].copy_from_slice(suffix);
                let path_str = std::str::from_utf8(&stack[..total]).expect("utf-8 path");
                return f(Path::new(path_str));
            }
            let mut heap = Vec::with_capacity(total);
            heap.extend_from_slice(prefix);
            heap.extend_from_slice(suffix);
            let path_str = std::str::from_utf8(&heap).expect("utf-8 path");
            return f(Path::new(path_str));
        }
        let suffix_str = std::str::from_utf8(suffix).expect("ascii suffix");
        let mut os =
            std::ffi::OsString::with_capacity(self.base_path.as_os_str().len() + 1 + suffix.len());
        os.push(self.base_path.as_os_str());
        os.push(std::path::MAIN_SEPARATOR_STR);
        os.push(suffix_str);
        f(Path::new(&os))
    }

    #[cfg(not(unix))]
    #[inline]
    fn with_primary_path<R>(&self, hex: &[u8; 64], f: impl FnOnce(&Path) -> R) -> R {
        let sep = std::path::MAIN_SEPARATOR as u8;
        let mut rel = [0u8; 66];
        rel[0] = hex[0];
        rel[1] = hex[1];
        rel[2] = sep;
        rel[3] = hex[2];
        rel[4] = hex[3];
        rel[5] = sep;
        rel[6..66].copy_from_slice(&hex[4..64]);
        self.with_ascii_suffix(&rel, f)
    }

    #[cfg(not(unix))]
    #[inline]
    fn with_legacy_path<R>(&self, hex: &[u8; 64], f: impl FnOnce(&Path) -> R) -> R {
        let sep = std::path::MAIN_SEPARATOR as u8;
        let mut rel = [0u8; 65];
        rel[0] = hex[0];
        rel[1] = hex[1];
        rel[2] = sep;
        rel[3..65].copy_from_slice(&hex[2..64]);
        self.with_ascii_suffix(&rel, f)
    }

    #[cfg(not(unix))]
    #[inline]
    fn with_l1_dir<R>(&self, hex: &[u8; 64], f: impl FnOnce(&Path) -> R) -> R {
        self.with_ascii_suffix(&hex[0..2], f)
    }

    #[cfg(not(unix))]
    #[inline]
    fn with_l2_dir<R>(&self, hex: &[u8; 64], f: impl FnOnce(&Path) -> R) -> R {
        let sep = std::path::MAIN_SEPARATOR as u8;
        let rel = [hex[0], hex[1], sep, hex[2], hex[3]];
        self.with_ascii_suffix(&rel, f)
    }
}

/// Rename a completed temp blob onto its final content-addressed path.
///
/// On Windows, concurrent writers or readers touching the same immutable blob path
/// can cause `MoveFileExW` to fail with sharing/access/already-exists errors even
/// after another writer has already published the identical blob. If the destination
/// is already a regular file, clean up our temp file and treat the publish as done.
#[inline]
fn rename_immutable_blob(temp_path: &Path, dest_path: &Path) -> std::io::Result<()> {
    match fs::rename(temp_path, dest_path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
            ) || matches!(err.raw_os_error(), Some(5 | 32 | 183)) =>
        {
            if fs::metadata(dest_path).is_ok_and(|m| m.is_file()) {
                let _ = fs::remove_file(temp_path);
                Ok(())
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

#[cfg(any(test, not(unix)))]
pub(crate) fn write_blob_atomically(path: &Path, data: &[u8]) -> Result<(), StoreError> {
    write_file_atomically(path, data, true)
}

/// Atomically replace a mutable metadata file such as `pins.json`.
pub(crate) fn replace_metadata_file_atomically(path: &Path, data: &[u8]) -> Result<(), StoreError> {
    write_file_atomically(path, data, false)
}

fn write_file_atomically(path: &Path, data: &[u8], immutable_blob: bool) -> Result<(), StoreError> {
    let pid = std::process::id();
    let base_os = path.as_os_str();
    let (temp_path, mut file) = loop {
        let (tid, seq) = next_temp_ids();
        let mut temp_os = std::ffi::OsString::with_capacity(base_os.len() + 36);
        temp_os.push(base_os);
        temp_os.push(format!(".{pid}.{tid}.{seq}.tmp"));
        let temp_path = PathBuf::from(temp_os);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => break (temp_path, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| {
        if !data.is_empty() {
            file.write_all(data)?;
        }
        drop(file);
        if immutable_blob {
            rename_immutable_blob(&temp_path, path)
        } else {
            rename_mutable_file(&temp_path, path)
        }
    })();
    if result.is_err() {
        // Only this writer's exclusively created file belongs to this operation.
        let _ = fs::remove_file(&temp_path);
    }
    result.map_err(Into::into)
}

#[inline]
fn rename_mutable_file(temp_path: &Path, dest_path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        for attempt in 0..5u64 {
            match fs::rename(temp_path, dest_path) {
                Ok(()) => return Ok(()),
                Err(err)
                    if attempt < 4
                        && (err.kind() == std::io::ErrorKind::PermissionDenied
                            || matches!(err.raw_os_error(), Some(5 | 32))) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(1 << attempt));
                }
                Err(err) => return Err(err),
            }
        }
    }
    fs::rename(temp_path, dest_path)
}

#[cfg(not(unix))]
#[inline]
fn create_dir_reporting_new(path: &Path) -> std::io::Result<bool> {
    match fs::create_dir(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

#[inline]
pub(crate) fn remove_file_if_exists(path: &Path) -> Result<bool, StoreError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(unix))]
#[inline]
fn read_file_if_exists(path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(unix))]
#[inline]
fn open_file_if_exists(path: &Path) -> Result<Option<fs::File>, StoreError> {
    match fs::File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(unix))]
#[inline]
fn metadata_if_exists(path: &Path) -> Result<Option<fs::Metadata>, StoreError> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(unix))]
fn system_time_to_unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
