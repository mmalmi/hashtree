use crate::paths::{decode_hex_stack, encode_hex_stack, remove_file_if_exists, BasePaths};
use crate::pins::PinStore;
#[cfg(unix)]
use crate::unix_io;
use crate::FsStats;
use hashtree_core::store::StoreError;
use hashtree_core::types::Hash;
use std::collections::HashSet;
#[cfg(not(unix))]
use std::fs;
#[cfg(unix)]
use std::os::fd::RawFd;
#[cfg(not(unix))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::SystemTime;

const MAX_WALK_WORKERS: usize = 8;
const PARALLEL_SHARD_THRESHOLD: usize = 4;

#[inline]
pub(crate) fn worker_count(work_items: usize, max_workers: usize) -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    work_items.min(cpus).min(max_workers).max(1)
}

#[inline]
fn is_hex_name(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(u8::is_ascii_hexdigit)
}

#[inline]
fn is_lower_hex(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[inline]
fn copy_name_into_hex(
    prefix: &[u8; 64],
    prefix_len: usize,
    name: &[u8],
) -> Option<([u8; 64], usize)> {
    let new_len = prefix_len + name.len();
    if new_len > 64 || !is_hex_name(name) {
        return None;
    }
    let mut next = *prefix;
    next[prefix_len..new_len].copy_from_slice(name);
    Some((next, new_len))
}

#[derive(Clone, Copy)]
enum BlobLayout {
    Primary,
    Legacy,
    Custom,
}

enum EvictionTarget {
    Primary,
    Legacy,
    Custom(PathBuf),
}

struct EvictionCandidate {
    hash: Hash,
    mtime: SystemTime,
    size: u64,
    target: EvictionTarget,
}

// ============================================================================
// Unix dirfd-based zero-PathBuf-allocation walker (macOS / Linux / BSD)
// ============================================================================
#[cfg(unix)]
mod imp {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    struct TopShard {
        name_cstr: [u8; 65],
        name_len: usize,
        hex_buf: [u8; 64],
        hex_len: usize,
        standard_l1: bool,
    }

    struct DirectFile {
        name_cstr: [u8; 65],
        name_len: usize,
        hash: Hash,
    }

    struct TopLevelEntries {
        shard_dirs: Vec<TopShard>,
        direct_files: Vec<DirectFile>,
    }

    fn read_top_level(base_fd: RawFd) -> Result<TopLevelEntries, StoreError> {
        let mut dir = match unix_io::DirStream::open_dup(base_fd) {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(TopLevelEntries {
                    shard_dirs: Vec::new(),
                    direct_files: Vec::new(),
                });
            }
            Err(e) => return Err(e.into()),
        };

        let mut shard_dirs = Vec::new();
        let mut direct_files = Vec::new();
        let empty_hex = [0u8; 64];
        let dir_raw_fd = dir.raw_fd();

        dir.for_each_entry(|name_ptr, name_bytes, d_type| {
            let (is_dir, is_file) = match d_type {
                libc::DT_DIR => (true, false),
                libc::DT_REG => (false, true),
                libc::DT_UNKNOWN => {
                    match unix_io::fstatat_raw(dir_raw_fd, name_ptr, libc::AT_SYMLINK_NOFOLLOW) {
                        Ok(st) => {
                            let kind = st.st_mode & libc::S_IFMT;
                            (kind == libc::S_IFDIR, kind == libc::S_IFREG)
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, false),
                        Err(e) => return Err(e.into()),
                    }
                }
                _ => (false, false),
            };

            if is_dir && name_bytes.len() < 64 {
                if let Some((hex_buf, hex_len)) = copy_name_into_hex(&empty_hex, 0, name_bytes) {
                    let mut name_cstr = [0u8; 65];
                    name_cstr[..name_bytes.len()].copy_from_slice(name_bytes);
                    name_cstr[name_bytes.len()] = 0;
                    let standard_l1 = name_bytes.len() == 2 && is_lower_hex(name_bytes);
                    shard_dirs.push(TopShard {
                        name_cstr,
                        name_len: name_bytes.len(),
                        hex_buf,
                        hex_len,
                        standard_l1,
                    });
                }
            } else if is_file && name_bytes.len() == 64 {
                if let Some((hex_buf, _)) = copy_name_into_hex(&empty_hex, 0, name_bytes) {
                    if let Some(hash) = decode_hex_stack(&hex_buf) {
                        let mut name_cstr = [0u8; 65];
                        name_cstr[..64].copy_from_slice(name_bytes);
                        name_cstr[64] = 0;
                        direct_files.push(DirectFile {
                            name_cstr,
                            name_len: 64,
                            hash,
                        });
                    }
                }
            }
            Ok(())
        })?;

        Ok(TopLevelEntries {
            shard_dirs,
            direct_files,
        })
    }

    #[derive(Clone, Copy)]
    struct WalkPrefix {
        hex: [u8; 64],
        len: usize,
        depth: u8,
        standard: bool,
    }

    struct UnixFileVisit<'a> {
        hash: Hash,
        dirfd: RawFd,
        name_ptr: *const libc::c_char,
        name_bytes: &'a [u8],
        cached_stat: Option<libc::stat>,
        layout: BlobLayout,
        rel_dir: &'a [u8],
    }

    /// Walk a shard directory via `openat`/`fdopendir` with zero `PathBuf` heap allocations.
    fn walk_dir_unix<F>(
        parent_fd: RawFd,
        dir_name_cstr: *const libc::c_char,
        prefix: WalkPrefix,
        rel_path_stack: &mut Vec<u8>,
        on_file: &mut F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(UnixFileVisit<'_>) -> Result<(), StoreError>,
    {
        let mut dir = match unix_io::DirStream::open_at(parent_fd, dir_name_cstr) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let dir_raw_fd = dir.raw_fd();

        dir.for_each_entry(|name_ptr, name_bytes, d_type| {
            let (is_dir, is_file, cached_stat) = match d_type {
                libc::DT_REG => (false, true, None),
                libc::DT_DIR => (true, false, None),
                libc::DT_UNKNOWN => {
                    match unix_io::fstatat_raw(dir_raw_fd, name_ptr, libc::AT_SYMLINK_NOFOLLOW) {
                        Ok(st) => {
                            let kind = st.st_mode & libc::S_IFMT;
                            (kind == libc::S_IFDIR, kind == libc::S_IFREG, Some(st))
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, false, None),
                        Err(e) => return Err(e.into()),
                    }
                }
                _ => (false, false, None),
            };

            if is_file {
                if prefix.len + name_bytes.len() != 64 {
                    return Ok(());
                }
                let Some((full_hex, _)) = copy_name_into_hex(&prefix.hex, prefix.len, name_bytes)
                else {
                    return Ok(());
                };
                let Some(hash) = decode_hex_stack(&full_hex) else {
                    return Ok(());
                };
                let layout = if prefix.standard && is_lower_hex(name_bytes) {
                    match (prefix.depth, prefix.len) {
                        (2, 4) => BlobLayout::Primary,
                        (1, 2) => BlobLayout::Legacy,
                        _ => BlobLayout::Custom,
                    }
                } else {
                    BlobLayout::Custom
                };
                on_file(UnixFileVisit {
                    hash,
                    dirfd: dir_raw_fd,
                    name_ptr,
                    name_bytes,
                    cached_stat,
                    layout,
                    rel_dir: rel_path_stack.as_slice(),
                })?;
            } else if is_dir && prefix.len + name_bytes.len() < 64 {
                let Some((next_hex, next_len)) =
                    copy_name_into_hex(&prefix.hex, prefix.len, name_bytes)
                else {
                    return Ok(());
                };
                let next_standard = prefix.standard
                    && prefix.depth == 1
                    && name_bytes.len() == 2
                    && is_lower_hex(name_bytes);
                let prev_len = rel_path_stack.len();
                if !rel_path_stack.is_empty() {
                    rel_path_stack.push(b'/');
                }
                rel_path_stack.extend_from_slice(name_bytes);
                let res = walk_dir_unix(
                    dir_raw_fd,
                    name_ptr,
                    WalkPrefix {
                        hex: next_hex,
                        len: next_len,
                        depth: prefix.depth.saturating_add(1),
                        standard: next_standard,
                    },
                    rel_path_stack,
                    on_file,
                );
                rel_path_stack.truncate(prev_len);
                res?;
            }
            Ok(())
        })
    }

    pub(crate) fn list_hashes(paths: &BasePaths) -> Result<Vec<Hash>, StoreError> {
        let base_fd = paths.base_fd();
        let top = read_top_level(base_fd)?;
        let mut hashes: Vec<Hash> = top.direct_files.into_iter().map(|f| f.hash).collect();

        if top.shard_dirs.len() < PARALLEL_SHARD_THRESHOLD {
            let mut rel_buf = Vec::new();
            for shard in &top.shard_dirs {
                rel_buf.clear();
                walk_dir_unix(
                    base_fd,
                    shard.name_cstr.as_ptr().cast::<libc::c_char>(),
                    WalkPrefix {
                        hex: shard.hex_buf,
                        len: shard.hex_len,
                        depth: 1,
                        standard: shard.standard_l1,
                    },
                    &mut rel_buf,
                    &mut |visit| {
                        hashes.push(visit.hash);
                        Ok(())
                    },
                )?;
            }
            return Ok(hashes);
        }

        let workers = worker_count(top.shard_dirs.len(), MAX_WALK_WORKERS);
        let next_idx = AtomicUsize::new(0);
        let shard_dirs = &top.shard_dirs;

        let parts: Vec<Result<Vec<Hash>, StoreError>> = std::thread::scope(|scope| {
            let next_idx = &next_idx;
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(move || {
                        let mut local = Vec::new();
                        let mut rel_buf = Vec::new();
                        loop {
                            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            let Some(shard) = shard_dirs.get(idx) else {
                                break;
                            };
                            rel_buf.clear();
                            walk_dir_unix(
                                base_fd,
                                shard.name_cstr.as_ptr().cast::<libc::c_char>(),
                                WalkPrefix {
                                    hex: shard.hex_buf,
                                    len: shard.hex_len,
                                    depth: 1,
                                    standard: shard.standard_l1,
                                },
                                &mut rel_buf,
                                &mut |visit| {
                                    local.push(visit.hash);
                                    Ok(())
                                },
                            )?;
                        }
                        Ok(local)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("list worker"))
                .collect()
        });

        let extra_len: usize = parts
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .map(Vec::len)
            .sum();
        hashes.reserve(extra_len);
        for part in parts {
            hashes.extend(part?);
        }
        Ok(hashes)
    }

    pub(crate) fn compute_stats(paths: &BasePaths, pins: &PinStore) -> Result<FsStats, StoreError> {
        let base_fd = paths.base_fd();
        let top = read_top_level(base_fd)?;
        let pinned_snapshot = pins.snapshot();
        let pinned_ref = pinned_snapshot.as_ref();

        let mut count = 0usize;
        let mut total_bytes = 0u64;
        let mut pinned_count = 0usize;
        let mut pinned_bytes = 0u64;

        for file in &top.direct_files {
            if let Some(st) =
                unix_io::stat_rel_if_exists(base_fd, &file.name_cstr[..=file.name_len])?
            {
                let size = st.st_size.max(0) as u64;
                count += 1;
                total_bytes += size;
                if pinned_ref.is_some_and(|set| set.contains(&file.hash)) {
                    pinned_count += 1;
                    pinned_bytes += size;
                }
            }
        }

        let scan_shard = |shard: &TopShard,
                          rel_buf: &mut Vec<u8>,
                          c: &mut usize,
                          tb: &mut u64,
                          pc: &mut usize,
                          pb: &mut u64|
         -> Result<(), StoreError> {
            rel_buf.clear();
            walk_dir_unix(
                base_fd,
                shard.name_cstr.as_ptr().cast::<libc::c_char>(),
                WalkPrefix {
                    hex: shard.hex_buf,
                    len: shard.hex_len,
                    depth: 1,
                    standard: shard.standard_l1,
                },
                rel_buf,
                &mut |visit| {
                    let st = match visit.cached_stat {
                        Some(st) => st,
                        None => match unix_io::fstatat_raw(
                            visit.dirfd,
                            visit.name_ptr,
                            libc::AT_SYMLINK_NOFOLLOW,
                        ) {
                            Ok(st) => st,
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                            Err(e) => return Err(e.into()),
                        },
                    };
                    let size = st.st_size.max(0) as u64;
                    *c += 1;
                    *tb += size;
                    if pinned_ref.is_some_and(|set| set.contains(&visit.hash)) {
                        *pc += 1;
                        *pb += size;
                    }
                    Ok(())
                },
            )
        };

        if top.shard_dirs.len() < PARALLEL_SHARD_THRESHOLD {
            let mut rel_buf = Vec::new();
            for shard in &top.shard_dirs {
                scan_shard(
                    shard,
                    &mut rel_buf,
                    &mut count,
                    &mut total_bytes,
                    &mut pinned_count,
                    &mut pinned_bytes,
                )?;
            }
            return Ok(FsStats {
                count,
                total_bytes,
                pinned_count,
                pinned_bytes,
            });
        }

        let workers = worker_count(top.shard_dirs.len(), MAX_WALK_WORKERS);
        let next_idx = AtomicUsize::new(0);
        let shard_dirs = &top.shard_dirs;

        let parts: Vec<Result<(usize, u64, usize, u64), StoreError>> =
            std::thread::scope(|scope| {
                let next_idx = &next_idx;
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        scope.spawn(move || {
                            let (mut c, mut tb, mut pc, mut pb) = (0usize, 0u64, 0usize, 0u64);
                            let mut rel_buf = Vec::new();
                            loop {
                                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                                let Some(shard) = shard_dirs.get(idx) else {
                                    break;
                                };
                                scan_shard(shard, &mut rel_buf, &mut c, &mut tb, &mut pc, &mut pb)?;
                            }
                            Ok((c, tb, pc, pb))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("stats worker"))
                    .collect()
            });

        for part in parts {
            let (c, tb, pc, pb) = part?;
            count += c;
            total_bytes += tb;
            pinned_count += pc;
            pinned_bytes += pb;
        }

        Ok(FsStats {
            count,
            total_bytes,
            pinned_count,
            pinned_bytes,
        })
    }

    pub(crate) fn collect_for_eviction(
        paths: &BasePaths,
        pinned_ref: Option<&HashSet<Hash>>,
    ) -> Result<(u64, Vec<EvictionCandidate>), StoreError> {
        let base_fd = paths.base_fd();
        let top = read_top_level(base_fd)?;

        let mut current_bytes = 0u64;
        let mut candidates = Vec::new();

        for file in top.direct_files {
            if let Ok(Some(st)) =
                unix_io::stat_rel_if_exists(base_fd, &file.name_cstr[..=file.name_len])
            {
                let size = st.st_size.max(0) as u64;
                current_bytes = current_bytes.saturating_add(size);
                if !pinned_ref.is_some_and(|set| set.contains(&file.hash)) {
                    let full_path = paths
                        .base_path()
                        .join(OsStr::from_bytes(&file.name_cstr[..file.name_len]));
                    candidates.push(EvictionCandidate {
                        hash: file.hash,
                        mtime: unix_io::stat_mtime(&st),
                        size,
                        target: EvictionTarget::Custom(full_path),
                    });
                }
            }
        }

        let base_path = paths.base_path();
        let collect_shard = |shard: &TopShard,
                             rel_buf: &mut Vec<u8>,
                             bytes_acc: &mut u64,
                             out: &mut Vec<EvictionCandidate>| {
            rel_buf.clear();
            rel_buf.extend_from_slice(&shard.name_cstr[..shard.name_len]);
            let _ = walk_dir_unix(
                base_fd,
                shard.name_cstr.as_ptr().cast::<libc::c_char>(),
                WalkPrefix {
                    hex: shard.hex_buf,
                    len: shard.hex_len,
                    depth: 1,
                    standard: shard.standard_l1,
                },
                rel_buf,
                &mut |visit| {
                    let st = match visit.cached_stat {
                        Some(st) => st,
                        None => match unix_io::fstatat_raw(
                            visit.dirfd,
                            visit.name_ptr,
                            libc::AT_SYMLINK_NOFOLLOW,
                        ) {
                            Ok(st) => st,
                            Err(_) => return Ok(()),
                        },
                    };
                    let size = st.st_size.max(0) as u64;
                    *bytes_acc = bytes_acc.saturating_add(size);
                    if !pinned_ref.is_some_and(|set| set.contains(&visit.hash)) {
                        let target = match visit.layout {
                            BlobLayout::Primary => EvictionTarget::Primary,
                            BlobLayout::Legacy => EvictionTarget::Legacy,
                            BlobLayout::Custom => {
                                let mut full = base_path.to_path_buf();
                                full.push(OsStr::from_bytes(visit.rel_dir));
                                full.push(OsStr::from_bytes(visit.name_bytes));
                                EvictionTarget::Custom(full)
                            }
                        };
                        out.push(EvictionCandidate {
                            hash: visit.hash,
                            mtime: unix_io::stat_mtime(&st),
                            size,
                            target,
                        });
                    }
                    Ok(())
                },
            );
        };

        if top.shard_dirs.len() < PARALLEL_SHARD_THRESHOLD {
            let mut rel_buf = Vec::with_capacity(64);
            for shard in &top.shard_dirs {
                collect_shard(shard, &mut rel_buf, &mut current_bytes, &mut candidates);
            }
        } else {
            let workers = worker_count(top.shard_dirs.len(), MAX_WALK_WORKERS);
            let next_idx = AtomicUsize::new(0);
            let shard_dirs = &top.shard_dirs;

            let parts: Vec<(u64, Vec<EvictionCandidate>)> = std::thread::scope(|scope| {
                let next_idx = &next_idx;
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        scope.spawn(move || {
                            let mut local_bytes = 0u64;
                            let mut local_candidates = Vec::new();
                            let mut rel_buf = Vec::with_capacity(64);
                            loop {
                                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                                let Some(shard) = shard_dirs.get(idx) else {
                                    break;
                                };
                                collect_shard(
                                    shard,
                                    &mut rel_buf,
                                    &mut local_bytes,
                                    &mut local_candidates,
                                );
                            }
                            (local_bytes, local_candidates)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("evict scan worker"))
                    .collect()
            });

            let extra: usize = parts.iter().map(|(_, v)| v.len()).sum();
            candidates.reserve(extra);
            for (bytes, part) in parts {
                current_bytes = current_bytes.saturating_add(bytes);
                candidates.extend(part);
            }
        }

        Ok((current_bytes, candidates))
    }
}

// ============================================================================
// Portable std::fs walker (Windows and non-Unix platforms)
// ============================================================================
#[cfg(not(unix))]
mod imp {
    use super::*;

    struct TopLevelEntries {
        shard_dirs: Vec<(PathBuf, [u8; 64], usize, bool)>,
        direct_files: Vec<(PathBuf, Hash)>,
    }

    fn read_top_level(base_path: &Path) -> Result<TopLevelEntries, StoreError> {
        let entries = match fs::read_dir(base_path) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(TopLevelEntries {
                    shard_dirs: Vec::new(),
                    direct_files: Vec::new(),
                });
            }
            Err(e) => return Err(e.into()),
        };

        let mut shard_dirs = Vec::new();
        let mut direct_files = Vec::new();
        let empty_hex = [0u8; 64];

        for entry in entries {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let os_name = entry.file_name();
            let Some(name_str) = os_name.to_str() else {
                continue;
            };
            let name_bytes = name_str.as_bytes();
            if file_type.is_dir() {
                if name_bytes.len() < 64 {
                    if let Some((hex_buf, len)) = copy_name_into_hex(&empty_hex, 0, name_bytes) {
                        let standard_l1 = name_bytes.len() == 2 && is_lower_hex(name_bytes);
                        shard_dirs.push((entry.path(), hex_buf, len, standard_l1));
                    }
                }
            } else if file_type.is_file() && name_bytes.len() == 64 {
                if let Some((hex_buf, _)) = copy_name_into_hex(&empty_hex, 0, name_bytes) {
                    if let Some(hash) = decode_hex_stack(&hex_buf) {
                        direct_files.push((entry.path(), hash));
                    }
                }
            }
        }

        Ok(TopLevelEntries {
            shard_dirs,
            direct_files,
        })
    }

    fn walk_dir_recursive<F>(
        dir: &Path,
        hex_prefix: &[u8; 64],
        prefix_len: usize,
        depth: u8,
        standard_prefix: bool,
        on_file: &mut F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(Hash, &fs::DirEntry, BlobLayout) -> Result<(), StoreError>,
    {
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };

        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let os_name = entry.file_name();
            let Some(name_str) = os_name.to_str() else {
                continue;
            };
            let name_bytes = name_str.as_bytes();

            if file_type.is_file() {
                if prefix_len + name_bytes.len() != 64 {
                    continue;
                }
                let Some((full_hex, _)) = copy_name_into_hex(hex_prefix, prefix_len, name_bytes)
                else {
                    continue;
                };
                let Some(hash) = decode_hex_stack(&full_hex) else {
                    continue;
                };
                let layout = if standard_prefix && is_lower_hex(name_bytes) {
                    match (depth, prefix_len) {
                        (2, 4) => BlobLayout::Primary,
                        (1, 2) => BlobLayout::Legacy,
                        _ => BlobLayout::Custom,
                    }
                } else {
                    BlobLayout::Custom
                };
                on_file(hash, &entry, layout)?;
            } else if file_type.is_dir() && prefix_len + name_bytes.len() < 64 {
                let Some((next_hex, next_len)) =
                    copy_name_into_hex(hex_prefix, prefix_len, name_bytes)
                else {
                    continue;
                };
                let next_standard = standard_prefix
                    && depth == 1
                    && name_bytes.len() == 2
                    && is_lower_hex(name_bytes);
                walk_dir_recursive(
                    &entry.path(),
                    &next_hex,
                    next_len,
                    depth.saturating_add(1),
                    next_standard,
                    on_file,
                )?;
            }
        }

        Ok(())
    }

    pub(crate) fn list_hashes(paths: &BasePaths) -> Result<Vec<Hash>, StoreError> {
        let top = read_top_level(paths.base_path())?;
        let mut hashes: Vec<Hash> = top.direct_files.into_iter().map(|(_, h)| h).collect();

        if top.shard_dirs.len() < PARALLEL_SHARD_THRESHOLD {
            for (dir, hex_buf, len, standard) in &top.shard_dirs {
                walk_dir_recursive(dir, hex_buf, *len, 1, *standard, &mut |hash, _, _| {
                    hashes.push(hash);
                    Ok(())
                })?;
            }
            return Ok(hashes);
        }

        let workers = worker_count(top.shard_dirs.len(), MAX_WALK_WORKERS);
        let next_idx = AtomicUsize::new(0);
        let shard_dirs = &top.shard_dirs;

        let parts: Vec<Result<Vec<Hash>, StoreError>> = std::thread::scope(|scope| {
            let next_idx = &next_idx;
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(move || {
                        let mut local = Vec::new();
                        loop {
                            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            let Some((dir, hex_buf, len, standard)) = shard_dirs.get(idx) else {
                                break;
                            };
                            walk_dir_recursive(
                                dir,
                                hex_buf,
                                *len,
                                1,
                                *standard,
                                &mut |hash, _, _| {
                                    local.push(hash);
                                    Ok(())
                                },
                            )?;
                        }
                        Ok(local)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("list worker"))
                .collect()
        });

        let extra_len: usize = parts
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .map(Vec::len)
            .sum();
        hashes.reserve(extra_len);
        for part in parts {
            hashes.extend(part?);
        }
        Ok(hashes)
    }

    pub(crate) fn compute_stats(paths: &BasePaths, pins: &PinStore) -> Result<FsStats, StoreError> {
        let top = read_top_level(paths.base_path())?;
        let pinned_snapshot = pins.snapshot();
        let pinned_ref = pinned_snapshot.as_ref();

        let mut count = 0usize;
        let mut total_bytes = 0u64;
        let mut pinned_count = 0usize;
        let mut pinned_bytes = 0u64;

        for (path, hash) in &top.direct_files {
            match fs::metadata(path) {
                Ok(meta) => {
                    let size = meta.len();
                    count += 1;
                    total_bytes += size;
                    if pinned_ref.is_some_and(|set| set.contains(hash)) {
                        pinned_count += 1;
                        pinned_bytes += size;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }

        let scan_shard = |dir: &Path,
                          hex_buf: &[u8; 64],
                          len: usize,
                          standard: bool,
                          c: &mut usize,
                          tb: &mut u64,
                          pc: &mut usize,
                          pb: &mut u64|
         -> Result<(), StoreError> {
            walk_dir_recursive(dir, hex_buf, len, 1, standard, &mut |hash, entry, _| {
                let meta = match entry.metadata() {
                    Ok(m) => m,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(e) => return Err(e.into()),
                };
                let size = meta.len();
                *c += 1;
                *tb += size;
                if pinned_ref.is_some_and(|set| set.contains(&hash)) {
                    *pc += 1;
                    *pb += size;
                }
                Ok(())
            })
        };

        if top.shard_dirs.len() < PARALLEL_SHARD_THRESHOLD {
            for (dir, hex_buf, len, standard) in &top.shard_dirs {
                scan_shard(
                    dir,
                    hex_buf,
                    *len,
                    *standard,
                    &mut count,
                    &mut total_bytes,
                    &mut pinned_count,
                    &mut pinned_bytes,
                )?;
            }
            return Ok(FsStats {
                count,
                total_bytes,
                pinned_count,
                pinned_bytes,
            });
        }

        let workers = worker_count(top.shard_dirs.len(), MAX_WALK_WORKERS);
        let next_idx = AtomicUsize::new(0);
        let shard_dirs = &top.shard_dirs;

        let parts: Vec<Result<(usize, u64, usize, u64), StoreError>> =
            std::thread::scope(|scope| {
                let next_idx = &next_idx;
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        scope.spawn(move || {
                            let (mut c, mut tb, mut pc, mut pb) = (0usize, 0u64, 0usize, 0u64);
                            loop {
                                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                                let Some((dir, hex_buf, len, standard)) = shard_dirs.get(idx)
                                else {
                                    break;
                                };
                                scan_shard(
                                    dir, hex_buf, *len, *standard, &mut c, &mut tb, &mut pc,
                                    &mut pb,
                                )?;
                            }
                            Ok((c, tb, pc, pb))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("stats worker"))
                    .collect()
            });

        for part in parts {
            let (c, tb, pc, pb) = part?;
            count += c;
            total_bytes += tb;
            pinned_count += pc;
            pinned_bytes += pb;
        }

        Ok(FsStats {
            count,
            total_bytes,
            pinned_count,
            pinned_bytes,
        })
    }

    pub(crate) fn collect_for_eviction(
        paths: &BasePaths,
        pinned_ref: Option<&HashSet<Hash>>,
    ) -> Result<(u64, Vec<EvictionCandidate>), StoreError> {
        let top = read_top_level(paths.base_path())?;
        let mut current_bytes = 0u64;
        let mut candidates = Vec::new();

        for (path, hash) in top.direct_files {
            if let Ok(meta) = fs::metadata(&path) {
                let size = meta.len();
                current_bytes = current_bytes.saturating_add(size);
                if !pinned_ref.is_some_and(|set| set.contains(&hash)) {
                    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    candidates.push(EvictionCandidate {
                        hash,
                        mtime,
                        size,
                        target: EvictionTarget::Custom(path),
                    });
                }
            }
        }

        let collect_shard = |dir: &Path,
                             hex_buf: &[u8; 64],
                             len: usize,
                             standard: bool,
                             bytes_acc: &mut u64,
                             out: &mut Vec<EvictionCandidate>| {
            let _ = walk_dir_recursive(
                dir,
                hex_buf,
                len,
                1,
                standard,
                &mut |hash, entry, layout| {
                    let Ok(meta) = entry.metadata() else {
                        return Ok(());
                    };
                    let size = meta.len();
                    *bytes_acc = bytes_acc.saturating_add(size);
                    if !pinned_ref.is_some_and(|set| set.contains(&hash)) {
                        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                        let target = match layout {
                            BlobLayout::Primary => EvictionTarget::Primary,
                            BlobLayout::Legacy => EvictionTarget::Legacy,
                            BlobLayout::Custom => EvictionTarget::Custom(entry.path()),
                        };
                        out.push(EvictionCandidate {
                            hash,
                            mtime,
                            size,
                            target,
                        });
                    }
                    Ok(())
                },
            );
        };

        if top.shard_dirs.len() < PARALLEL_SHARD_THRESHOLD {
            for (dir, hex_buf, len, standard) in &top.shard_dirs {
                collect_shard(
                    dir,
                    hex_buf,
                    *len,
                    *standard,
                    &mut current_bytes,
                    &mut candidates,
                );
            }
        } else {
            let workers = worker_count(top.shard_dirs.len(), MAX_WALK_WORKERS);
            let next_idx = AtomicUsize::new(0);
            let shard_dirs = &top.shard_dirs;

            let parts: Vec<(u64, Vec<EvictionCandidate>)> = std::thread::scope(|scope| {
                let next_idx = &next_idx;
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        scope.spawn(move || {
                            let mut local_bytes = 0u64;
                            let mut local_candidates = Vec::new();
                            loop {
                                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                                let Some((dir, hex_buf, len, standard)) = shard_dirs.get(idx)
                                else {
                                    break;
                                };
                                collect_shard(
                                    dir,
                                    hex_buf,
                                    *len,
                                    *standard,
                                    &mut local_bytes,
                                    &mut local_candidates,
                                );
                            }
                            (local_bytes, local_candidates)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("evict scan worker"))
                    .collect()
            });

            let extra: usize = parts.iter().map(|(_, v)| v.len()).sum();
            candidates.reserve(extra);
            for (bytes, part) in parts {
                current_bytes = current_bytes.saturating_add(bytes);
                candidates.extend(part);
            }
        }

        Ok((current_bytes, candidates))
    }
}

pub(crate) fn list_hashes(paths: &BasePaths) -> Result<Vec<Hash>, StoreError> {
    imp::list_hashes(paths)
}

pub(crate) fn compute_stats(paths: &BasePaths, pins: &PinStore) -> Result<FsStats, StoreError> {
    imp::compute_stats(paths, pins)
}

/// Single-pass eviction: scans the filesystem once in parallel, checks `max_bytes`,
/// selects the oldest blobs that are neither pinned nor `retained` down to `90%` of
/// `max_bytes`, and unlinks in parallel.
pub(crate) fn evict_if_over_limit(
    paths: &BasePaths,
    pins: &PinStore,
    retained: &HashSet<Hash>,
    max_bytes: u64,
) -> Result<u64, StoreError> {
    if max_bytes == 0 {
        return Ok(0);
    }

    let mut kept = pins.snapshot().unwrap_or_default();
    kept.extend(retained);
    let kept_ref = (!kept.is_empty()).then_some(&kept);
    let Ok((current_bytes, mut candidates)) = imp::collect_for_eviction(paths, kept_ref) else {
        return Ok(0);
    };

    if current_bytes <= max_bytes {
        return Ok(0);
    }

    // Evict to 90% of max
    let target_bytes = max_bytes * 9 / 10;
    let to_free = current_bytes.saturating_sub(target_bytes);
    if to_free == 0 || candidates.is_empty() {
        return Ok(0);
    }

    // Oldest mtime first (FIFO)
    candidates.sort_unstable_by_key(|c| c.mtime);

    // Select the exact oldest unpinned prefix needed to reach `to_free`
    let mut selected_indices = Vec::new();
    let mut planned_free = 0u64;
    let mut cursor = 0usize;
    while cursor < candidates.len() && planned_free < to_free {
        let cand = &candidates[cursor];
        cursor += 1;
        if pins.is_pinned(&cand.hash) {
            continue;
        }
        planned_free = planned_free.saturating_add(cand.size);
        selected_indices.push(cursor - 1);
    }

    let mut freed = unlink_candidates(paths, &candidates, &selected_indices);

    // If concurrent external deletions caused a shortfall, continue sequentially through remaining candidates.
    while freed < to_free && cursor < candidates.len() {
        let cand = &candidates[cursor];
        cursor += 1;
        if pins.is_pinned(&cand.hash) {
            continue;
        }
        if unlink_one_candidate(paths, cand) {
            freed = freed.saturating_add(cand.size);
        }
    }

    Ok(freed)
}

#[inline]
fn unlink_one_candidate(paths: &BasePaths, cand: &EvictionCandidate) -> bool {
    let removed = match &cand.target {
        EvictionTarget::Primary => {
            let hex = encode_hex_stack(&cand.hash);
            paths.unlink_primary_if_exists(&hex)
        }
        EvictionTarget::Legacy => {
            let hex = encode_hex_stack(&cand.hash);
            paths.unlink_legacy_if_exists(&hex)
        }
        EvictionTarget::Custom(path) => remove_file_if_exists(path),
    };
    matches!(removed, Ok(true))
}

fn unlink_candidates(
    paths: &BasePaths,
    candidates: &[EvictionCandidate],
    indices: &[usize],
) -> u64 {
    if indices.len() < 32 {
        let mut freed = 0u64;
        for &idx in indices {
            let cand = &candidates[idx];
            if unlink_one_candidate(paths, cand) {
                freed = freed.saturating_add(cand.size);
            }
        }
        return freed;
    }

    // Sort indices by hash prefix so each worker unlinks disjoint shard directories
    let mut ordered = indices.to_vec();
    ordered.sort_unstable_by_key(|&idx| (candidates[idx].hash[0], candidates[idx].hash[1]));

    let workers = worker_count(ordered.len() / 16, MAX_WALK_WORKERS);
    let chunk_size = ordered.len().div_ceil(workers);
    let total_freed = AtomicU64::new(0);

    std::thread::scope(|scope| {
        let total_freed = &total_freed;
        for chunk in ordered.chunks(chunk_size) {
            scope.spawn(move || {
                let mut local_freed = 0u64;
                for &idx in chunk {
                    let cand = &candidates[idx];
                    if unlink_one_candidate(paths, cand) {
                        local_freed = local_freed.saturating_add(cand.size);
                    }
                }
                total_freed.fetch_add(local_freed, Ordering::Relaxed);
            });
        }
    });

    total_freed.load(Ordering::Relaxed)
}
