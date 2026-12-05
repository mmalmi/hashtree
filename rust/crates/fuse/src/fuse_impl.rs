use std::ffi::{CString, OsStr};
use std::path::Path;
use std::time::{Duration, SystemTime};

use fuser::{
    consts::FOPEN_KEEP_CACHE, FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request,
};
use hashtree_core::Store;

use crate::{EntryAttr, EntryKind, FsError, HashtreeFuse};

const TTL: Duration = Duration::ZERO;
const PREFERRED_IO_BLKSIZE: u32 = 131_072;
const FALLBACK_BLOCK_SIZE: u32 = 4096;
const FALLBACK_TOTAL_BYTES: u64 = 1 << 40;
const FALLBACK_FREE_BYTES: u64 = 1 << 39;
const FALLBACK_TOTAL_FILES: u64 = 1_000_000;
const FALLBACK_FREE_FILES: u64 = 900_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FsStats {
    pub(crate) blocks: u64,
    pub(crate) bfree: u64,
    pub(crate) bavail: u64,
    pub(crate) files: u64,
    pub(crate) ffree: u64,
    pub(crate) bsize: u32,
    pub(crate) namelen: u32,
    pub(crate) frsize: u32,
}

impl FsError {
    fn errno(&self) -> i32 {
        match self {
            FsError::InvalidRoot | FsError::InvalidName => libc::EINVAL,
            FsError::NotFound => libc::ENOENT,
            FsError::NotDir => libc::ENOTDIR,
            FsError::IsDir => libc::EISDIR,
            FsError::AlreadyExists => libc::EEXIST,
            FsError::NotEmpty => libc::ENOTEMPTY,
            FsError::Tree(_) | FsError::Publish(_) => libc::EIO,
        }
    }
}

pub(crate) fn fallback_fs_stats() -> FsStats {
    let blocks = FALLBACK_TOTAL_BYTES / u64::from(FALLBACK_BLOCK_SIZE);
    let free_blocks = FALLBACK_FREE_BYTES / u64::from(FALLBACK_BLOCK_SIZE);
    FsStats {
        blocks,
        bfree: free_blocks,
        bavail: free_blocks,
        files: FALLBACK_TOTAL_FILES,
        ffree: FALLBACK_FREE_FILES,
        bsize: FALLBACK_BLOCK_SIZE,
        namelen: 255,
        frsize: FALLBACK_BLOCK_SIZE,
    }
}

fn checked_u32<T: TryInto<u32>>(value: T) -> Option<u32> {
    value.try_into().ok()
}

fn host_fs_stats(path: &Path) -> Option<FsStats> {
    let path = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    let result = unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) };
    if result != 0 {
        return None;
    }

    let stat = unsafe { stat.assume_init() };
    let bsize = checked_u32(stat.f_bsize)?;
    Some(FsStats {
        blocks: stat.f_blocks,
        bfree: stat.f_bfree,
        bavail: stat.f_bavail,
        files: stat.f_files,
        ffree: stat.f_ffree,
        bsize,
        namelen: 255,
        frsize: bsize,
    })
}

pub(crate) fn current_fs_stats() -> FsStats {
    host_fs_stats(Path::new("/")).unwrap_or_else(fallback_fs_stats)
}

impl<S: Store + Send + Sync + 'static> HashtreeFuse<S> {
    pub fn mount(
        self,
        mountpoint: impl AsRef<Path>,
        options: &[MountOption],
    ) -> std::io::Result<()> {
        let mut session = fuser::Session::new(self.clone(), mountpoint.as_ref(), options)?;
        self.set_notifier(session.notifier());
        let result = session.run();
        let _ = self.flush_all_dirty();
        self.clear_notifier();
        result
    }

    fn file_attr(&self, attr: &EntryAttr) -> FileAttr {
        let (kind, perm, nlink) = match attr.kind {
            EntryKind::Directory => (FileType::Directory, 0o755, 2),
            EntryKind::File => (FileType::RegularFile, 0o644, 1),
        };
        let blocks = attr.size.div_ceil(512);

        FileAttr {
            ino: attr.inode,
            size: attr.size,
            blocks,
            atime: SystemTime::UNIX_EPOCH,
            mtime: SystemTime::UNIX_EPOCH,
            ctime: SystemTime::UNIX_EPOCH,
            crtime: SystemTime::UNIX_EPOCH,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: PREFERRED_IO_BLKSIZE,
            flags: 0,
        }
    }

    fn file_type(kind: EntryKind) -> FileType {
        match kind {
            EntryKind::Directory => FileType::Directory,
            EntryKind::File => FileType::RegularFile,
        }
    }
}

