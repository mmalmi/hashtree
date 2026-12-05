use hashtree_core::store::StoreError;
use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Open a directory file descriptor (`O_RDONLY | O_DIRECTORY | O_CLOEXEC`).
pub(crate) fn open_dir_fd(path: &Path) -> io::Result<OwnedFd> {
    let bytes = path.as_os_str().as_bytes();
    let mut stack = [0u8; 512];
    let fd = if bytes.len() < stack.len() {
        stack[..bytes.len()].copy_from_slice(bytes);
        stack[bytes.len()] = 0;
        open_raw(
            stack.as_ptr().cast::<libc::c_char>(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            0,
        )?
    } else {
        let mut heap = Vec::with_capacity(bytes.len() + 1);
        heap.extend_from_slice(bytes);
        heap.push(0);
        open_raw(
            heap.as_ptr().cast::<libc::c_char>(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            0,
        )?
    };
    Ok(fd)
}

#[inline]
fn open_raw(
    path: *const libc::c_char,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> io::Result<OwnedFd> {
    loop {
        // SAFETY: `path` is a valid NUL-terminated C string.
        let fd = unsafe { libc::open(path, flags, mode) };
        if fd >= 0 {
            // SAFETY: `fd` is a newly opened owned file descriptor.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[inline]
pub(crate) fn openat_raw(
    dirfd: RawFd,
    rel_cstr: *const libc::c_char,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> io::Result<OwnedFd> {
    loop {
        // SAFETY: `dirfd` is a valid directory fd and `rel_cstr` is NUL-terminated.
        let fd = unsafe { libc::openat(dirfd, rel_cstr, flags, mode) };
        if fd >= 0 {
            // SAFETY: `fd` is a newly opened owned file descriptor.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[inline]
pub(crate) fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is valid and `st` points to writable `libc::stat` storage.
    let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
    if rc == 0 {
        // SAFETY: `fstat` initialized `st` on success.
        Ok(unsafe { st.assume_init() })
    } else {
        Err(io::Error::last_os_error())
    }
}

#[inline]
pub(crate) fn fstatat_raw(
    dirfd: RawFd,
    rel_cstr: *const libc::c_char,
    flags: libc::c_int,
) -> io::Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `dirfd` is valid, `rel_cstr` is NUL-terminated, `st` is writable.
    let rc = unsafe { libc::fstatat(dirfd, rel_cstr, st.as_mut_ptr(), flags) };
    if rc == 0 {
        // SAFETY: `fstatat` initialized `st` on success.
        Ok(unsafe { st.assume_init() })
    } else {
        Err(io::Error::last_os_error())
    }
}

#[inline]
pub(crate) fn exists_rel(dirfd: RawFd, rel_cstr: &[u8]) -> bool {
    debug_assert_eq!(rel_cstr.last(), Some(&0));
    // SAFETY: `dirfd` is valid and `rel_cstr` is NUL-terminated.
    unsafe {
        libc::faccessat(
            dirfd,
            rel_cstr.as_ptr().cast::<libc::c_char>(),
            libc::F_OK,
            0,
        ) == 0
    }
}

#[inline]
pub(crate) fn stat_rel_if_exists(
    dirfd: RawFd,
    rel_cstr: &[u8],
) -> Result<Option<libc::stat>, StoreError> {
    debug_assert_eq!(rel_cstr.last(), Some(&0));
    match fstatat_raw(dirfd, rel_cstr.as_ptr().cast::<libc::c_char>(), 0) {
        Ok(st) => Ok(Some(st)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[inline]
pub(crate) fn mkdir_rel_reporting_new(dirfd: RawFd, rel_cstr: &[u8]) -> io::Result<bool> {
    debug_assert_eq!(rel_cstr.last(), Some(&0));
    // SAFETY: `dirfd` is valid and `rel_cstr` is NUL-terminated.
    let rc = unsafe { libc::mkdirat(dirfd, rel_cstr.as_ptr().cast::<libc::c_char>(), 0o777) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::AlreadyExists {
        Ok(false)
    } else {
        Err(err)
    }
}

#[inline]
pub(crate) fn unlink_rel_if_exists(dirfd: RawFd, rel_cstr: &[u8]) -> Result<bool, StoreError> {
    debug_assert_eq!(rel_cstr.last(), Some(&0));
    // SAFETY: `dirfd` is valid and `rel_cstr` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(dirfd, rel_cstr.as_ptr().cast::<libc::c_char>(), 0) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        Ok(false)
    } else {
        Err(err.into())
    }
}

#[inline]
pub(crate) fn rename_rel(dirfd: RawFd, old_cstr: &[u8], new_cstr: &[u8]) -> io::Result<()> {
    debug_assert_eq!(old_cstr.last(), Some(&0));
    debug_assert_eq!(new_cstr.last(), Some(&0));
    // SAFETY: `dirfd` is valid and both paths are NUL-terminated.
    let rc = unsafe {
        libc::renameat(
            dirfd,
            old_cstr.as_ptr().cast::<libc::c_char>(),
            dirfd,
            new_cstr.as_ptr().cast::<libc::c_char>(),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[inline]
pub(crate) fn write_all_fd(fd: RawFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        // SAFETY: `fd` is valid and `data` is readable for `data.len()` bytes.
        let n = unsafe { libc::write(fd, data.as_ptr().cast::<libc::c_void>(), data.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        data = &data[n as usize..];
    }
    Ok(())
}

/// Read an entire blob file relative to `dirfd` with zero zero-initialization
/// and without a trailing EOF `read()` syscall.
pub(crate) fn read_rel_if_exists(
    dirfd: RawFd,
    rel_cstr: &[u8],
) -> Result<Option<Vec<u8>>, StoreError> {
    debug_assert_eq!(rel_cstr.last(), Some(&0));
    let fd = match openat_raw(
        dirfd,
        rel_cstr.as_ptr().cast::<libc::c_char>(),
        libc::O_RDONLY | libc::O_CLOEXEC,
        0,
    ) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    let st = fstat_fd(fd.as_raw_fd())?;
    if st.st_size <= 0 {
        return Ok(Some(Vec::new()));
    }
    let size = usize::try_from(st.st_size)
        .map_err(|_| StoreError::Other("blob is too large to read into memory".to_string()))?;
    let mut buf = Vec::<u8>::with_capacity(size);
    let mut filled = 0usize;
    while filled < size {
        // SAFETY: `buf` has capacity `size`; writing into `buf.as_mut_ptr().add(filled)`
        // up to `size - filled` bytes stays strictly within allocated capacity.
        let n = unsafe {
            libc::read(
                fd.as_raw_fd(),
                buf.as_mut_ptr().add(filled).cast::<libc::c_void>(),
                size - filled,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if n == 0 {
            break;
        }
        filled += n as usize;
    }
    // SAFETY: `filled` bytes have been initialized by `libc::read`.
    unsafe {
        buf.set_len(filled);
    }
    Ok(Some(buf))
}

/// Read an inclusive byte range relative to `dirfd` via `pread` with zero zero-initialization.
pub(crate) fn read_range_rel_if_exists(
    dirfd: RawFd,
    rel_cstr: &[u8],
    start: u64,
    end_inclusive: u64,
) -> Result<Option<Vec<u8>>, StoreError> {
    debug_assert_eq!(rel_cstr.last(), Some(&0));
    let fd = match openat_raw(
        dirfd,
        rel_cstr.as_ptr().cast::<libc::c_char>(),
        libc::O_RDONLY | libc::O_CLOEXEC,
        0,
    ) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    let st = fstat_fd(fd.as_raw_fd())?;
    let len = st.st_size.max(0) as u64;
    if len == 0 || start >= len || end_inclusive < start {
        return Ok(Some(Vec::new()));
    }

    let actual_end = end_inclusive.min(len - 1);
    let read_len = actual_end.saturating_sub(start).saturating_add(1);
    let read_len = usize::try_from(read_len)
        .map_err(|_| StoreError::Other("blob range is too large to read".to_string()))?;

    let mut buf = Vec::<u8>::with_capacity(read_len);
    let mut filled = 0usize;
    while filled < read_len {
        let offset = libc::off_t::try_from(start.saturating_add(filled as u64))
            .map_err(|_| StoreError::Other("blob range offset overflow".to_string()))?;
        // SAFETY: `buf` has capacity `read_len`; writing `read_len - filled` bytes at `filled` is in bounds.
        let n = unsafe {
            libc::pread(
                fd.as_raw_fd(),
                buf.as_mut_ptr().add(filled).cast::<libc::c_void>(),
                read_len - filled,
                offset,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        filled += n as usize;
    }
    // SAFETY: `filled == read_len` bytes have been initialized by `libc::pread`.
    unsafe {
        buf.set_len(filled);
    }
    Ok(Some(buf))
}

#[inline]
#[allow(clippy::unnecessary_cast)]
pub(crate) fn stat_mtime(st: &libc::stat) -> SystemTime {
    let secs = st.st_mtime as i64;
    let nsecs = st.st_mtime_nsec as i64;
    if secs >= 0 {
        let nanos = nsecs.clamp(0, 999_999_999) as u32;
        UNIX_EPOCH + Duration::new(secs as u64, nanos)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs(secs.unsigned_abs()))
            .unwrap_or(UNIX_EPOCH)
    }
}

#[inline]
#[allow(clippy::unnecessary_cast)]
pub(crate) fn stat_atime_secs(st: &libc::stat) -> u64 {
    let secs = st.st_atime as i64;
    if secs > 0 {
        secs as u64
    } else {
        (st.st_mtime as i64).max(0) as u64
    }
}

/// RAII wrapper around `libc::DIR` opened from a directory fd via `fdopendir`.
pub(crate) struct DirStream {
    dir: *mut libc::DIR,
}

impl DirStream {
    pub(crate) fn open_at(parent_fd: RawFd, rel_cstr: *const libc::c_char) -> io::Result<Self> {
        let fd = openat_raw(
            parent_fd,
            rel_cstr,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            0,
        )?;
        Self::from_owned_fd(fd)
    }

    pub(crate) fn open_dup(dirfd: RawFd) -> io::Result<Self> {
        let dot = b".\0";
        Self::open_at(dirfd, dot.as_ptr().cast::<libc::c_char>())
    }

    fn from_owned_fd(fd: OwnedFd) -> io::Result<Self> {
        let raw = fd.as_raw_fd();
        // SAFETY: `fdopendir` takes ownership of `raw` only when it returns non-null.
        let dir = unsafe { libc::fdopendir(raw) };
        if dir.is_null() {
            let err = io::Error::last_os_error();
            drop(fd);
            return Err(err);
        }
        // Ownership transferred to `DIR`, which `closedir` will close in `Drop`.
        std::mem::forget(fd);
        Ok(Self { dir })
    }

    #[inline]
    pub(crate) fn raw_fd(&self) -> RawFd {
        // SAFETY: `self.dir` is a valid open `DIR*`.
        unsafe { libc::dirfd(self.dir) }
    }

    /// Iterate directory entries yielding `(name_cstr, name_bytes, d_type)`.
    /// Skips `.` and `..`.
    pub(crate) fn for_each_entry<F>(&mut self, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(*const libc::c_char, &[u8], u8) -> Result<(), StoreError>,
    {
        loop {
            // Reset errno before readdir to distinguish EOF from error.
            set_errno(0);
            // SAFETY: `self.dir` is exclusively borrowed (`&mut self`).
            let entry = unsafe { libc::readdir(self.dir) };
            if entry.is_null() {
                let err = io::Error::last_os_error();
                if err.raw_os_error().unwrap_or(0) != 0 {
                    return Err(err.into());
                }
                return Ok(());
            }
            // SAFETY: `entry` is non-null and valid until the next `readdir` call on `self.dir`.
            let (name_ptr, d_type) = unsafe { ((*entry).d_name.as_ptr(), (*entry).d_type) };
            // SAFETY: `d_name` is a NUL-terminated C string.
            let name_bytes = unsafe { CStr::from_ptr(name_ptr).to_bytes() };
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }
            f(name_ptr, name_bytes, d_type)?;
        }
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: `self.dir` is non-null and closed once here.
        unsafe {
            libc::closedir(self.dir);
        }
    }
}

#[inline]
fn set_errno(val: libc::c_int) {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly"
    ))]
    unsafe {
        *libc::__error() = val;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        *libc::__errno_location() = val;
    }
    #[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
    unsafe {
        *libc::__errno() = val;
    }
}

#[inline]
pub(crate) fn format_primary_cstr(hex: &[u8; 64]) -> [u8; 67] {
    let mut rel = [0u8; 67];
    rel[0] = hex[0];
    rel[1] = hex[1];
    rel[2] = b'/';
    rel[3] = hex[2];
    rel[4] = hex[3];
    rel[5] = b'/';
    rel[6..66].copy_from_slice(&hex[4..64]);
    rel[66] = 0;
    rel
}

#[inline]
pub(crate) fn format_legacy_cstr(hex: &[u8; 64]) -> [u8; 66] {
    let mut rel = [0u8; 66];
    rel[0] = hex[0];
    rel[1] = hex[1];
    rel[2] = b'/';
    rel[3..65].copy_from_slice(&hex[2..64]);
    rel[65] = 0;
    rel
}

#[inline]
pub(crate) fn format_l1_cstr(hex: &[u8; 64]) -> [u8; 3] {
    [hex[0], hex[1], 0]
}

#[inline]
pub(crate) fn format_l2_cstr(hex: &[u8; 64]) -> [u8; 6] {
    [hex[0], hex[1], b'/', hex[2], hex[3], 0]
}