impl<S: Store + Send + Sync + 'static> Filesystem for HashtreeFuse<S> {
    fn destroy(&mut self) {
        let _ = self.flush_all_dirty();
    }

    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let name = match name.to_str() {
            Some(value) => value,
            None => {
                reply.error(libc::ENOENT);
                return;
            }
        };

        match self.lookup_child(parent, name) {
            Ok(attr) => reply.entry(&TTL, &self.file_attr(&attr), 0),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, reply: ReplyAttr) {
        match self.get_attr(ino) {
            Ok(attr) => reply.attr(&TTL, &self.file_attr(&attr)),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        if self.is_sentinel_inode(ino) {
            reply.opened(0, 0);
            return;
        }

        let writable = (flags & libc::O_ACCMODE) != libc::O_RDONLY;
        let sync = (flags & (libc::O_SYNC | libc::O_DSYNC)) != 0;
        let open_flags = FOPEN_KEEP_CACHE;

        if !writable {
            reply.opened(0, open_flags);
            return;
        }

        match self.open_write_handle(ino, sync, false) {
            Ok(fh) => reply.opened(fh, open_flags),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let offset = if offset < 0 { 0 } else { offset as u64 };
        match self.read_file(ino, offset, size) {
            Ok(data) => reply.data(&data),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        let offset = if offset < 0 { 0 } else { offset as u64 };
        let result = if fh != 0 {
            self.write_open_handle(ino, fh, offset, data)
        } else {
            self.write_file(ino, offset, data)
        };
        match result {
            Ok(written) => reply.written(written),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn flush(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        if fh == 0 {
            reply.ok();
            return;
        }
        match self.flush_dirty_inode(ino) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn fsync(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.flush_dirty_inode(ino) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if fh == 0 {
            reply.ok();
            return;
        }
        match self.release_open_handle(ino, fh) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let name = match name.to_str() {
            Some(value) => value,
            None => {
                reply.error(libc::EINVAL);
                return;
            }
        };

        let sync = (flags & (libc::O_SYNC | libc::O_DSYNC)) != 0;
        match self.create_file(parent, name) {
            Ok(attr) => match self.open_write_handle(attr.inode, sync, true) {
                Ok(fh) => reply.created(&TTL, &self.file_attr(&attr), 0, fh, FOPEN_KEEP_CACHE),
                Err(err) => reply.error(err.errno()),
            },
            Err(err) => reply.error(err.errno()),
        }
    }

    fn mkdir(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let name = match name.to_str() {
            Some(value) => value,
            None => {
                reply.error(libc::EINVAL);
                return;
            }
        };

        match HashtreeFuse::mkdir(self, parent, name) {
            Ok(attr) => reply.entry(&TTL, &self.file_attr(&attr), 0),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let name = match name.to_str() {
            Some(value) => value,
            None => {
                reply.error(libc::EINVAL);
                return;
            }
        };

        match HashtreeFuse::unlink(self, parent, name) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let name = match name.to_str() {
            Some(value) => value,
            None => {
                reply.error(libc::EINVAL);
                return;
            }
        };

        match HashtreeFuse::rmdir(self, parent, name) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        let name = match name.to_str() {
            Some(value) => value,
            None => {
                reply.error(libc::EINVAL);
                return;
            }
        };
        let newname = match newname.to_str() {
            Some(value) => value,
            None => {
                reply.error(libc::EINVAL);
                return;
            }
        };

        match HashtreeFuse::rename(self, parent, name, newparent, newname) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<fuser::TimeOrNow>,
        _mtime: Option<fuser::TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        if let Some(size) = size {
            match self.truncate_for_fuse(ino, fh, size) {
                Ok(attr) => reply.attr(&TTL, &self.file_attr(&attr)),
                Err(err) => reply.error(err.errno()),
            }
        } else {
            match self.get_attr(ino) {
                Ok(attr) => reply.attr(&TTL, &self.file_attr(&attr)),
                Err(err) => reply.error(err.errno()),
            }
        }
    }

    fn opendir(&mut self, _req: &Request<'_>, ino: u64, _flags: i32, reply: ReplyOpen) {
        match self.open_dir_handle(ino) {
            Ok(dh) => reply.opened(dh, 0),
            Err(err) => reply.error(err.errno()),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let start = if offset < 0 { 0 } else { offset as usize };
        let snapshot = match self.read_dir_handle_snapshot(ino, fh, start == 0) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                reply.error(err.errno());
                return;
            }
        };

        for (index, (inode, kind, name)) in snapshot.entries.iter().enumerate().skip(start) {
            let next_offset = (index + 1) as i64;
            let full = reply.add(*inode, next_offset, Self::file_type(*kind), name);
            if full {
                break;
            }
        }

        reply.ok();
    }

    fn releasedir(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        _flags: i32,
        reply: ReplyEmpty,
    ) {
        if fh != 0 {
            self.release_dir_handle(fh);
        }
        reply.ok();
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        let stats = current_fs_stats();
        reply.statfs(
            stats.blocks,
            stats.bfree,
            stats.bavail,
            stats.files,
            stats.ffree,
            stats.bsize,
            stats.namelen,
            stats.frsize,
        );
    }
}
