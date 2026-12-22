#![doc = include_str!("../README.md")]

mod configured;
mod external_file;
mod managed_env;
mod migration;
mod migration_audit;
pub mod nvme_cache;
pub mod pack_footer;
mod parallel_key_scan;
mod physical_space;
pub use physical_space::{
    PhysicalSpaceGuard, MAX_GUARDED_WRITE_BYTES, PHYSICAL_SPACE_METADATA_MARGIN,
};
mod pool;

pub use configured::{
    configured_external_blob_options, open_configured_lmdb_blob_store, open_shared_lmdb_blob_store,
    open_shared_lmdb_blob_store_with_space_guard, pool_audit_read_only_enabled,
    ConfiguredLmdbBlobStore, LOCAL_ADD_EXTERNAL_BLOB_DIR_NAME, POOL_AUDIT_READ_ONLY_ENV,
    POOL_AUDIT_READ_ONLY_ERROR, SHARED_BLOB_MIN_MAP_SIZE_BYTES, SHARED_BLOB_POOL_DIR_NAME,
};
pub use heed::{PinnedLmdbFileIdentity, PinnedLmdbIdentity};
pub use migration::{
    audit_lmdb_source_batch_with_max_buffer_bytes, migrate_lmdb_batch,
    migrate_lmdb_batch_with_max_buffer_bytes,
    migrate_lmdb_batch_with_max_buffer_bytes_and_authorizer,
    migrate_lmdb_hashes_with_max_buffer_bytes_and_authorizer,
    reconcile_lmdb_source_batch_with_max_buffer_bytes_and_authorizer,
    reconcile_lmdb_source_entries_with_max_buffer_bytes_and_authorizer,
    reconcile_lmdb_source_hashes_with_max_buffer_bytes_and_authorizer,
    reconcile_lmdb_source_union_page_with_max_buffer_bytes_and_authorizer, LmdbSourceAuditBatch,
    PoolMigrationBatch, DEFAULT_POOL_MIGRATION_MAX_BUFFER_BYTES,
};
pub use migration_audit::{PoolMigrationAuditStore, PoolMigrationAuditSummary};
pub use nvme_cache::{NvmeBlobCache, NvmeBlobCacheConfig, NvmeBlobCacheStats};
pub use pack_footer::{
    encode_pack_footer, read_pack_footer, read_pack_footer_path, PackFooterEntry,
};
pub use parallel_key_scan::{LmdbParallelRawKeyScanner, MAX_PARALLEL_RAW_KEY_SCAN_CONCURRENCY};
pub use pool::{
    export_pool_mirror_recovery, rebuild_pool_from_mirror_recovery, PoolCatalogLocation,
    PoolDeleteProtectionChange, PoolDeleteProtectionGuard, PoolDeleteProtectionStatus,
    PoolMaintenanceReport, PoolManifestIdentity, PoolMemberConfig, PoolMemberId,
    PoolMemberRuntimePaths, PoolMemberState, PoolMemberStatus, PoolMirrorMemberExportSummary,
    PoolMirrorMemberRebuildSummary, PoolMirrorRebuildOptions, PoolMirrorRebuildReport,
    PoolMirrorRecoveryExportOptions, PoolMirrorRecoveryExportReport, PoolPhysicalAudit,
    PoolReadBatchItem, PoolStalePending, PoolStalePendingCleanupReport, PoolStore, PoolStoreConfig,
    PoolStoreReader, PoolTemperatureConfig, PoolTemperatureReport, PoolTerminalAudit,
    ReadOnlyPoolCatalogAudit, ReadOnlyPoolManifestMember, ReadOnlyPoolManifestSnapshot,
    ReadOnlyPoolStore, POOL_DELETE_PROTECTED,
};

/// Summary of on-disk external pack files versus live LMDB references.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExternalPackAudit {
    pub live_pack_files: u64,
    pub live_pack_bytes_on_disk: u64,
    pub live_pack_referenced_bytes: u64,
    pub unreferenced_pack_files: u64,
    pub unreferenced_pack_bytes: u64,
    pub packed_blobs: u64,
    pub loose_external_blobs: u64,
    pub inline_blobs: u64,
}

/// Summary of unreferenced external pack files reclaimed during a maintenance or eviction pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExternalPackReclaimReport {
    pub removed_pack_files: u64,
    pub removed_pack_bytes: u64,
    pub removed_temp_files: u64,
    pub removed_temp_bytes: u64,
}

impl ExternalPackReclaimReport {
    pub fn total_removed_bytes(&self) -> u64 {
        self.removed_pack_bytes
            .saturating_add(self.removed_temp_bytes)
    }

    pub fn merge(&mut self, other: Self) {
        self.removed_pack_files = self
            .removed_pack_files
            .saturating_add(other.removed_pack_files);
        self.removed_pack_bytes = self
            .removed_pack_bytes
            .saturating_add(other.removed_pack_bytes);
        self.removed_temp_files = self
            .removed_temp_files
            .saturating_add(other.removed_temp_files);
        self.removed_temp_bytes = self
            .removed_temp_bytes
            .saturating_add(other.removed_temp_bytes);
    }
}

/// Result of verifying a single blob payload against its metadata and SHA-256 key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifiedBlob {
    /// The hash is not present in this store.
    Missing,
    /// The payload exists, matches its declared size, and hashes to its key.
    Verified(u64),
    /// An entry exists, but its payload size or SHA-256 digest does not match.
    Corrupt,
}

pub(crate) enum VerifyBatchOutcome {
    Verified,
    Missing,
    Corrupt,
}

use async_trait::async_trait;
use hashtree_core::store::{PutManyReport, Store, StoreError, StoreStats};
use hashtree_core::{to_hex, types::Hash};
use heed::types::*;
use heed::{Database, EnvFlags, EnvOpenOptions, Error as HeedError, MdbError, PutFlags};
use managed_env::ManagedEnv;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

// Re-export sha256 for convenience
pub use hashtree_core::hash::sha256 as compute_sha256;

#[cfg(target_pointer_width = "64")]
const DEFAULT_MAP_SIZE: usize = 10 * 1024 * 1024 * 1024;
#[cfg(target_pointer_width = "32")]
const DEFAULT_MAP_SIZE: usize = 1024 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_READERS: u32 = 1024;
pub(crate) const DATABASE_COUNT: u32 = 5;
const REOPEN_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;
const EVICTION_BATCH_TARGET_BYTES: u64 = 256 * 1024 * 1024;
const EVICTION_BATCH_MAX_ITEMS: usize = 4096;
const LEGACY_BLOB_META_BYTES: usize = 16;
const BLOB_META_BYTES: usize = 24;
const ORDER_KEY_BYTES: usize = 40;
const PIN_COUNT_BYTES: usize = 4;
const STORE_TOTALS_BYTES: usize = 32;
pub(crate) const STORE_TOTALS_KEY: &[u8] = b"totals";
const NEXT_ORDER_BYTES: usize = 8;
pub(crate) const NEXT_ORDER_KEY: &[u8] = b"next_order";
const NEXT_ORDER_MIGRATION_FLOOR: u64 = 1 << 48;
const EXTERNAL_BLOB_MARKER_PREFIX: &[u8] = b"\0hashtree-lmdb-external-blob-v1\0";
const EXTERNAL_PACK_MARKER_PREFIX: &[u8] = b"\0hashtree-lmdb-external-pack-v1\0";
// Upper bound on valid external pack markers (32-byte prefix + 2-byte name len + filename +
// 16-byte offset/len). Checking length before reading marker bytes lets full-DB scans skip
// large inline blobs without faulting LMDB overflow pages.
const MAX_EXTERNAL_PACK_MARKER_BYTES: usize = EXTERNAL_PACK_MARKER_PREFIX.len() + 2 + 1024 + 16;
const LMDB_NO_READ_AHEAD_ENV: &str = "HTREE_LMDB_NO_READ_AHEAD";
const LMDB_NO_SYNC_ENV: &str = "HTREE_LMDB_NO_SYNC";
const LMDB_NO_META_SYNC_ENV: &str = "HTREE_LMDB_NO_META_SYNC";
const LMDB_EXTERNAL_BLOB_MIN_BYTES_ENV: &str = "HTREE_LMDB_EXTERNAL_BLOB_MIN_BYTES";
const LMDB_EXTERNAL_BLOB_DIR_ENV: &str = "HTREE_LMDB_EXTERNAL_BLOB_DIR";
const LMDB_EXTERNAL_BLOB_SYNC_ENV: &str = "HTREE_LMDB_EXTERNAL_BLOB_SYNC";
const LMDB_EXTERNAL_BLOB_PACK_TARGET_BYTES_ENV: &str = "HTREE_LMDB_EXTERNAL_BLOB_PACK_TARGET_BYTES";
static EXTERNAL_PACK_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
pub(crate) struct BlobMeta {
    pub(crate) order: u64,
    pub(crate) size: u64,
    pub(crate) last_accessed_at: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StoreTotals {
    pub(crate) count: u64,
    pub(crate) total_bytes: u64,
    pub(crate) pinned_count: u64,
    pub(crate) pinned_bytes: u64,
}

const PACK_FD_CACHE_CAPACITY: usize = 256;

#[cfg(unix)]
#[derive(Debug)]
struct CachedPackFile {
    file: File,
    len: u64,
}

#[cfg(unix)]
#[derive(Debug)]
struct PackFdCacheEntry {
    pack: Arc<CachedPackFile>,
    last_used: u64,
}

#[cfg(unix)]
#[derive(Debug, Default)]
struct PackFdCacheInner {
    clock: u64,
    entries: HashMap<String, PackFdCacheEntry>,
}

#[cfg(unix)]
#[derive(Debug, Default)]
struct PackFdCache {
    inner: Mutex<PackFdCacheInner>,
}

#[cfg(unix)]
impl PackFdCache {
    fn get(&self, pack_name: &str) -> Option<Arc<CachedPackFile>> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.clock = inner.clock.wrapping_add(1);
        let tick = inner.clock;
        let entry = inner.entries.get_mut(pack_name)?;
        entry.last_used = tick;
        Some(Arc::clone(&entry.pack))
    }

    fn insert(&self, pack_name: String, pack: Arc<CachedPackFile>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.clock = inner.clock.wrapping_add(1);
        let tick = inner.clock;
        if inner.entries.len() >= PACK_FD_CACHE_CAPACITY && !inner.entries.contains_key(&pack_name)
        {
            if let Some(evict_key) = inner
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            {
                inner.entries.remove(&evict_key);
            }
        }
        inner.entries.insert(
            pack_name,
            PackFdCacheEntry {
                pack,
                last_used: tick,
            },
        );
    }

    fn remove(&self, pack_name: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.remove(pack_name);
    }
}

#[derive(Debug, Clone)]
struct ExternalBlobConfig {
    base_path: PathBuf,
    min_bytes: usize,
    sync: bool,
    pack_target_bytes: Option<usize>,
    #[cfg(unix)]
    pinned_root: Option<Arc<PinnedExternalRoot>>,
    #[cfg(unix)]
    pack_fd_cache: Arc<PackFdCache>,
}

#[cfg(unix)]
#[derive(Debug)]
struct PinnedExternalRoot {
    directory: File,
}

/// Options for storing larger LMDB blobs in normal files.
#[derive(Debug, Clone)]
pub struct ExternalBlobOptions {
    pub base_path: PathBuf,
    pub min_bytes: usize,
    pub sync: bool,
    pub pack_target_bytes: Option<usize>,
}

impl ExternalBlobOptions {
    /// Build external-blob options from the standard hashtree LMDB environment.
    pub fn from_env(env_path: &Path) -> Option<Self> {
        ExternalBlobConfig::from_env(env_path).map(Into::into)
    }

    /// Override only the base directory, keeping the remaining env-derived knobs.
    pub fn with_base_path(mut self, base_path: PathBuf) -> Self {
        self.base_path = base_path;
        self
    }
}

impl ExternalBlobConfig {
    fn from_env(env_path: &Path) -> Option<Self> {
        let min_bytes = std::env::var(LMDB_EXTERNAL_BLOB_MIN_BYTES_ENV)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)?;
        let base_path = std::env::var(LMDB_EXTERNAL_BLOB_DIR_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| env_path.join("external-blobs"));
        let sync = env_bool(LMDB_EXTERNAL_BLOB_SYNC_ENV).unwrap_or(true);
        let pack_target_bytes = std::env::var(LMDB_EXTERNAL_BLOB_PACK_TARGET_BYTES_ENV)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0);
        Some(Self {
            base_path,
            min_bytes,
            sync,
            pack_target_bytes,
            #[cfg(unix)]
            pinned_root: None,
            #[cfg(unix)]
            pack_fd_cache: Arc::new(PackFdCache::default()),
        })
    }
}

impl From<ExternalBlobConfig> for ExternalBlobOptions {
    fn from(config: ExternalBlobConfig) -> Self {
        Self {
            base_path: config.base_path,
            min_bytes: config.min_bytes,
            sync: config.sync,
            pack_target_bytes: config.pack_target_bytes,
        }
    }
}

impl From<ExternalBlobOptions> for ExternalBlobConfig {
    fn from(options: ExternalBlobOptions) -> Self {
        Self {
            base_path: options.base_path,
            min_bytes: options.min_bytes,
            sync: options.sync,
            pack_target_bytes: options.pack_target_bytes,
            #[cfg(unix)]
            pinned_root: None,
            #[cfg(unix)]
            pack_fd_cache: Arc::new(PackFdCache::default()),
        }
    }
}

impl ExternalBlobConfig {
    fn prepare_runtime(self) -> Result<Self, StoreError> {
        #[cfg(target_os = "linux")]
        {
            let mut prepared = self;
            if is_linux_proc_fd_directory(&prepared.base_path) {
                prepared.pinned_root =
                    Some(Arc::new(PinnedExternalRoot::open(&prepared.base_path)?));
            }
            return Ok(prepared);
        }
        #[cfg(not(target_os = "linux"))]
        Ok(self)
    }

    fn relative_blob_path(hash: &Hash) -> PathBuf {
        let hex = to_hex(hash);
        PathBuf::from(&hex[..2]).join(&hex[2..4]).join(&hex[4..])
    }

    fn relative_pack_path(pack_name: &str) -> PathBuf {
        PathBuf::from("packs").join(&pack_name[..2]).join(pack_name)
    }

    fn open_relative(&self, relative: &Path) -> Result<File, StoreError> {
        #[cfg(unix)]
        if let Some(root) = &self.pinned_root {
            return root.open_regular(relative);
        }
        File::open(self.base_path.join(relative)).map_err(StoreError::Io)
    }

    #[cfg(unix)]
    fn open_pack_cached(&self, pack_name: &str) -> Result<Arc<CachedPackFile>, StoreError> {
        if let Some(cached) = self.pack_fd_cache.get(pack_name) {
            return Ok(cached);
        }
        let file = self.open_relative(&Self::relative_pack_path(pack_name))?;
        let len = file
            .metadata()
            .map_err(|e| StoreError::Other(format!("stat external pack failed: {e}")))?
            .len();
        let pack = Arc::new(CachedPackFile { file, len });
        self.pack_fd_cache
            .insert(pack_name.to_string(), Arc::clone(&pack));
        Ok(pack)
    }

    fn evict_pack_fd_cache(&self, _pack_name: &str) {
        #[cfg(unix)]
        self.pack_fd_cache.remove(_pack_name);
    }
}

#[cfg(target_os = "linux")]
fn is_linux_proc_fd_directory(path: &Path) -> bool {
    let mut components = path.components();
    components.next() == Some(std::path::Component::RootDir)
        && ["proc", "self", "fd"].into_iter().all(|expected| {
            components
                .next()
                .and_then(|component| component.as_os_str().to_str())
                == Some(expected)
        })
        && components
            .next()
            .and_then(|component| component.as_os_str().to_str())
            .is_some_and(|descriptor| {
                !descriptor.is_empty() && descriptor.bytes().all(|byte| byte.is_ascii_digit())
            })
        && components.next().is_none()
}

#[cfg(target_os = "linux")]
fn pinned_lmdb_data_len(path: &Path, identity: PinnedLmdbIdentity) -> Result<u64, StoreError> {
    if !is_linux_proc_fd_directory(path) {
        return Err(StoreError::Other(
            "pinned LMDB sizing requires an exact /proc/self/fd/N directory".into(),
        ));
    }
    let directory = File::open(path).map_err(StoreError::Io)?;
    if !directory.metadata().map_err(StoreError::Io)?.is_dir() {
        return Err(StoreError::Other(
            "pinned LMDB sizing root is not a directory".into(),
        ));
    }
    let name = CString::new("data.mdb").expect("LMDB file name has no NUL");
    let raw = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if raw < 0 {
        return Err(StoreError::Io(std::io::Error::last_os_error()));
    }
    let data = unsafe { File::from_raw_fd(raw) };
    let metadata = data.metadata().map_err(StoreError::Io)?;
    use std::os::unix::fs::MetadataExt;
    if !metadata.is_file()
        || metadata.dev() != identity.data.device
        || metadata.ino() != identity.data.inode
    {
        return Err(StoreError::Other(
            "pinned LMDB data.mdb identity changed before map sizing".into(),
        ));
    }
    Ok(metadata.len())
}

#[cfg(not(target_os = "linux"))]
fn pinned_lmdb_data_len(_path: &Path, _identity: PinnedLmdbIdentity) -> Result<u64, StoreError> {
    Err(StoreError::Other(
        "pinned LMDB sizing is supported only on Linux".into(),
    ))
}

#[cfg(unix)]
impl PinnedExternalRoot {
    #[cfg(target_os = "linux")]
    fn open(path: &Path) -> Result<Self, StoreError> {
        let directory = File::open(path).map_err(StoreError::Io)?;
        if !directory.metadata().map_err(StoreError::Io)?.is_dir() {
            return Err(StoreError::Other(
                "pinned external blob root is not a directory".into(),
            ));
        }
        Ok(Self { directory })
    }

    fn c_name(name: &OsStr) -> Result<CString, StoreError> {
        CString::new(name.as_bytes())
            .map_err(|_| StoreError::Other("external blob path component contains NUL".into()))
    }

    fn components(relative: &Path) -> Result<Vec<&OsStr>, StoreError> {
        if relative.is_absolute() {
            return Err(StoreError::Other(
                "external blob path must be relative to its pinned root".into(),
            ));
        }
        let mut names = Vec::new();
        for component in relative.components() {
            match component {
                std::path::Component::Normal(name) => names.push(name),
                _ => {
                    return Err(StoreError::Other(
                        "external blob path contains an unsafe component".into(),
                    ))
                }
            }
        }
        if names.is_empty() {
            return Err(StoreError::Other("external blob path is empty".into()));
        }
        Ok(names)
    }

    fn open_parent(
        &self,
        relative: &Path,
        create: bool,
        durable: bool,
        guard: Option<&PhysicalSpaceGuard>,
    ) -> Result<(File, CString), StoreError> {
        let components = Self::components(relative)?;
        let (leaf, directories) = components
            .split_last()
            .expect("non-empty external path checked above");
        let mut current = self.directory.try_clone().map_err(StoreError::Io)?;
        for component in directories {
            let name = Self::c_name(component)?;
            let open = || unsafe {
                libc::openat(
                    current.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            let mut raw = open();
            if raw < 0
                && create
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound
            {
                if let Some(guard) = guard {
                    guard.admit_file(&current, 0, 1)?;
                }
                let status = unsafe { libc::mkdirat(current.as_raw_fd(), name.as_ptr(), 0o700) };
                if status != 0
                    && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(StoreError::Io(std::io::Error::last_os_error()));
                }
                if durable {
                    current.sync_all().map_err(StoreError::Io)?;
                }
                raw = open();
            }
            if raw < 0 {
                return Err(StoreError::Io(std::io::Error::last_os_error()));
            }
            let next = unsafe { File::from_raw_fd(raw) };
            if !next.metadata().map_err(StoreError::Io)?.is_dir() {
                return Err(StoreError::Other(
                    "external blob path traverses a non-directory".into(),
                ));
            }
            if durable {
                current.sync_all().map_err(StoreError::Io)?;
            }
            current = next;
        }
        Ok((current, Self::c_name(leaf)?))
    }

    fn open_regular(&self, relative: &Path) -> Result<File, StoreError> {
        let (parent, leaf) = self.open_parent(relative, false, false, None)?;
        let raw = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                leaf.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        if raw < 0 {
            return Err(StoreError::Io(std::io::Error::last_os_error()));
        }
        let file = unsafe { File::from_raw_fd(raw) };
        if !file.metadata().map_err(StoreError::Io)?.is_file() {
            return Err(StoreError::Other(
                "external blob entry is not a regular file".into(),
            ));
        }
        Ok(file)
    }

    fn open_regular_optional(parent: &File, leaf: &CString) -> Result<Option<File>, StoreError> {
        let raw = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                leaf.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        if raw < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(StoreError::Io(error));
        }
        let file = unsafe { File::from_raw_fd(raw) };
        if !file.metadata().map_err(StoreError::Io)?.is_file() {
            return Err(StoreError::Other(
                "external blob entry is not a regular file".into(),
            ));
        }
        Ok(Some(file))
    }

    fn verify_existing_blob(
        parent: &File,
        leaf: &CString,
        expected_hash: &Hash,
        expected_len: usize,
        sync: bool,
    ) -> Result<bool, StoreError> {
        let Some(mut file) = Self::open_regular_optional(parent, leaf)? else {
            return Ok(false);
        };
        if file.metadata().map_err(StoreError::Io)?.len() != expected_len as u64 {
            return Err(StoreError::Other(
                "existing pinned external blob has the wrong length".into(),
            ));
        }
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1024 * 1024];
        let read_limit = u64::try_from(expected_len)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let mut limited = Read::by_ref(&mut file).take(read_limit);
        let mut total = 0usize;
        loop {
            let read = limited.read(&mut buffer).map_err(StoreError::Io)?;
            if read == 0 {
                break;
            }
            total = total.saturating_add(read);
            hasher.update(&buffer[..read]);
        }
        if total != expected_len
            || file.metadata().map_err(StoreError::Io)?.len() != expected_len as u64
            || hasher.finalize().as_slice() != expected_hash
        {
            return Err(StoreError::Other(
                "existing pinned external blob has the wrong hash".into(),
            ));
        }
        if sync {
            file.sync_all().map_err(StoreError::Io)?;
            parent.sync_all().map_err(StoreError::Io)?;
        }
        Ok(true)
    }

    #[cfg(test)]
    fn write_blob(
        &self,
        relative: &Path,
        data: &[u8],
        expected_hash: &Hash,
        sync: bool,
    ) -> Result<(), StoreError> {
        self.write_blob_guarded(relative, data, expected_hash, sync, None)
    }

    fn write_blob_guarded(
        &self,
        relative: &Path,
        data: &[u8],
        expected_hash: &Hash,
        sync: bool,
        guard: Option<&PhysicalSpaceGuard>,
    ) -> Result<(), StoreError> {
        let (parent, leaf) = self.open_parent(relative, true, sync, guard)?;
        if Self::verify_existing_blob(&parent, &leaf, expected_hash, data.len(), sync)? {
            return Ok(());
        }
        if let Some(guard) = guard {
            guard.admit_file(&parent, 0, 1)?;
        }
        let mut file = Self::create_unnamed_file(&parent)?;
        if let Some(guard) = guard {
            guard.write_all(&mut file, data)?;
        } else {
            file.write_all(data).map_err(StoreError::Io)?;
        }
        if sync {
            file.sync_all().map_err(StoreError::Io)?;
        }
        if let Some(guard) = guard {
            guard.admit_file(&parent, 0, 1)?;
        }
        let linked = match Self::link_open_file(&file, &parent, &leaf) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(StoreError::Io(error)),
        };
        let _ = linked;
        Self::verify_existing_blob(&parent, &leaf, expected_hash, data.len(), sync)?;
        if sync {
            parent.sync_all().map_err(StoreError::Io)?;
        }
        Ok(())
    }

    fn create_file<T>(
        &self,
        relative: &Path,
        sync: bool,
        guard: Option<&PhysicalSpaceGuard>,
        write: impl FnOnce(&mut File) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let (parent, leaf) = self.open_parent(relative, true, sync, guard)?;
        if Self::open_regular_optional(&parent, &leaf)?.is_some() {
            return Err(StoreError::Other(
                "generated external pack already exists".into(),
            ));
        }
        if let Some(guard) = guard {
            guard.admit_file(&parent, 0, 1)?;
        }
        let mut file = Self::create_unnamed_file(&parent)?;
        let value = write(&mut file)?;
        if sync {
            file.sync_all().map_err(StoreError::Io)?;
        }
        if let Some(guard) = guard {
            guard.admit_file(&parent, 0, 1)?;
        }
        Self::link_open_file(&file, &parent, &leaf).map_err(StoreError::Io)?;
        if sync {
            parent.sync_all().map_err(StoreError::Io)?;
        }
        Ok(value)
    }

    fn remove_file(&self, relative: &Path, sync: bool) -> Result<(), StoreError> {
        let _ = self.remove_file_if_exists(relative, sync)?;
        Ok(())
    }

    fn remove_file_if_exists(&self, relative: &Path, sync: bool) -> Result<bool, StoreError> {
        let (parent, leaf) = match self.open_parent(relative, false, false, None) {
            Ok(opened) => opened,
            Err(StoreError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        if unsafe { libc::unlinkat(parent.as_raw_fd(), leaf.as_ptr(), 0) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(false);
            }
            return Err(StoreError::Io(error));
        }
        if sync {
            parent.sync_all().map_err(StoreError::Io)?;
        }
        Ok(true)
    }

    fn link_open_file(file: &File, parent: &File, leaf: &CString) -> Result<(), std::io::Error> {
        let proc_fd = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .expect("generated procfd path has no NUL");
        let status = unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                proc_fd.as_ptr(),
                parent.as_raw_fd(),
                leaf.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        };
        if status != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let linked = Self::open_regular_optional(parent, leaf)
            .map_err(|error| std::io::Error::other(error.to_string()))?
            .ok_or_else(|| std::io::Error::other("linked external file disappeared"))?;
        let source = file.metadata()?;
        let target = linked.metadata()?;
        use std::os::unix::fs::MetadataExt;
        if source.dev() != target.dev() || source.ino() != target.ino() {
            return Err(std::io::Error::other(
                "linked external file identity differs from open writer",
            ));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn create_unnamed_file(parent: &File) -> Result<File, StoreError> {
        let dot = CString::new(".").expect("dot has no NUL");
        let raw = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                dot.as_ptr(),
                libc::O_RDWR | libc::O_TMPFILE | libc::O_CLOEXEC,
                0o600,
            )
        };
        if raw < 0 {
            return Err(StoreError::Io(std::io::Error::last_os_error()));
        }
        Ok(unsafe { File::from_raw_fd(raw) })
    }

    #[cfg(not(target_os = "linux"))]
    fn create_unnamed_file(_parent: &File) -> Result<File, StoreError> {
        Err(StoreError::Other(
            "pinned external publication is supported only on Linux".into(),
        ))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ExternalPackRef {
    pub(crate) name: String,
    pub(crate) offset: u64,
    pub(crate) len: u64,
}

#[derive(Debug)]
enum ExternalBlobDeletion {
    LooseFile(PathBuf),
    PackName(String),
}

#[derive(Debug)]
enum SourceBlobRead {
    ExternalBlob {
        file: ExternalSourceFile,
        expected_size: u64,
    },
    ExternalPack {
        file: ExternalSourceFile,
        offset: u64,
        len: u64,
        expected_size: u64,
    },
}

impl SourceBlobRead {
    fn physical_path(&self) -> &Path {
        match self {
            Self::ExternalBlob { file, .. } | Self::ExternalPack { file, .. } => &file.path,
        }
    }

    fn physical_offset(&self) -> u64 {
        match self {
            Self::ExternalBlob { .. } => 0,
            Self::ExternalPack { offset, .. } => *offset,
        }
    }
}

#[derive(Debug, Clone)]
struct ExternalSourceFile {
    path: PathBuf,
    #[cfg(unix)]
    relative: PathBuf,
    #[cfg(unix)]
    pinned_root: Option<Arc<PinnedExternalRoot>>,
}

impl ExternalSourceFile {
    fn new(config: &ExternalBlobConfig, relative: PathBuf) -> Self {
        Self {
            path: config.base_path.join(&relative),
            #[cfg(unix)]
            relative,
            #[cfg(unix)]
            pinned_root: config.pinned_root.clone(),
        }
    }

    fn open(&self) -> Result<File, StoreError> {
        #[cfg(unix)]
        if let Some(root) = &self.pinned_root {
            return root.open_regular(&self.relative);
        }
        File::open(&self.path).map_err(StoreError::Io)
    }
}

#[derive(Debug)]
struct SourceBlobReadPlan {
    index: usize,
    hash: Hash,
    read: SourceBlobRead,
}

/// LMDB-backed blob store implementing hashtree's Store trait.
pub struct LmdbBlobStore {
    env: ManagedEnv,
    /// Maps SHA256 hash (32 bytes) → blob data
    blobs: Database<Bytes, Bytes>,
    /// Maps SHA256 hash (32 bytes) → [order: u64][size: u64]
    metadata: Database<Bytes, Bytes>,
    /// Maps [order: u64][hash: 32 bytes] → ()
    eviction_order: Database<Bytes, Unit>,
    /// Maps SHA256 hash (32 bytes) → pin count (u32)
    pins: Database<Bytes, Bytes>,
    /// Small aggregate counters used by quota checks and stats.
    stats: Database<Bytes, Bytes>,
    max_bytes: AtomicU64,
    next_order: AtomicU64,
    external_blobs: Option<ExternalBlobConfig>,
    physical_space: Option<PhysicalSpaceGuard>,
}

/// Read-only view of an existing LMDB blob store for online migration and verification.
///
/// It adopts the map size published in the LMDB environment instead of requesting
/// a resize, and intentionally exposes no mutation methods.
pub struct LmdbBlobReader {
    store: LmdbBlobStore,
    external_read_concurrency: usize,
}

/// Exhaustive key-set proof for a terminal LMDB migration source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LmdbSourceKeysetAudit {
    pub blob_entries: u64,
    pub metadata_entries: u64,
    pub blob_only_entries: u64,
    pub legacy_blob_only: bool,
    pub inline_entries: u64,
    pub loose_external_entries: u64,
    pub packed_external_entries: u64,
    pub sha256: Hash,
    pub catalog_location_sha256: Hash,
}

/// Exhaustive proof of the ordered raw blob keys in a frozen migration source.
///
/// This deliberately excludes blob values, metadata, and storage locations.
/// Once the same content-addressed keys have exact `Stored` Pool catalog rows
/// and the Pool bodies are independently SHA-256 audited, touching legacy
/// source values adds I/O but no preservation evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LmdbSourceKeyAudit {
    pub blob_entries: u64,
    pub sha256: Hash,
}

/// Streaming builder for [`LmdbSourceKeyAudit`].
pub struct LmdbSourceKeyAuditBuilder {
    hasher: Sha256,
    blob_entries: u64,
    previous: Option<Hash>,
}

impl LmdbSourceKeyAuditBuilder {
    pub fn new() -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"hashtree-lmdb-terminal-source-keys/v1\0");
        Self {
            hasher,
            blob_entries: 0,
            previous: None,
        }
    }

    pub fn append_sorted(&mut self, hashes: &[Hash]) -> Result<(), StoreError> {
        if hashes.windows(2).any(|pair| pair[0] >= pair[1])
            || self
                .previous
                .zip(hashes.first().copied())
                .is_some_and(|(previous, first)| previous >= first)
        {
            return Err(StoreError::Other(
                "terminal source keys must be globally unique and strictly sorted".into(),
            ));
        }
        for hash in hashes {
            self.hasher.update(hash);
        }
        self.blob_entries = self
            .blob_entries
            .checked_add(hashes.len() as u64)
            .ok_or_else(|| StoreError::Other("terminal source key count overflow".into()))?;
        self.previous = hashes.last().copied().or(self.previous);
        Ok(())
    }

    pub fn blob_entries(&self) -> u64 {
        self.blob_entries
    }

    pub fn finish(mut self) -> LmdbSourceKeyAudit {
        self.hasher.update(self.blob_entries.to_be_bytes());
        LmdbSourceKeyAudit {
            blob_entries: self.blob_entries,
            sha256: self.hasher.finalize().into(),
        }
    }
}

impl Default for LmdbSourceKeyAuditBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Stable LMDB generation fields used to bind a source-terminal receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LmdbEnvironmentGeneration {
    pub map_size: u64,
    pub last_page_number: u64,
    pub last_txn_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LmdbTerminalMemberKeysetAudit {
    pub blob_entries: u64,
    pub metadata_entries: u64,
    pub total_bytes: u64,
    pub pinned_count: u64,
    pub pinned_bytes: u64,
    pub ownership_sha256: Hash,
    pub sha256: Hash,
}

impl LmdbBlobReader {
    pub fn open<P: AsRef<Path>>(
        path: P,
        external_blobs: Option<ExternalBlobOptions>,
    ) -> Result<Self, StoreError> {
        Self::open_with_external_read_concurrency(path, external_blobs, 1)
    }

    /// Open a read-only source with bounded concurrency for distinct unpacked
    /// external blob files.
    ///
    /// External pack ranges remain physically ordered and are read
    /// sequentially through one open pack at a time.
    pub fn open_with_external_read_concurrency<P: AsRef<Path>>(
        path: P,
        external_blobs: Option<ExternalBlobOptions>,
        external_read_concurrency: usize,
    ) -> Result<Self, StoreError> {
        Self::open_with_external_read_concurrency_inner(
            path.as_ref(),
            external_blobs,
            external_read_concurrency,
            None,
            false,
        )
    }

    /// Open an unpinned source for an exhaustive, key-ordered scan with
    /// kernel read-ahead enabled.
    pub fn open_sequential_with_external_read_concurrency<P: AsRef<Path>>(
        path: P,
        external_blobs: Option<ExternalBlobOptions>,
        external_read_concurrency: usize,
    ) -> Result<Self, StoreError> {
        Self::open_with_external_read_concurrency_inner(
            path.as_ref(),
            external_blobs,
            external_read_concurrency,
            None,
            true,
        )
    }

    /// Open a migration source through a retained directory descriptor and
    /// require the actual LMDB data/lock descriptors to match identities
    /// captured before the launch acknowledgement.
    pub fn open_with_external_read_concurrency_and_pinned_identity<P: AsRef<Path>>(
        path: P,
        external_blobs: Option<ExternalBlobOptions>,
        external_read_concurrency: usize,
        identity: PinnedLmdbIdentity,
    ) -> Result<Self, StoreError> {
        Self::open_with_external_read_concurrency_inner(
            path.as_ref(),
            external_blobs,
            external_read_concurrency,
            Some(identity),
            false,
        )
    }

    /// Open a pinned migration source for an exhaustive, key-ordered scan.
    ///
    /// Unlike the ordinary sparse reader, this leaves kernel read-ahead
    /// enabled. Large inline LMDB values otherwise degrade into one blocking
    /// major page fault per page during a complete migration or audit.
    pub fn open_sequential_with_external_read_concurrency_and_pinned_identity<P: AsRef<Path>>(
        path: P,
        external_blobs: Option<ExternalBlobOptions>,
        external_read_concurrency: usize,
        identity: PinnedLmdbIdentity,
    ) -> Result<Self, StoreError> {
        Self::open_with_external_read_concurrency_inner(
            path.as_ref(),
            external_blobs,
            external_read_concurrency,
            Some(identity),
            true,
        )
    }

    fn open_with_external_read_concurrency_inner(
        path: &Path,
        external_blobs: Option<ExternalBlobOptions>,
        external_read_concurrency: usize,
        pinned_identity: Option<PinnedLmdbIdentity>,
        sequential_scan: bool,
    ) -> Result<Self, StoreError> {
        if external_read_concurrency == 0 {
            return Err(StoreError::Other(
                "external read concurrency must be non-zero".into(),
            ));
        }
        let mut options = ManagedEnv::read_only_options(path).map_err(map_heed_error)?;
        options
            .max_dbs(DATABASE_COUNT)
            .max_readers(DEFAULT_MAX_READERS);
        let mut flags = env_flags_from_env();
        if sequential_scan {
            flags.remove(EnvFlags::NO_READ_AHEAD);
        } else {
            // Ordinary verification performs sparse hash lookups across a
            // potentially very large source. Disable kernel read-ahead so
            // unrelated LMDB pages do not inflate reclaimable file cache.
            flags |= EnvFlags::NO_READ_AHEAD;
        }
        unsafe {
            options.flags(flags);
        }
        let env = unsafe {
            match pinned_identity {
                Some(identity) => ManagedEnv::open_pinned(&options, path, identity),
                None => ManagedEnv::open(&options, path),
            }
        }
        .map_err(map_heed_error)?;
        let rtxn = env.read_txn().map_err(map_heed_error)?;
        let open_bytes = |name| -> Result<Database<Bytes, Bytes>, StoreError> {
            env.open_database(&rtxn, Some(name))
                .map_err(map_heed_error)?
                .ok_or_else(|| StoreError::Other(format!("missing LMDB database {name}")))
        };
        let open_unit = |name| -> Result<Database<Bytes, Unit>, StoreError> {
            env.open_database(&rtxn, Some(name))
                .map_err(map_heed_error)?
                .ok_or_else(|| StoreError::Other(format!("missing LMDB database {name}")))
        };
        let blobs = open_bytes("blobs")?;
        let metadata = open_bytes("metadata")?;
        let eviction_order = open_unit("eviction_order")?;
        let pins = open_bytes("pins")?;
        let stats = open_bytes("stats")?;
        rtxn.commit().map_err(map_heed_error)?;
        let external_blobs = external_blobs
            .map(ExternalBlobConfig::from)
            .map(ExternalBlobConfig::prepare_runtime)
            .transpose()?;
        Ok(Self {
            store: LmdbBlobStore {
                env,
                blobs,
                metadata,
                eviction_order,
                pins,
                stats,
                max_bytes: AtomicU64::new(0),
                next_order: AtomicU64::new(0),
                external_blobs,
                physical_space: None,
            },
            external_read_concurrency,
        })
    }

    pub fn get_sync(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.store.get_sync(hash)
    }

    pub fn get_many_sync(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.store.get_many_sync(hashes)
    }

    pub fn blob_size_sync(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        self.store.blob_size_sync(hash)
    }

    pub fn verify_blobs_sync(&self, hashes: &[Hash]) -> Result<Vec<VerifiedBlob>, StoreError> {
        self.store.verify_blobs_sync(hashes)
    }

    pub fn audit_external_packs(&self) -> Result<ExternalPackAudit, StoreError> {
        self.store.audit_external_packs()
    }

    pub fn scan_hashes_after(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<Hash>, StoreError> {
        self.store.scan_hashes_after(after, limit)
    }

    /// Scan raw blob keys from `start` inclusively without requesting LMDB
    /// values.
    pub fn scan_hashes_from(&self, start: Hash, limit: usize) -> Result<Vec<Hash>, StoreError> {
        self.store.scan_hashes_from(start, limit)
    }

    /// Resolve exact logical sizes without loading blob payloads.
    ///
    /// Legacy loose external rows have no metadata size, so this stats the
    /// content-addressed external file; pack rows use their encoded interval.
    pub fn sizes_for_sorted_hashes(&self, hashes: &[Hash]) -> Result<Vec<u64>, StoreError> {
        let rtxn = self.store.env.read_txn().map_err(map_heed_error)?;
        hashes
            .iter()
            .map(|hash| {
                self.store
                    .blob_size_in_txn(&rtxn, hash)?
                    .ok_or_else(|| StoreError::Other(format!("source lost blob {hash:?}")))
            })
            .collect()
    }

    pub fn environment_generation(&self) -> LmdbEnvironmentGeneration {
        let info = self.store.env.info();
        LmdbEnvironmentGeneration {
            map_size: info.map_size as u64,
            last_page_number: info.last_page_number as u64,
            last_txn_id: info.last_txn_id as u64,
        }
    }

    /// Read a present set of hashes with one LMDB transaction and physically
    /// coalesced external-file reads, stopping before `byte_limit` after at
    /// least one result.
    ///
    /// Callers must supply only hashes that are present in this reader. The
    /// returned prefix length tells the caller where to resume.
    pub fn read_hashes_bounded(
        &self,
        hashes: &[Hash],
        byte_limit: u64,
    ) -> Result<Vec<(Hash, Vec<u8>)>, StoreError> {
        if hashes.is_empty() || byte_limit == 0 {
            return Ok(Vec::new());
        }

        // Resolve every LMDB value in one read transaction. The old migration
        // path opened one transaction per hash, amplifying cursor and mmap
        // overhead on multi-terabyte sources.
        let rtxn = self.store.env.read_txn().map_err(map_heed_error)?;
        let mut values = Vec::with_capacity(hashes.len());
        let mut reads = Vec::new();
        let mut selected_bytes = 0u64;

        for hash in hashes {
            let expected_size = self.store.blob_size_in_txn(&rtxn, hash)?.ok_or_else(|| {
                StoreError::Other(format!("source lost blob {hash:?} during scan"))
            })?;
            if !values.is_empty() && selected_bytes.saturating_add(expected_size) > byte_limit {
                break;
            }
            let value = self
                .store
                .blobs
                .get(&rtxn, hash)
                .map_err(map_heed_error)?
                .ok_or_else(|| {
                    StoreError::Other(format!("source lost blob {hash:?} during scan"))
                })?;
            let index = values.len();
            if self.store.is_external_blob_ref(hash, value) {
                let config = self.store.external_blobs.as_ref().ok_or_else(|| {
                    StoreError::Other(
                        "external LMDB blob marker found but external blobs are disabled".into(),
                    )
                })?;
                values.push((*hash, None));
                reads.push(SourceBlobReadPlan {
                    index,
                    hash: *hash,
                    read: SourceBlobRead::ExternalBlob {
                        file: ExternalSourceFile::new(
                            config,
                            ExternalBlobConfig::relative_blob_path(hash),
                        ),
                        expected_size,
                    },
                });
            } else if let Some(pack_ref) = LmdbBlobStore::decode_external_pack_ref(value)? {
                let config = self.store.external_blobs.as_ref().ok_or_else(|| {
                    StoreError::Other(
                        "external LMDB pack marker found but external blobs are disabled".into(),
                    )
                })?;
                values.push((*hash, None));
                reads.push(SourceBlobReadPlan {
                    index,
                    hash: *hash,
                    read: SourceBlobRead::ExternalPack {
                        file: ExternalSourceFile::new(
                            config,
                            ExternalBlobConfig::relative_pack_path(&pack_ref.name),
                        ),
                        offset: pack_ref.offset,
                        len: pack_ref.len,
                        expected_size,
                    },
                });
            } else {
                let data = value.to_vec();
                if data.len() as u64 != expected_size {
                    return Err(StoreError::Other(format!(
                        "source size changed for {hash:?}: metadata says {expected_size}, value has {}",
                        data.len()
                    )));
                }
                values.push((*hash, Some(data)));
            }
            selected_bytes = selected_bytes.saturating_add(expected_size);
        }
        drop(rtxn);

        let (mut external_reads, mut pack_reads): (Vec<_>, Vec<_>) = reads
            .into_iter()
            .partition(|plan| matches!(plan.read, SourceBlobRead::ExternalBlob { .. }));

        // Distinct legacy files can otherwise turn a migration into one
        // blocking disk seek per hash. Keep only a bounded number in flight so
        // RAID/device scheduling can reorder them without opening the whole
        // page at once.
        external_reads.sort_unstable_by(|left, right| {
            left.read
                .physical_path()
                .cmp(right.read.physical_path())
                .then_with(|| left.index.cmp(&right.index))
        });
        for (index, data) in
            read_external_blob_files(&external_reads, self.external_read_concurrency)?
        {
            values[index].1 = Some(data);
        }

        // Hash order is the durable cursor order, but external pack layout is
        // physical. Read pack payloads by path and offset through one open pack,
        // then restore the original hash order before verification/insertion.
        pack_reads.sort_unstable_by(|left, right| {
            left.read
                .physical_path()
                .cmp(right.read.physical_path())
                .then_with(|| {
                    left.read
                        .physical_offset()
                        .cmp(&right.read.physical_offset())
                })
                .then_with(|| left.index.cmp(&right.index))
        });
        let mut open_pack: Option<(PathBuf, File)> = None;
        for plan in pack_reads {
            let data = match plan.read {
                SourceBlobRead::ExternalPack {
                    file,
                    offset,
                    len,
                    expected_size,
                } => {
                    if len != expected_size {
                        return Err(StoreError::Other(format!(
                            "source size changed for {:?}: metadata says {expected_size}, pack marker says {len}",
                            plan.hash
                        )));
                    }
                    let must_open = open_pack
                        .as_ref()
                        .is_none_or(|(open_path, _)| open_path != &file.path);
                    if must_open {
                        open_pack = Some((file.path.clone(), file.open()?));
                    }
                    let (_, file) = open_pack.as_mut().expect("pack was opened");
                    file.seek(SeekFrom::Start(offset))?;
                    let read_len = usize::try_from(len).map_err(|_| {
                        StoreError::Other("external pack blob is too large to read".to_string())
                    })?;
                    let mut data = vec![0; read_len];
                    file.read_exact(&mut data)?;
                    data
                }
                SourceBlobRead::ExternalBlob { .. } => {
                    return Err(StoreError::Other(
                        "external blob read entered the pack read lane".to_string(),
                    ));
                }
            };
            values[plan.index].1 = Some(data);
        }

        values
            .into_iter()
            .map(|(hash, data)| {
                data.map(|data| (hash, data)).ok_or_else(|| {
                    StoreError::Other(format!("source read plan omitted blob {hash:?}"))
                })
            })
            .collect()
    }

    /// Mark candidate hashes present in caller order, deduplicating and sorting
    /// before executing bounded/parallel LMDB lookups.
    pub fn existing_hashes_sync(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        self.store.existing_hashes_sync(hashes)
    }

    /// Mark candidate hashes present using one read transaction.
    pub fn existing_hashes_in_sorted_candidates(
        &self,
        sorted_hashes: &[Hash],
    ) -> Result<Vec<bool>, StoreError> {
        self.store
            .existing_hashes_in_sorted_candidates(sorted_hashes)
    }

    /// Mark exact raw `blobs` keys present without consulting metadata or
    /// requesting LMDB values.
    pub fn existing_blob_keys_in_sorted_candidates(
        &self,
        sorted_hashes: &[Hash],
    ) -> Result<Vec<bool>, StoreError> {
        self.store
            .existing_blob_keys_in_sorted_candidates(sorted_hashes)
    }

    /// Prove exact raw `blobs` keys with one bounded forward cursor scan.
    pub fn blob_keys_match_bounded_raw_range(
        &self,
        sorted_hashes: &[Hash],
        inclusive_end: Hash,
        max_scanned_keys: usize,
    ) -> Result<bool, StoreError> {
        self.store
            .blob_keys_match_bounded_raw_range(sorted_hashes, inclusive_end, max_scanned_keys)
    }

    /// Read the aggregate counters without opening the environment writable.
    pub fn stats(&self) -> Result<LmdbStats, StoreError> {
        self.store.stats()
    }

    /// Read exact LMDB entry counts from the blob and metadata database roots.
    pub fn database_entry_counts(&self) -> Result<(u64, u64), StoreError> {
        let rtxn = self.store.env.read_txn().map_err(map_heed_error)?;
        let blob_entries = self.store.blobs.len(&rtxn).map_err(map_heed_error)?;
        let metadata_entries = self.store.metadata.len(&rtxn).map_err(map_heed_error)?;
        Ok((blob_entries, metadata_entries))
    }

    /// Prove the exact terminal physical indexes and aggregate state of one
    /// Pool member.
    ///
    /// Pool members are never accepted as legacy blob-only stores. Metadata
    /// sizes must match exact inline/loose/packed body lengths, every metadata
    /// row must have its exact eviction key, every nonzero pin must reference
    /// metadata, and the recomputed totals must equal persisted counters. The
    /// digest binds all of that state, not only entry counts.
    pub(crate) fn validate_terminal_member_keyset(
        &self,
    ) -> Result<LmdbTerminalMemberKeysetAudit, StoreError> {
        self.store.validate_exact_member_state()
    }

    /// Prove the complete raw source catalog and every encoded storage
    /// location used by the final migration scan.
    ///
    /// `blobs` is the membership authority. Missing metadata is valid for
    /// legacy rows, including in a partially upgraded database; metadata with
    /// no corresponding blob row is invalid. The keyset digest binds every raw
    /// catalog key, while the location digest binds whether each value is
    /// inline, a loose external marker, or an exact external pack marker.
    /// Callers must keep every source writer fenced throughout this scan.
    pub fn validate_terminal_migration_keyset(&self) -> Result<LmdbSourceKeysetAudit, StoreError> {
        let rtxn = self.store.env.read_txn().map_err(map_heed_error)?;
        let blob_entries = self.store.blobs.len(&rtxn).map_err(map_heed_error)?;
        let metadata_entries = self.store.metadata.len(&rtxn).map_err(map_heed_error)?;
        let legacy_blob_only = metadata_entries == 0;
        let mut keyset_digest = Sha256::new();
        keyset_digest.update(b"hashtree-lmdb-terminal-source-keyset/v2\0");
        keyset_digest.update(blob_entries.to_be_bytes());
        keyset_digest.update(metadata_entries.to_be_bytes());
        let mut location_digest = Sha256::new();
        location_digest.update(b"hashtree-lmdb-terminal-source-locations/v1\0");
        location_digest.update(blob_entries.to_be_bytes());
        location_digest.update(metadata_entries.to_be_bytes());
        let mut blob_only_entries = 0u64;
        let mut inline_entries = 0u64;
        let mut loose_external_entries = 0u64;
        let mut packed_external_entries = 0u64;

        let blobs = self.store.blobs.iter(&rtxn).map_err(map_heed_error)?;
        let mut metadata = self.store.metadata.iter(&rtxn).map_err(map_heed_error)?;
        let mut next_metadata = metadata.next().transpose().map_err(map_heed_error)?;
        for item in blobs {
            let (blob_key, blob_value) = item.map_err(map_heed_error)?;
            let blob_hash: Hash = blob_key.try_into().map_err(|_| {
                StoreError::Other("terminal source has an invalid blob hash key".into())
            })?;
            while next_metadata
                .as_ref()
                .is_some_and(|(metadata_key, _)| *metadata_key < blob_key)
            {
                let metadata_key = next_metadata
                    .as_ref()
                    .expect("checked present metadata key")
                    .0;
                let metadata_hash: Hash = metadata_key.try_into().map_err(|_| {
                    StoreError::Other("terminal source has an invalid metadata hash key".into())
                })?;
                return Err(StoreError::Other(format!(
                    "terminal source metadata {} has no raw blob row",
                    to_hex(&metadata_hash)
                )));
            }
            if next_metadata
                .as_ref()
                .is_some_and(|(metadata_key, _)| *metadata_key == blob_key)
            {
                next_metadata = metadata.next().transpose().map_err(map_heed_error)?;
            } else {
                blob_only_entries = blob_only_entries
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Other("source blob-only count overflow".into()))?;
            }

            keyset_digest.update(blob_hash);
            location_digest.update(blob_hash);
            if self.store.is_external_blob_ref(&blob_hash, blob_value) {
                loose_external_entries =
                    loose_external_entries.checked_add(1).ok_or_else(|| {
                        StoreError::Other("source loose-external count overflow".into())
                    })?;
                location_digest.update(b"L");
                location_digest.update((blob_value.len() as u64).to_be_bytes());
                location_digest.update(blob_value);
            } else if LmdbBlobStore::decode_external_pack_ref(blob_value)?.is_some() {
                packed_external_entries =
                    packed_external_entries.checked_add(1).ok_or_else(|| {
                        StoreError::Other("source packed-external count overflow".into())
                    })?;
                location_digest.update(b"P");
                location_digest.update((blob_value.len() as u64).to_be_bytes());
                location_digest.update(blob_value);
            } else {
                inline_entries = inline_entries
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Other("source inline count overflow".into()))?;
                location_digest.update(b"I");
                location_digest.update((blob_value.len() as u64).to_be_bytes());
            }
        }
        if let Some((metadata_key, _)) = next_metadata.as_ref() {
            let metadata_hash: Hash = (*metadata_key).try_into().map_err(|_| {
                StoreError::Other("terminal source has an invalid metadata hash key".into())
            })?;
            return Err(StoreError::Other(format!(
                "terminal source metadata {} has no raw blob row",
                to_hex(&metadata_hash)
            )));
        }
        drop(metadata);
        rtxn.commit().map_err(map_heed_error)?;

        Ok(LmdbSourceKeysetAudit {
            blob_entries,
            metadata_entries,
            blob_only_entries,
            legacy_blob_only,
            inline_entries,
            loose_external_entries,
            packed_external_entries,
            sha256: keyset_digest.finalize().into(),
            catalog_location_sha256: location_digest.finalize().into(),
        })
    }

    pub fn map_size_bytes(&self) -> usize {
        self.store.map_size_bytes()
    }
}

fn read_external_blob_files(
    plans: &[SourceBlobReadPlan],
    concurrency: usize,
) -> Result<Vec<(usize, Vec<u8>)>, StoreError> {
    if plans.is_empty() {
        return Ok(Vec::new());
    }
    let worker_count = concurrency.min(plans.len());
    let next = AtomicUsize::new(0);
    let cancelled = AtomicBool::new(false);
    let (sender, receiver) = mpsc::channel();
    let mut results = (0..plans.len())
        .map(|_| None)
        .collect::<Vec<Option<Result<Vec<u8>, StoreError>>>>();

    thread::scope(|scope| -> Result<(), StoreError> {
        for _ in 0..worker_count {
            let sender = sender.clone();
            let next = &next;
            let cancelled = &cancelled;
            scope.spawn(move || loop {
                if cancelled.load(Ordering::Acquire) {
                    break;
                }
                let plan_index = next.fetch_add(1, Ordering::Relaxed);
                let Some(plan) = plans.get(plan_index) else {
                    break;
                };
                if cancelled.load(Ordering::Acquire) {
                    break;
                }
                let result = read_external_blob_file(plan);
                let failed = result.is_err();
                if failed {
                    cancelled.store(true, Ordering::Release);
                }
                if sender.send((plan_index, result)).is_err() {
                    break;
                }
                if failed {
                    break;
                }
            });
        }
        drop(sender);
        for (plan_index, result) in receiver {
            results[plan_index] = Some(result);
        }
        Ok(())
    })?;

    for result in &mut results {
        if result.as_ref().is_some_and(Result::is_err) {
            return Err(result
                .take()
                .expect("checked external source read result")
                .expect_err("checked external source read error"));
        }
    }
    results
        .into_iter()
        .enumerate()
        .map(|(plan_index, result)| {
            let data = result
                .ok_or_else(|| StoreError::Other("external source read omitted a file".into()))??;
            Ok((plans[plan_index].index, data))
        })
        .collect()
}

fn read_external_blob_file(plan: &SourceBlobReadPlan) -> Result<Vec<u8>, StoreError> {
    let SourceBlobRead::ExternalBlob {
        file,
        expected_size,
    } = &plan.read
    else {
        return Err(StoreError::Other(
            "pack range entered the external-file read lane".into(),
        ));
    };
    let mut file = file.open()?;
    let file_size = file.metadata()?.len();
    if file_size != *expected_size {
        return Err(StoreError::Other(format!(
            "source size changed for {:?}: metadata says {expected_size}, file has {}",
            plan.hash, file_size
        )));
    }
    let expected_len = usize::try_from(*expected_size)
        .map_err(|_| StoreError::Other("external source blob is too large to read".into()))?;
    let read_limit = expected_size
        .checked_add(1)
        .ok_or_else(|| StoreError::Other("external source blob is too large to read".into()))?;
    let mut data = Vec::with_capacity(expected_len.min(1024 * 1024));
    Read::by_ref(&mut file)
        .take(read_limit)
        .read_to_end(&mut data)
        .map_err(StoreError::Io)?;
    if data.len() != expected_len {
        return Err(StoreError::Other(format!(
            "source size changed for {:?}: metadata says {expected_size}, read {}",
            plan.hash,
            data.len()
        )));
    }
    Ok(data)
}

impl LmdbBlobStore {
    /// Open or create an LMDB blob store at the given path.
    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self, StoreError> {
        Self::with_map_size(path, DEFAULT_MAP_SIZE)
    }

    /// Open or create with a maximum logical storage size.
    pub fn with_max_bytes<P: AsRef<Path>>(path: P, max_bytes: u64) -> Result<Self, StoreError> {
        Self::with_max_bytes_and_external_blob_options(
            path,
            max_bytes,
            ExternalBlobOptions::from_env,
        )
    }

    /// Open or create with a maximum logical storage size and custom external-blob options.
    pub fn with_max_bytes_and_external_blob_options<P, F>(
        path: P,
        max_bytes: u64,
        external_blobs: F,
    ) -> Result<Self, StoreError>
    where
        P: AsRef<Path>,
        F: FnOnce(&Path) -> Option<ExternalBlobOptions>,
    {
        let path_ref = path.as_ref();
        let existing_map_size = std::fs::metadata(path_ref.join("data.mdb"))
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let existing_headroom = if existing_map_size == 0 {
            0
        } else {
            existing_map_size
                .saturating_div(10)
                .max(REOPEN_HEADROOM_BYTES)
        };
        let requested_map_size = usize::try_from(Self::align_map_size_bytes(
            existing_map_size
                .saturating_add(existing_headroom)
                .max(max_bytes),
        ))
        .unwrap_or(usize::MAX)
        .max(DEFAULT_MAP_SIZE);
        let external_blobs = external_blobs(path_ref);
        let store = Self::with_map_size_and_external_blob_options(
            path_ref,
            requested_map_size,
            external_blobs,
        )?;
        store.max_bytes.store(max_bytes, Ordering::Relaxed);
        let current = store.total_bytes()?;
        if max_bytes > 0 && current > max_bytes {
            let target = max_bytes.saturating_mul(9) / 10;
            store.evict_to_target(current, target)?;
        }
        Ok(store)
    }

    /// Open or create with the default map size and explicit external-blob options.
    pub fn with_external_blob_options<P: AsRef<Path>>(
        path: P,
        external_blobs: Option<ExternalBlobOptions>,
    ) -> Result<Self, StoreError> {
        Self::with_map_size_and_external_blob_options(path, DEFAULT_MAP_SIZE, external_blobs)
    }

    fn align_map_size_bytes(bytes: u64) -> u64 {
        if bytes == 0 {
            return 0;
        }
        let page_size = (page_size::get() as u64).max(4096);
        let remainder = bytes % page_size;
        if remainder == 0 {
            bytes
        } else {
            bytes.saturating_add(page_size - remainder)
        }
    }

    /// Open or create with custom map size.
    pub fn with_map_size<P: AsRef<Path>>(path: P, map_size: usize) -> Result<Self, StoreError> {
        Self::with_map_size_and_settings(
            path,
            map_size,
            env_flags_from_env(),
            ExternalBlobConfig::from_env,
        )
    }

    /// Open or create with custom map size and explicit external-blob options.
    pub fn with_map_size_and_external_blob_options<P: AsRef<Path>>(
        path: P,
        map_size: usize,
        external_blobs: Option<ExternalBlobOptions>,
    ) -> Result<Self, StoreError> {
        Self::with_map_size_and_settings(path, map_size, env_flags_from_env(), |_| {
            external_blobs.map(Into::into)
        })
    }

    /// Open or create with one exact, manifest-owned map size.
    ///
    /// Dynamic pools persist this value so every same-host process opens a member
    /// with identical LMDB options. Unlike the general constructor, reopening does
    /// not opportunistically add headroom; resizing is an explicit pool operation.
    pub fn with_exact_map_size_and_external_blob_options<P: AsRef<Path>>(
        path: P,
        map_size: usize,
        external_blobs: Option<ExternalBlobOptions>,
    ) -> Result<Self, StoreError> {
        Self::with_map_size_and_settings_mode(
            path,
            map_size,
            env_flags_from_env(),
            |_| external_blobs.map(Into::into),
            false,
            None,
            None,
        )
    }

    pub(crate) fn with_exact_map_size_external_options_and_pinned_identity<P: AsRef<Path>>(
        path: P,
        map_size: usize,
        external_blobs: Option<ExternalBlobOptions>,
        identity: PinnedLmdbIdentity,
    ) -> Result<Self, StoreError> {
        Self::with_map_size_and_settings_mode(
            path,
            map_size,
            env_flags_from_env(),
            |_| external_blobs.map(Into::into),
            false,
            Some(identity),
            None,
        )
    }

    /// Open an archive member with admission on its actual LMDB/external writes.
    pub fn with_physical_space_guard<P: AsRef<Path>>(
        path: P,
        map_size: usize,
        external: Option<ExternalBlobOptions>,
        pinned_identity: Option<PinnedLmdbIdentity>,
        guard: PhysicalSpaceGuard,
    ) -> Result<Self, StoreError> {
        Self::with_map_size_and_settings_mode(
            path,
            map_size,
            env_flags_from_env(),
            |_| external.map(Into::into),
            false,
            pinned_identity,
            Some(guard),
        )
    }

    fn with_map_size_and_settings<P, F>(
        path: P,
        map_size: usize,
        flags: EnvFlags,
        external_blobs: F,
    ) -> Result<Self, StoreError>
    where
        P: AsRef<Path>,
        F: FnOnce(&Path) -> Option<ExternalBlobConfig>,
    {
        Self::with_map_size_and_settings_mode(
            path,
            map_size,
            flags,
            external_blobs,
            true,
            None,
            None,
        )
    }

    fn with_map_size_and_settings_mode<P, F>(
        path: P,
        map_size: usize,
        flags: EnvFlags,
        external_blobs: F,
        add_reopen_headroom: bool,
        pinned_identity: Option<PinnedLmdbIdentity>,
        physical_space: Option<PhysicalSpaceGuard>,
    ) -> Result<Self, StoreError>
    where
        P: AsRef<Path>,
        F: FnOnce(&Path) -> Option<ExternalBlobConfig>,
    {
        let path_ref = path.as_ref();
        let controlled = pinned_identity.is_some();
        if !controlled {
            if let Some(guard) = &physical_space {
                guard.create_dir_all(path_ref)?;
            } else {
                std::fs::create_dir_all(path_ref).map_err(StoreError::Io)?;
            }
        }
        let existing_map_size = match pinned_identity {
            Some(identity) => pinned_lmdb_data_len(path_ref, identity)?,
            None => std::fs::metadata(path_ref.join("data.mdb"))
                .map(|metadata| metadata.len())
                .unwrap_or(0),
        };
        let existing_headroom = if controlled || existing_map_size == 0 || !add_reopen_headroom {
            0
        } else {
            existing_map_size
                .saturating_div(10)
                .max(REOPEN_HEADROOM_BYTES)
        };
        let requested_map_size = u64::try_from(map_size).unwrap_or(u64::MAX);
        let map_size = usize::try_from(Self::align_map_size_bytes(
            requested_map_size.max(existing_map_size.saturating_add(existing_headroom)),
        ))
        .unwrap_or(usize::MAX);

        let mut env_options = EnvOpenOptions::new();
        if let Some(guard) = &physical_space {
            guard.install(&mut env_options)?;
        }
        if !controlled {
            env_options.map_size(map_size);
        }
        env_options
            .max_dbs(DATABASE_COUNT)
            .max_readers(DEFAULT_MAX_READERS);
        unsafe {
            env_options.flags(flags);
        }
        let env = unsafe {
            match pinned_identity {
                Some(identity) => ManagedEnv::open_pinned(&env_options, path_ref, identity),
                None => ManagedEnv::open(&env_options, path_ref),
            }
            .map_err(map_heed_error)?
        };
        if controlled && env.info().map_size < map_size {
            return Err(StoreError::Other(format!(
                "controlled LMDB member map is {} bytes, below its manifest-owned {} bytes; pre-size it before exact migration",
                env.info().map_size,
                map_size
            )));
        }
        if !controlled {
            let _ = env.clear_stale_readers();
        }
        if !controlled && env.info().map_size < map_size {
            unsafe { env.resize(map_size) }.map_err(map_heed_error)?;
        }

        let (blobs, metadata, eviction_order, pins, stats, next_order) = if controlled {
            let rtxn = env.read_txn().map_err(map_heed_error)?;
            let open_bytes = |name| -> Result<Database<Bytes, Bytes>, StoreError> {
                env.open_database(&rtxn, Some(name))
                    .map_err(map_heed_error)?
                    .ok_or_else(|| {
                        StoreError::Other(format!(
                            "controlled LMDB member is missing required database {name}"
                        ))
                    })
            };
            let open_unit = |name| -> Result<Database<Bytes, Unit>, StoreError> {
                env.open_database(&rtxn, Some(name))
                    .map_err(map_heed_error)?
                    .ok_or_else(|| {
                        StoreError::Other(format!(
                            "controlled LMDB member is missing required database {name}"
                        ))
                    })
            };
            let blobs = open_bytes("blobs")?;
            let metadata = open_bytes("metadata")?;
            let eviction_order = open_unit("eviction_order")?;
            let pins = open_bytes("pins")?;
            let stats = open_bytes("stats")?;
            let next_order = Self::validate_controlled_member_state(
                &rtxn,
                blobs,
                metadata,
                eviction_order,
                pins,
                stats,
            )?;
            rtxn.commit().map_err(map_heed_error)?;
            (blobs, metadata, eviction_order, pins, stats, next_order)
        } else {
            let (blobs, metadata, eviction_order, pins, stats) = {
                let rtxn = env.read_txn().map_err(map_heed_error)?;
                let existing = (
                    env.open_database(&rtxn, Some("blobs"))
                        .map_err(map_heed_error)?,
                    env.open_database(&rtxn, Some("metadata"))
                        .map_err(map_heed_error)?,
                    env.open_database(&rtxn, Some("eviction_order"))
                        .map_err(map_heed_error)?,
                    env.open_database(&rtxn, Some("pins"))
                        .map_err(map_heed_error)?,
                    env.open_database(&rtxn, Some("stats"))
                        .map_err(map_heed_error)?,
                );
                rtxn.commit().map_err(map_heed_error)?;
                match existing {
                    (
                        Some(blobs),
                        Some(metadata),
                        Some(eviction_order),
                        Some(pins),
                        Some(stats),
                    ) => (blobs, metadata, eviction_order, pins, stats),
                    _ => {
                        let mut wtxn = env.write_txn().map_err(map_heed_error)?;
                        let blobs = env
                            .create_database(&mut wtxn, Some("blobs"))
                            .map_err(map_heed_error)?;
                        let metadata = env
                            .create_database(&mut wtxn, Some("metadata"))
                            .map_err(map_heed_error)?;
                        let eviction_order = env
                            .create_database(&mut wtxn, Some("eviction_order"))
                            .map_err(map_heed_error)?;
                        let pins = env
                            .create_database(&mut wtxn, Some("pins"))
                            .map_err(map_heed_error)?;
                        let stats = env
                            .create_database(&mut wtxn, Some("stats"))
                            .map_err(map_heed_error)?;
                        wtxn.commit().map_err(map_heed_error)?;
                        (blobs, metadata, eviction_order, pins, stats)
                    }
                }
            };
            let totals = Self::load_or_rebuild_totals(&env, metadata, pins, stats)?;
            let next_order = Self::load_or_initialize_next_order(&env, stats, totals.count > 0)?;
            (blobs, metadata, eviction_order, pins, stats, next_order)
        };

        let external_blobs = external_blobs(path_ref)
            .map(ExternalBlobConfig::prepare_runtime)
            .transpose()?;
        Ok(Self {
            env,
            blobs,
            metadata,
            eviction_order,
            pins,
            stats,
            max_bytes: AtomicU64::new(0),
            next_order: AtomicU64::new(next_order),
            external_blobs,
            physical_space,
        })
    }

    fn validate_controlled_member_state(
        txn: &heed::RoTxn<'_>,
        blobs: Database<Bytes, Bytes>,
        metadata: Database<Bytes, Bytes>,
        eviction_order: Database<Bytes, Unit>,
        pins: Database<Bytes, Bytes>,
        stats: Database<Bytes, Bytes>,
    ) -> Result<u64, StoreError> {
        let totals = Self::read_store_totals(stats, txn)?.ok_or_else(|| {
            StoreError::Other("controlled LMDB member is missing persisted aggregate totals".into())
        })?;
        let next_order = Self::read_next_order(stats, txn)?.ok_or_else(|| {
            StoreError::Other(
                "controlled LMDB member is missing persisted next-order authority".into(),
            )
        })?;
        let blob_entries = blobs.len(txn).map_err(map_heed_error)?;
        let metadata_entries = metadata.len(txn).map_err(map_heed_error)?;
        let eviction_entries = eviction_order.len(txn).map_err(map_heed_error)?;
        let pin_entries = pins.len(txn).map_err(map_heed_error)?;
        if blob_entries != totals.count
            || metadata_entries != totals.count
            || eviction_entries != totals.count
            || pin_entries != totals.pinned_count
            || totals.pinned_count > totals.count
            || totals.pinned_bytes > totals.total_bytes
            || next_order < totals.count
        {
            return Err(StoreError::Other(format!(
                "controlled LMDB member secondary/stat counts are stale: blobs {blob_entries}, metadata {metadata_entries}, eviction {eviction_entries}, pins {pin_entries}, totals {totals:?}, next order {next_order}"
            )));
        }
        Ok(next_order)
    }

    pub(crate) fn validate_exact_member_state(
        &self,
    ) -> Result<LmdbTerminalMemberKeysetAudit, StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed_error)?;
        let persisted = Self::read_store_totals(self.stats, &rtxn)?.ok_or_else(|| {
            StoreError::Other("LMDB member is missing persisted aggregate totals".into())
        })?;
        let next_order = Self::read_next_order(self.stats, &rtxn)?.ok_or_else(|| {
            StoreError::Other("LMDB member is missing persisted next-order authority".into())
        })?;
        let blob_entries = self.blobs.len(&rtxn).map_err(map_heed_error)?;
        let metadata_entries = self.metadata.len(&rtxn).map_err(map_heed_error)?;
        let eviction_entries = self.eviction_order.len(&rtxn).map_err(map_heed_error)?;
        let pin_entries = self.pins.len(&rtxn).map_err(map_heed_error)?;
        if blob_entries != metadata_entries {
            return Err(StoreError::Other(format!(
                "terminal Pool member blobs/metadata key sets differ: {blob_entries} blob rows, {metadata_entries} metadata rows"
            )));
        }
        if eviction_entries != metadata_entries {
            return Err(StoreError::Other(format!(
                "terminal Pool member eviction/metadata key sets differ: {eviction_entries} eviction rows, {metadata_entries} metadata rows"
            )));
        }

        let mut computed = StoreTotals::default();
        let mut digest = Sha256::new();
        digest.update(b"hashtree-lmdb-terminal-member-state/v2\0");
        digest.update(blob_entries.to_be_bytes());
        digest.update(metadata_entries.to_be_bytes());
        digest.update(eviction_entries.to_be_bytes());
        digest.update(pin_entries.to_be_bytes());
        digest.update(next_order.to_be_bytes());
        let mut ownership_digest = Sha256::new();
        ownership_digest.update(b"hashtree-pool-member-ownership/v1\0");
        let mut external_pack_lengths = HashMap::<String, u64>::new();

        for item in self.metadata.iter(&rtxn).map_err(map_heed_error)? {
            let (metadata_key, metadata_bytes) = item.map_err(map_heed_error)?;
            let hash: Hash = metadata_key.try_into().map_err(|_| {
                StoreError::Other("terminal Pool member has an invalid metadata hash key".into())
            })?;
            let meta = Self::decode_blob_meta(metadata_bytes)?;
            let blob_value = self
                .blobs
                .get(&rtxn, &hash)
                .map_err(map_heed_error)?
                .ok_or_else(|| {
                    StoreError::Other(format!(
                        "terminal Pool member blobs/metadata key sets differ: metadata {} has no blob row",
                        to_hex(&hash)
                    ))
                })?;
            let actual_size = if self.is_external_blob_ref(&hash, blob_value) {
                let config = self.external_blobs.as_ref().ok_or_else(|| {
                    StoreError::Other(
                        "terminal Pool member has an external blob marker but no external directory"
                            .into(),
                    )
                })?;
                let size = config
                    .open_relative(&ExternalBlobConfig::relative_blob_path(&hash))?
                    .metadata()
                    .map_err(StoreError::Io)?
                    .len();
                digest.update(b"L");
                digest.update((blob_value.len() as u64).to_be_bytes());
                digest.update(blob_value);
                size
            } else if let Some(pack_ref) = Self::decode_external_pack_ref(blob_value)? {
                let config = self.external_blobs.as_ref().ok_or_else(|| {
                    StoreError::Other(
                        "terminal Pool member has an external pack marker but no external directory"
                            .into(),
                    )
                })?;
                let end = pack_ref.offset.checked_add(pack_ref.len).ok_or_else(|| {
                    StoreError::Other("terminal Pool member external pack range overflow".into())
                })?;
                let pack_size = match external_pack_lengths.get(&pack_ref.name) {
                    Some(size) => *size,
                    None => {
                        let size = config
                            .open_relative(&ExternalBlobConfig::relative_pack_path(&pack_ref.name))?
                            .metadata()
                            .map_err(StoreError::Io)?
                            .len();
                        external_pack_lengths.insert(pack_ref.name.clone(), size);
                        size
                    }
                };
                if end > pack_size {
                    return Err(StoreError::Other(format!(
                        "terminal Pool member external pack range {}..{end} exceeds physical pack size {pack_size}",
                        pack_ref.offset
                    )));
                }
                digest.update(b"P");
                digest.update((blob_value.len() as u64).to_be_bytes());
                digest.update(blob_value);
                pack_ref.len
            } else {
                digest.update(b"I");
                digest.update((blob_value.len() as u64).to_be_bytes());
                blob_value.len() as u64
            };
            if meta.size != actual_size {
                return Err(StoreError::Other(format!(
                    "terminal Pool member metadata size {} for {} differs from exact body size {actual_size}",
                    meta.size,
                    to_hex(&hash)
                )));
            }
            let order_key = Self::encode_order_key(meta.order, &hash);
            if self
                .eviction_order
                .get(&rtxn, &order_key)
                .map_err(map_heed_error)?
                .is_none()
            {
                return Err(StoreError::Other(format!(
                    "terminal Pool member eviction/metadata key sets differ: metadata {} has no exact eviction row",
                    to_hex(&hash)
                )));
            }
            if meta.order >= next_order {
                return Err(StoreError::Other(format!(
                    "terminal Pool member metadata order {} for {} is not below next order {next_order}",
                    meta.order,
                    to_hex(&hash)
                )));
            }
            computed.count = computed
                .count
                .checked_add(1)
                .ok_or_else(|| StoreError::Other("LMDB member blob count overflow".into()))?;
            computed.total_bytes = computed
                .total_bytes
                .checked_add(meta.size)
                .ok_or_else(|| StoreError::Other("LMDB member byte total overflow".into()))?;
            ownership_digest.update(hash);
            ownership_digest.update(meta.size.to_be_bytes());
            digest.update(hash);
            digest.update((metadata_bytes.len() as u64).to_be_bytes());
            digest.update(metadata_bytes);
        }

        for item in self.pins.iter(&rtxn).map_err(map_heed_error)? {
            let (pin_key, pin_bytes) = item.map_err(map_heed_error)?;
            let hash: Hash = pin_key.try_into().map_err(|_| {
                StoreError::Other("terminal Pool member has an invalid pin hash key".into())
            })?;
            let pin_count = Self::decode_pin_count(pin_bytes)?;
            if pin_count == 0 {
                return Err(StoreError::Other(format!(
                    "terminal Pool member has a zero-count pin row for {}",
                    to_hex(&hash)
                )));
            }
            let metadata_bytes = self
                .metadata
                .get(&rtxn, &hash)
                .map_err(map_heed_error)?
                .ok_or_else(|| {
                    StoreError::Other(format!(
                        "terminal Pool member pin {} has no metadata row",
                        to_hex(&hash)
                    ))
                })?;
            let meta = Self::decode_blob_meta(metadata_bytes)?;
            computed.pinned_count = computed
                .pinned_count
                .checked_add(1)
                .ok_or_else(|| StoreError::Other("LMDB member pinned count overflow".into()))?;
            computed.pinned_bytes =
                computed
                    .pinned_bytes
                    .checked_add(meta.size)
                    .ok_or_else(|| {
                        StoreError::Other("LMDB member pinned byte total overflow".into())
                    })?;
            digest.update(hash);
            digest.update(pin_count.to_be_bytes());
        }

        if computed != persisted {
            return Err(StoreError::Other(format!(
                "LMDB member persisted aggregate totals are stale: persisted {persisted:?}, exact {computed:?}"
            )));
        }
        digest.update(Self::encode_store_totals(computed));
        rtxn.commit().map_err(map_heed_error)?;

        Ok(LmdbTerminalMemberKeysetAudit {
            blob_entries,
            metadata_entries,
            total_bytes: computed.total_bytes,
            pinned_count: computed.pinned_count,
            pinned_bytes: computed.pinned_bytes,
            ownership_sha256: ownership_digest.finalize().into(),
            sha256: digest.finalize().into(),
        })
    }

    fn load_or_rebuild_totals(
        env: &heed::Env,
        metadata: Database<Bytes, Bytes>,
        pins: Database<Bytes, Bytes>,
        stats: Database<Bytes, Bytes>,
    ) -> Result<StoreTotals, StoreError> {
        {
            let rtxn = env.read_txn().map_err(map_heed_error)?;
            if let Some(totals) = Self::read_store_totals(stats, &rtxn)? {
                return Ok(totals);
            }
        }

        let mut totals = StoreTotals::default();
        {
            let rtxn = env.read_txn().map_err(map_heed_error)?;
            for item in metadata.iter(&rtxn).map_err(map_heed_error)? {
                let (_, bytes) = item.map_err(map_heed_error)?;
                let meta = Self::decode_blob_meta(bytes)?;
                totals.count = totals.count.saturating_add(1);
                totals.total_bytes = totals.total_bytes.saturating_add(meta.size);
            }
            for item in pins.iter(&rtxn).map_err(map_heed_error)? {
                let (hash, pin_bytes) = item.map_err(map_heed_error)?;
                let count = Self::decode_pin_count(pin_bytes)?;
                if count == 0 {
                    continue;
                }
                let Some(meta_bytes) = metadata.get(&rtxn, hash).map_err(map_heed_error)? else {
                    continue;
                };
                let meta = Self::decode_blob_meta(meta_bytes)?;
                totals.pinned_count = totals.pinned_count.saturating_add(1);
                totals.pinned_bytes = totals.pinned_bytes.saturating_add(meta.size);
            }
        }

        let mut wtxn = env.write_txn().map_err(map_heed_error)?;
        Self::write_store_totals(stats, &mut wtxn, totals).map_err(map_heed_error)?;
        wtxn.commit().map_err(map_heed_error)?;
        Ok(totals)
    }

    fn load_or_initialize_next_order(
        env: &heed::Env,
        stats: Database<Bytes, Bytes>,
        has_existing_blobs: bool,
    ) -> Result<u64, StoreError> {
        {
            let rtxn = env.read_txn().map_err(map_heed_error)?;
            if let Some(next_order) = Self::read_next_order(stats, &rtxn)? {
                return Ok(next_order);
            }
        }

        let next_order = if has_existing_blobs {
            Self::legacy_next_order_floor()
        } else {
            0
        };
        let mut wtxn = env.write_txn().map_err(map_heed_error)?;
        let next_order = Self::read_next_order_lossy(stats, &wtxn)
            .map_err(map_heed_error)?
            .unwrap_or(next_order);
        Self::write_next_order(stats, &mut wtxn, next_order).map_err(map_heed_error)?;
        wtxn.commit().map_err(map_heed_error)?;
        Ok(next_order)
    }

    fn legacy_next_order_floor() -> u64 {
        let micros = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| u64::try_from(duration.as_micros()).ok())
            .unwrap_or(NEXT_ORDER_MIGRATION_FLOOR);
        micros.max(NEXT_ORDER_MIGRATION_FLOOR)
    }

    fn read_store_totals(
        stats: Database<Bytes, Bytes>,
        txn: &heed::RoTxn,
    ) -> Result<Option<StoreTotals>, StoreError> {
        stats
            .get(txn, STORE_TOTALS_KEY)
            .map_err(map_heed_error)?
            .map(Self::decode_store_totals)
            .transpose()
    }

    fn read_store_totals_lossy(
        stats: Database<Bytes, Bytes>,
        txn: &heed::RoTxn,
    ) -> std::result::Result<StoreTotals, HeedError> {
        Ok(stats
            .get(txn, STORE_TOTALS_KEY)?
            .and_then(Self::decode_store_totals_lossy)
            .unwrap_or_default())
    }

    fn write_store_totals(
        stats: Database<Bytes, Bytes>,
        txn: &mut heed::RwTxn,
        totals: StoreTotals,
    ) -> std::result::Result<(), HeedError> {
        let encoded = Self::encode_store_totals(totals);
        stats.put(txn, STORE_TOTALS_KEY, &encoded)
    }

    fn read_next_order(
        stats: Database<Bytes, Bytes>,
        txn: &heed::RoTxn,
    ) -> Result<Option<u64>, StoreError> {
        stats
            .get(txn, NEXT_ORDER_KEY)
            .map_err(map_heed_error)?
            .map(Self::decode_next_order)
            .transpose()
    }

    fn read_next_order_lossy(
        stats: Database<Bytes, Bytes>,
        txn: &heed::RoTxn,
    ) -> std::result::Result<Option<u64>, HeedError> {
        Ok(stats
            .get(txn, NEXT_ORDER_KEY)?
            .and_then(Self::decode_next_order_lossy))
    }

    fn write_next_order(
        stats: Database<Bytes, Bytes>,
        txn: &mut heed::RwTxn,
        next_order: u64,
    ) -> std::result::Result<(), HeedError> {
        let encoded = Self::encode_next_order(next_order);
        stats.put(txn, NEXT_ORDER_KEY, &encoded)
    }

    fn allocate_order_range_in_txn(
        &self,
        txn: &mut heed::RwTxn,
        count: usize,
    ) -> std::result::Result<u64, HeedError> {
        let start = Self::read_next_order_lossy(self.stats, txn)?
            .unwrap_or_else(|| self.next_order.load(Ordering::Relaxed));
        let end = start.saturating_add(count as u64);
        Self::write_next_order(self.stats, txn, end)?;
        self.next_order.store(end, Ordering::Relaxed);
        Ok(start)
    }

    fn increment_totals_in_txn(
        &self,
        txn: &mut heed::RwTxn,
        count: u64,
        total_bytes: u64,
        pinned_count: u64,
        pinned_bytes: u64,
    ) -> std::result::Result<(), HeedError> {
        let mut totals = Self::read_store_totals_lossy(self.stats, txn)?;
        totals.count = totals.count.saturating_add(count);
        totals.total_bytes = totals.total_bytes.saturating_add(total_bytes);
        totals.pinned_count = totals.pinned_count.saturating_add(pinned_count);
        totals.pinned_bytes = totals.pinned_bytes.saturating_add(pinned_bytes);
        Self::write_store_totals(self.stats, txn, totals)
    }

    fn decrement_totals_in_txn(
        &self,
        txn: &mut heed::RwTxn,
        count: u64,
        total_bytes: u64,
        pinned_count: u64,
        pinned_bytes: u64,
    ) -> std::result::Result<(), HeedError> {
        let mut totals = Self::read_store_totals_lossy(self.stats, txn)?;
        totals.count = totals.count.saturating_sub(count);
        totals.total_bytes = totals.total_bytes.saturating_sub(total_bytes);
        totals.pinned_count = totals.pinned_count.saturating_sub(pinned_count);
        totals.pinned_bytes = totals.pinned_bytes.saturating_sub(pinned_bytes);
        Self::write_store_totals(self.stats, txn, totals)
    }

    /// Check if a hash exists (sync version for internal use).
    pub fn exists(&self, hash: &Hash) -> Result<bool, StoreError> {
        let rtxn = self
            .env
            .read_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;

        if self
            .metadata
            .get(&rtxn, hash)
            .map_err(|e| StoreError::Other(e.to_string()))?
            .is_some()
        {
            return Ok(true);
        }

        let present = self
            .blobs
            .contains_raw_keys_without_data(&rtxn, &[hash.as_slice()])
            .map_err(map_heed_error)?;
        Ok(present.first().copied().unwrap_or(false))
    }

    fn mark_existing_hashes_in_db(
        db: Database<Bytes, Bytes>,
        rtxn: &heed::RoTxn,
        sorted_hashes: &[Hash],
        existing: &mut [bool],
    ) -> Result<(), StoreError> {
        debug_assert_eq!(sorted_hashes.len(), existing.len());
        debug_assert!(sorted_hashes.windows(2).all(|pair| pair[0] <= pair[1]));

        if sorted_hashes.is_empty() {
            return Ok(());
        }

        let mut pending_indices = Vec::new();
        let mut pending_keys = Vec::new();
        for (index, hash) in sorted_hashes.iter().enumerate() {
            if !existing[index] {
                pending_indices.push(index);
                pending_keys.push(hash.as_slice());
            }
        }
        if pending_keys.is_empty() {
            return Ok(());
        }
        let present = db
            .contains_raw_keys_without_data(rtxn, &pending_keys)
            .map_err(map_heed_error)?;
        for (index, is_present) in pending_indices.into_iter().zip(present) {
            if is_present {
                existing[index] = true;
            }
        }

        Ok(())
    }

    /// Check whether multiple hashes exist, preserving caller order.
    pub fn has_many_sync(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let mut indexed: Vec<(Hash, usize)> = hashes
            .iter()
            .copied()
            .enumerate()
            .map(|(index, hash)| (hash, index))
            .collect();
        indexed.sort_unstable_by_key(|(hash, _)| *hash);

        let mut unique_hashes = Vec::with_capacity(indexed.len());
        for (hash, _) in &indexed {
            if unique_hashes.last() != Some(hash) {
                unique_hashes.push(*hash);
            }
        }

        let unique_present = self.existing_hashes_in_sorted_candidates(&unique_hashes)?;
        let mut results = vec![false; hashes.len()];
        let mut unique_idx = 0usize;
        for (hash, orig_index) in indexed {
            while unique_hashes[unique_idx] != hash {
                unique_idx += 1;
            }
            results[orig_index] = unique_present[unique_idx];
        }
        Ok(results)
    }

    /// Mark which caller-ordered hashes already exist in this LMDB store,
    /// deduplicating and sorting before running parallel lookup workers.
    pub fn existing_hashes_sync(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let mut indexed: Vec<(Hash, usize)> = hashes
            .iter()
            .copied()
            .enumerate()
            .map(|(index, hash)| (hash, index))
            .collect();
        indexed.sort_unstable_by_key(|(hash, _)| *hash);
        let mut unique = Vec::with_capacity(indexed.len());
        for (hash, _) in &indexed {
            if unique.last() != Some(hash) {
                unique.push(*hash);
            }
        }
        let unique_present = self.existing_hashes_in_sorted_candidates(&unique)?;
        let mut results = vec![false; hashes.len()];
        let mut unique_idx = 0usize;
        for (hash, orig_index) in indexed {
            while unique[unique_idx] != hash {
                unique_idx += 1;
            }
            results[orig_index] = unique_present[unique_idx];
        }
        Ok(results)
    }

    /// Mark which sorted hashes already exist using bounded LMDB range scans.
    pub fn existing_hashes_in_sorted_candidates(
        &self,
        sorted_hashes: &[Hash],
    ) -> Result<Vec<bool>, StoreError> {
        let mut existing = vec![false; sorted_hashes.len()];
        if sorted_hashes.is_empty() {
            return Ok(existing);
        }

        if sorted_hashes.len() >= 128 {
            const PREWARM_SLICE_LEN: usize = 16;
            let workers = (sorted_hashes.len() / PREWARM_SLICE_LEN).clamp(2, 64);
            let next = std::sync::atomic::AtomicUsize::new(0);
            let flags = (0..sorted_hashes.len())
                .map(|_| std::sync::atomic::AtomicBool::new(false))
                .collect::<Vec<_>>();
            std::thread::scope(|scope| {
                let next = &next;
                let flags = &flags;
                let handles = (0..workers)
                    .map(|_| {
                        scope.spawn(move || -> Result<(), StoreError> {
                            let rtxn = self.env.read_txn().map_err(map_heed_error)?;
                            let mut local = [false; PREWARM_SLICE_LEN];
                            loop {
                                let start = next.fetch_add(PREWARM_SLICE_LEN, Ordering::Relaxed);
                                if start >= sorted_hashes.len() {
                                    break;
                                }
                                let end = (start + PREWARM_SLICE_LEN).min(sorted_hashes.len());
                                let len = end - start;
                                let hash_chunk = &sorted_hashes[start..end];
                                let existing_chunk = &mut local[..len];
                                existing_chunk.fill(false);
                                Self::mark_existing_hashes_in_db(
                                    self.metadata,
                                    &rtxn,
                                    hash_chunk,
                                    existing_chunk,
                                )?;
                                if !existing_chunk.iter().all(|exists| *exists) {
                                    Self::mark_existing_hashes_in_db(
                                        self.blobs,
                                        &rtxn,
                                        hash_chunk,
                                        existing_chunk,
                                    )?;
                                }
                                for (offset, &exists) in existing_chunk.iter().enumerate() {
                                    if exists {
                                        flags[start + offset].store(true, Ordering::Relaxed);
                                    }
                                }
                            }
                            Ok(())
                        })
                    })
                    .collect::<Vec<_>>();
                let mut first_err = None;
                for handle in handles {
                    match handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    {
                        Ok(()) => {}
                        Err(err) => {
                            first_err.get_or_insert(err);
                        }
                    }
                }
                if let Some(err) = first_err {
                    return Err(err);
                }
                Ok(())
            })?;
            return Ok(flags.into_iter().map(|flag| flag.into_inner()).collect());
        }

        let rtxn = self.env.read_txn().map_err(map_heed_error)?;
        Self::mark_existing_hashes_in_db(self.metadata, &rtxn, sorted_hashes, &mut existing)?;
        if existing.iter().all(|exists| *exists) {
            return Ok(existing);
        }
        Self::mark_existing_hashes_in_db(self.blobs, &rtxn, sorted_hashes, &mut existing)?;
        Ok(existing)
    }

    /// Mark exact raw `blobs` keys present without consulting metadata or
    /// requesting LMDB values.
    pub fn existing_blob_keys_in_sorted_candidates(
        &self,
        sorted_hashes: &[Hash],
    ) -> Result<Vec<bool>, StoreError> {
        if sorted_hashes.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(StoreError::Other(
                "raw blob key candidates must be unique and strictly sorted".into(),
            ));
        }
        if sorted_hashes.is_empty() {
            return Ok(Vec::new());
        }
        let rtxn = self.env.read_txn().map_err(map_heed_error)?;
        let keys = sorted_hashes
            .iter()
            .map(|hash| hash.as_slice())
            .collect::<Vec<_>>();
        self.blobs
            .contains_raw_keys_without_data(&rtxn, &keys)
            .map_err(map_heed_error)
    }

    /// Prove exact raw `blobs` keys using one bounded, forward-only cursor.
    ///
    /// Keys already covered by an earlier audit may appear between candidates.
    /// The scan must still reach `inclusive_end` within `max_scanned_keys`
    /// distinct raw keys. LMDB values are never requested.
    pub fn blob_keys_match_bounded_raw_range(
        &self,
        sorted_hashes: &[Hash],
        inclusive_end: Hash,
        max_scanned_keys: usize,
    ) -> Result<bool, StoreError> {
        if sorted_hashes.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(StoreError::Other(
                "bounded raw blob key candidates must be unique and strictly sorted".into(),
            ));
        }
        let Some(last) = sorted_hashes.last() else {
            return Err(StoreError::Other(
                "bounded raw blob key proof requires at least one candidate".into(),
            ));
        };
        if max_scanned_keys == 0 || sorted_hashes.len() > max_scanned_keys {
            return Err(StoreError::Other(
                "bounded raw blob key proof has an invalid scan limit".into(),
            ));
        }
        if *last > inclusive_end {
            return Err(StoreError::Other(
                "bounded raw blob key candidate exceeds the terminal cursor".into(),
            ));
        }

        let rtxn = self.env.read_txn().map_err(map_heed_error)?;
        let keys = sorted_hashes
            .iter()
            .map(|hash| hash.as_slice())
            .collect::<Vec<_>>();
        self.blobs
            .contains_raw_keys_in_bounded_range_without_data(
                &rtxn,
                &keys,
                inclusive_end.as_slice(),
                max_scanned_keys,
            )
            .map_err(map_heed_error)
    }

    pub fn blob_size_sync(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        let rtxn = self
            .env
            .read_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        self.blob_size_in_txn(&rtxn, hash)
    }

    pub fn map_size_bytes(&self) -> usize {
        self.env.info().map_size
    }

    pub fn force_sync(&self) -> Result<(), StoreError> {
        self.env.force_sync().map_err(map_heed_error)
    }

    fn totals(&self) -> Result<StoreTotals, StoreError> {
        let rtxn = self.env.read_txn().map_err(map_heed_error)?;
        Ok(Self::read_store_totals(self.stats, &rtxn)?.unwrap_or_default())
    }

    fn total_bytes(&self) -> Result<u64, StoreError> {
        Ok(self.totals()?.total_bytes)
    }

    fn evict_for_write_pressure(&self, incoming_bytes: u64) -> Result<u64, StoreError> {
        // Raw archive and Pool member stores leave max_bytes unset: their
        // owning layer controls retention. A full map must fail, not silently
        // delete history outside that layer's catalog or root policy.
        if self.max_bytes.load(Ordering::Relaxed) == 0 {
            return Ok(0);
        }
        let totals = self.totals()?;
        let current = totals.total_bytes;
        if current == 0 || current <= totals.pinned_bytes {
            return Ok(0);
        }

        let headroom = incoming_bytes.max(current / 10).max(1);
        let target = current.saturating_sub(headroom);
        self.evict_to_target(current, target)
    }

    fn enforce_max_bytes_after_insert(&self, inserted_bytes: u64) -> Result<u64, StoreError> {
        let max = self.max_bytes.load(Ordering::Relaxed);
        if max == 0 || inserted_bytes == 0 {
            return Ok(0);
        }

        let totals = self.totals()?;
        let current = totals.total_bytes;
        if current <= max || current <= totals.pinned_bytes {
            return Ok(0);
        }

        let target = if inserted_bytes >= max {
            inserted_bytes
        } else {
            max.saturating_mul(9)
                .saturating_div(10)
                .saturating_add(inserted_bytes)
                .min(max)
        };
        self.evict_to_target(current, target)
    }

    fn write_metadata_for_inserted_blobs(
        &self,
        wtxn: &mut heed::RwTxn,
        inserted_entries: &[(Hash, u64)],
    ) -> Result<(), StoreError> {
        if inserted_entries.is_empty() {
            return Ok(());
        }

        let now = unix_timestamp_now();
        let mut inserted_bytes = 0u64;
        let mut inserted_pinned = 0u64;
        let mut inserted_pinned_bytes = 0u64;
        let start_order = self
            .allocate_order_range_in_txn(wtxn, inserted_entries.len())
            .map_err(map_heed_error)?;
        let has_pins = !self.pins.is_empty(wtxn).map_err(map_heed_error)?;

        let mut order = start_order;
        for (hash, data_len) in inserted_entries {
            let meta = Self::encode_blob_meta(BlobMeta {
                order,
                size: *data_len,
                last_accessed_at: now,
            });
            order = order.saturating_add(1);
            self.metadata
                .put(wtxn, hash, &meta)
                .map_err(map_heed_error)?;
            inserted_bytes = inserted_bytes.saturating_add(*data_len);
            if has_pins
                && self
                    .read_pin_count_lossy(wtxn, hash)
                    .map_err(map_heed_error)?
                    > 0
            {
                inserted_pinned = inserted_pinned.saturating_add(1);
                inserted_pinned_bytes = inserted_pinned_bytes.saturating_add(*data_len);
            }
        }

        let mut order = start_order;
        for (hash, _) in inserted_entries {
            let order_key = Self::encode_order_key(order, hash);
            order = order.saturating_add(1);
            self.eviction_order
                .put(wtxn, &order_key, &())
                .map_err(map_heed_error)?;
        }

        self.increment_totals_in_txn(
            wtxn,
            inserted_entries.len() as u64,
            inserted_bytes,
            inserted_pinned,
            inserted_pinned_bytes,
        )
        .map_err(map_heed_error)?;
        Ok(())
    }

    fn put_sync_attempt(&self, hash: Hash, data: &[u8]) -> Result<bool, StoreError> {
        let mut wtxn = self.env.write_txn().map_err(map_heed_error)?;
        let external_config = self
            .external_blobs
            .as_ref()
            .filter(|config| data.len() >= config.min_bytes);
        let external_marker = external_config.map(|_| Self::external_blob_ref(&hash));
        let value = external_marker.as_deref().unwrap_or(data);

        match self
            .blobs
            .put_with_flags(&mut wtxn, PutFlags::NO_OVERWRITE, &hash, value)
        {
            Ok(()) => {}
            Err(HeedError::Mdb(MdbError::KeyExist)) => return Ok(false),
            Err(err) => return Err(map_heed_error(err)),
        }

        if let Some(config) = external_config {
            self.write_external_blob(&hash, data, config)?;
        }
        self.write_metadata_for_inserted_blobs(&mut wtxn, &[(hash, data.len() as u64)])?;
        wtxn.commit().map_err(map_heed_error)?;
        Ok(true)
    }

    fn put_many_sync_attempt(
        &self,
        total: usize,
        items: &[(Hash, &[u8])],
    ) -> Result<PutManyReport, StoreError> {
        let mut sorted_indices = (0..items.len()).collect::<Vec<_>>();
        sorted_indices.sort_unstable_by_key(|&idx| items[idx].0);
        if sorted_indices.len() >= 128 {
            // Prewarm cold `blobs`, `metadata`, and `pins` LMDB leaf pages in
            // parallel with dynamic work-stealing before the single-threaded write txn.
            const PREWARM_SLICE_LEN: usize = 16;
            let workers = (sorted_indices.len() / PREWARM_SLICE_LEN).clamp(2, 64);
            let next = std::sync::atomic::AtomicUsize::new(0);
            std::thread::scope(|scope| {
                let next = &next;
                let sorted_indices = &sorted_indices;
                let handles = (0..workers)
                    .map(|_| {
                        scope.spawn(move || -> Result<(), StoreError> {
                            let rtxn = self.env.read_txn().map_err(map_heed_error)?;
                            let has_pins = !self.pins.is_empty(&rtxn).map_err(map_heed_error)?;
                            let mut keys = Vec::with_capacity(PREWARM_SLICE_LEN);
                            loop {
                                let start = next.fetch_add(PREWARM_SLICE_LEN, Ordering::Relaxed);
                                if start >= sorted_indices.len() {
                                    break;
                                }
                                let end = (start + PREWARM_SLICE_LEN).min(sorted_indices.len());
                                keys.clear();
                                keys.extend(
                                    sorted_indices[start..end]
                                        .iter()
                                        .map(|&idx| items[idx].0.as_slice()),
                                );
                                let _ = self
                                    .blobs
                                    .contains_raw_keys_without_data(&rtxn, &keys)
                                    .map_err(map_heed_error)?;
                                let _ = self
                                    .metadata
                                    .contains_raw_keys_without_data(&rtxn, &keys)
                                    .map_err(map_heed_error)?;
                                if has_pins {
                                    let _ = self
                                        .pins
                                        .contains_raw_keys_without_data(&rtxn, &keys)
                                        .map_err(map_heed_error)?;
                                }
                            }
                            Ok(())
                        })
                    })
                    .collect::<Vec<_>>();
                let mut first_err = None;
                for handle in handles {
                    if let Err(err) = handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    {
                        first_err.get_or_insert(err);
                    }
                }
                if let Some(err) = first_err {
                    return Err(err);
                }
                Ok(())
            })?;
        }

        let mut wtxn = self.env.write_txn().map_err(map_heed_error)?;
        let mut report = PutManyReport {
            total,
            ..PutManyReport::default()
        };
        let sorted_keys = sorted_indices
            .iter()
            .map(|&idx| items[idx].0.as_slice())
            .collect::<Vec<_>>();
        let sorted_present = self
            .blobs
            .contains_raw_keys_without_data(&wtxn, &sorted_keys)
            .map_err(map_heed_error)?;
        let mut present = vec![false; items.len()];
        for (&idx, is_present) in sorted_indices.iter().zip(sorted_present) {
            present[idx] = is_present;
        }

        let mut absent_items: Vec<(Hash, &[u8])> = Vec::new();
        let mut external_blobs: Vec<(Hash, &[u8])> = Vec::new();
        let mut external_pack_entries: Vec<(usize, Hash, &[u8])> = Vec::new();
        let external_config = self.external_blobs.as_ref();

        for ((hash, data), is_present) in items.iter().zip(present) {
            if is_present {
                continue;
            }
            let absent_index = absent_items.len();
            let data_len = data.len() as u64;
            absent_items.push((*hash, *data));
            report.inserted = report.inserted.saturating_add(1);
            report.inserted_bytes = report.inserted_bytes.saturating_add(data_len);
            report.inserted_hashes.push(*hash);

            let external = external_config.filter(|config| data.len() >= config.min_bytes);
            let pack_external = external.is_some_and(|config| config.pack_target_bytes.is_some());
            if pack_external {
                external_pack_entries.push((absent_index, *hash, *data));
            } else if external.is_some() {
                external_blobs.push((*hash, *data));
            }
        }

        if absent_items.is_empty() {
            return Ok(report);
        }

        let mut pack_markers: Vec<Option<Vec<u8>>> = if external_pack_entries.is_empty() {
            Vec::new()
        } else {
            vec![None; absent_items.len()]
        };
        let mut created_packs: Vec<String> = Vec::new();
        if let Some(config) = external_config {
            for (hash, data) in external_blobs {
                self.write_external_blob(&hash, data, config)?;
            }
            if let Some(pack_target_bytes) = config.pack_target_bytes {
                if !external_pack_entries.is_empty() {
                    let (written_markers, written_packs) = self.write_external_blob_packs(
                        &external_pack_entries,
                        config,
                        pack_target_bytes,
                    )?;
                    created_packs = written_packs;
                    for (absent_index, marker) in written_markers {
                        pack_markers[absent_index] = Some(marker);
                    }
                }
            }
        }

        // Write each absent blob and metadata entry into LMDB once in strictly sorted hash order.
        let commit_result: Result<(), StoreError> = (|| {
            let mut sorted_absent = (0..absent_items.len()).collect::<Vec<_>>();
            sorted_absent.sort_unstable_by_key(|&idx| absent_items[idx].0);
            let mut inserted_entries: Vec<(Hash, u64)> = Vec::with_capacity(absent_items.len());
            for absent_index in sorted_absent {
                let (hash, data) = absent_items[absent_index];
                let external_marker;
                let value = if let Some(marker) = pack_markers
                    .get(absent_index)
                    .and_then(|marker| marker.as_deref())
                {
                    marker
                } else if external_config.is_some_and(|config| data.len() >= config.min_bytes) {
                    external_marker = Self::external_blob_ref(&hash);
                    external_marker.as_slice()
                } else {
                    data
                };
                self.blobs
                    .put_with_flags(&mut wtxn, PutFlags::NO_OVERWRITE, &hash, value)
                    .map_err(map_heed_error)?;
                inserted_entries.push((hash, data.len() as u64));
            }

            self.write_metadata_for_inserted_blobs(&mut wtxn, &inserted_entries)?;

            wtxn.commit().map_err(map_heed_error)?;
            Ok(())
        })();
        if let Err(err) = commit_result {
            for pack_name in &created_packs {
                let _ = self.remove_external_pack_file(pack_name);
            }
            return Err(err);
        }
        Ok(report)
    }

    /// Get storage statistics.
    pub fn stats(&self) -> Result<LmdbStats, StoreError> {
        let rtxn = self
            .env
            .read_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let totals = Self::read_store_totals(self.stats, &rtxn)?.unwrap_or_default();

        Ok(LmdbStats {
            count: totals.count as usize,
            total_bytes: totals.total_bytes,
            pinned_count: totals.pinned_count as usize,
            pinned_bytes: totals.pinned_bytes,
        })
    }

    /// List all hashes in the store.
    pub fn list(&self) -> Result<Vec<Hash>, StoreError> {
        let rtxn = self
            .env
            .read_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;

        let mut hashes = Vec::new();
        for item in self.blobs.iter(&rtxn).map_err(map_heed_error)? {
            let (hash, _) = item.map_err(|e| StoreError::Other(e.to_string()))?;
            let hash_arr: Hash = hash
                .try_into()
                .map_err(|_| StoreError::Other("invalid hash length".into()))?;
            hashes.push(hash_arr);
        }

        Ok(hashes)
    }

    /// Scan every raw blob-catalog hash in lexicographic order without
    /// materializing the whole store.
    ///
    /// `after` is exclusive, so callers can persist the final returned hash as a
    /// resumable cursor. The `blobs` database is authoritative for membership:
    /// a partially upgraded legacy store may contain metadata for only a subset
    /// of its blob rows, and selecting `metadata` would silently omit the rest.
    /// LMDB receives a null data pointer, so large inline values' overflow pages
    /// are not resolved or faulted merely to enumerate keys.
    pub fn scan_hashes_after(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> Result<Vec<Hash>, StoreError> {
        use std::ops::Bound;
        match after.as_ref() {
            Some(after) => self.scan_hashes_from_bound(Bound::Excluded(after.as_slice()), limit),
            None => self.scan_hashes_from_bound(Bound::Unbounded, limit),
        }
    }

    /// Scan raw blob keys from `start` inclusively without requesting LMDB
    /// values.
    pub fn scan_hashes_from(&self, start: Hash, limit: usize) -> Result<Vec<Hash>, StoreError> {
        self.scan_hashes_from_bound(std::ops::Bound::Included(start.as_slice()), limit)
    }

    fn scan_hashes_from_bound(
        &self,
        start: std::ops::Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<Hash>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let rtxn = self.env.read_txn().map_err(map_heed_error)?;
        self.blobs
            .raw_keys_from(&rtxn, start, limit)
            .map_err(map_heed_error)?
            .into_iter()
            .map(|hash| {
                hash.as_slice()
                    .try_into()
                    .map_err(|_| StoreError::Other("invalid hash length".into()))
            })
            .collect()
    }

    /// Sync put operation (for use in sync contexts).
    pub fn put_sync(&self, hash: Hash, data: &[u8]) -> Result<bool, StoreError> {
        let incoming_bytes = data.len() as u64;

        let mut retried_after_eviction = false;
        loop {
            match self.put_sync_attempt(hash, data) {
                Ok(inserted) => {
                    if inserted {
                        self.enforce_max_bytes_after_insert(incoming_bytes)?;
                    }
                    return Ok(inserted);
                }
                Err(err) if is_map_full_store_error(&err) && !retried_after_eviction => {
                    let freed = self.evict_for_write_pressure(incoming_bytes)?;
                    if freed == 0 {
                        return Err(err);
                    }
                    retried_after_eviction = true;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Sync batch put operation with exact insert accounting.
    pub fn put_many_report_sync(
        &self,
        items: &[(Hash, Vec<u8>)],
    ) -> Result<PutManyReport, StoreError> {
        let borrowed = items
            .iter()
            .map(|(hash, data)| (*hash, data.as_slice()))
            .collect::<Vec<_>>();
        self.put_many_refs_report_sync(&borrowed)
    }

    /// Sync batch put without requiring callers to clone owned blob buffers.
    pub fn put_many_refs_report_sync(
        &self,
        items: &[(Hash, &[u8])],
    ) -> Result<PutManyReport, StoreError> {
        const LMDB_PUT_MANY_COMMIT_CHUNK: usize = 4096;
        let total = items.len();
        if items.is_empty() {
            return Ok(PutManyReport::default());
        }

        let mut seen_missing = HashSet::new();
        let write_items = items
            .iter()
            .filter_map(|(hash, data)| {
                if !seen_missing.insert(*hash) {
                    None
                } else {
                    Some((*hash, *data))
                }
            })
            .collect::<Vec<_>>();

        let pack_external = self
            .external_blobs
            .as_ref()
            .and_then(|config| config.pack_target_bytes)
            .is_some();
        if write_items.len() <= LMDB_PUT_MANY_COMMIT_CHUNK || pack_external {
            return self.put_many_refs_single_chunk(total, &write_items);
        }

        // Chunk large inline LMDB writes into bounded sorted windows so pages
        // prewarmed in parallel stay resident in OS page cache until the write
        // transaction commits (instead of being evicted by concurrent host I/O).
        let mut sorted_items = write_items.clone();
        sorted_items.sort_unstable_by_key(|(hash, _)| *hash);
        let mut inserted_set = HashSet::new();
        let mut total_inserted_bytes = 0u64;
        for chunk in sorted_items.chunks(LMDB_PUT_MANY_COMMIT_CHUNK) {
            let chunk_report = self.put_many_refs_single_chunk(chunk.len(), chunk)?;
            total_inserted_bytes = total_inserted_bytes.saturating_add(chunk_report.inserted_bytes);
            inserted_set.extend(chunk_report.inserted_hashes);
        }
        let mut report = PutManyReport {
            total,
            inserted: inserted_set.len(),
            inserted_bytes: total_inserted_bytes,
            inserted_hashes: Vec::with_capacity(inserted_set.len()),
        };
        for (hash, _) in &write_items {
            if inserted_set.contains(hash) {
                report.inserted_hashes.push(*hash);
            }
        }
        Ok(report)
    }

    fn put_many_refs_single_chunk(
        &self,
        total: usize,
        write_items: &[(Hash, &[u8])],
    ) -> Result<PutManyReport, StoreError> {
        let incoming_bytes = write_items
            .iter()
            .map(|(_, data)| data.len() as u64)
            .fold(0u64, |total, size| total.saturating_add(size));

        let mut retried_after_eviction = false;
        loop {
            match self.put_many_sync_attempt(total, write_items) {
                Ok(report) => {
                    if report.inserted_bytes > 0 {
                        self.enforce_max_bytes_after_insert(report.inserted_bytes)?;
                    }
                    return Ok(report);
                }
                Err(err) if is_map_full_store_error(&err) && !retried_after_eviction => {
                    let freed = self.evict_for_write_pressure(incoming_bytes)?;
                    if freed == 0 {
                        return Err(err);
                    }
                    retried_after_eviction = true;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Sync batch put operation (for use in sync contexts).
    pub fn put_many_sync(&self, items: &[(Hash, Vec<u8>)]) -> Result<usize, StoreError> {
        self.put_many_report_sync(items)
            .map(|report| report.inserted)
    }

    /// Sync get operation (for use in sync contexts).
    pub fn get_sync(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let rtxn = self
            .env
            .read_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;

        let Some(blob) = self
            .blobs
            .get(&rtxn, hash)
            .map_err(|e| StoreError::Other(e.to_string()))?
        else {
            return Ok(None);
        };

        if self.is_external_blob_ref(hash, blob) {
            let expected_size = self
                .metadata
                .get(&rtxn, hash)
                .map_err(|e| StoreError::Other(e.to_string()))?
                .map(Self::decode_blob_meta)
                .transpose()?
                .map(|meta| meta.size);
            drop(rtxn);
            return self.read_external_blob(hash, expected_size).map(Some);
        }
        if let Some(pack_ref) = Self::decode_external_pack_ref(blob)? {
            drop(rtxn);
            return self.read_external_pack_blob(&pack_ref).map(Some);
        }
        Ok(Some(blob.to_vec()))
    }

    /// Sync batched get preserving caller order, reading unique hashes in
    /// sorted LMDB key order and using parallel read transactions for large batches.
    pub fn get_many_sync(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        if hashes.len() == 1 {
            return Ok(vec![self.get_sync(&hashes[0])?]);
        }

        let mut indexed: Vec<(Hash, usize)> = hashes
            .iter()
            .copied()
            .enumerate()
            .map(|(index, hash)| (hash, index))
            .collect();
        indexed.sort_unstable_by_key(|(hash, _)| *hash);

        let mut unique_hashes = Vec::with_capacity(indexed.len());
        for (hash, _) in &indexed {
            if unique_hashes.last() != Some(hash) {
                unique_hashes.push(*hash);
            }
        }

        type Phase1Chunk = (
            Vec<(usize, Vec<u8>)>,
            Vec<(usize, Hash, Option<u64>)>,
            Vec<(usize, ExternalPackRef)>,
        );
        let lookup_slice = |rtxn: &heed::RoTxn<'_>,
                            start: usize,
                            slice: &[Hash]|
         -> Result<Phase1Chunk, StoreError> {
            let mut inline = Vec::new();
            let mut external = Vec::new();
            let mut packed = Vec::new();
            for (local_idx, hash) in slice.iter().enumerate() {
                let global_idx = start + local_idx;
                let Some(blob) = self
                    .blobs
                    .get(rtxn, hash)
                    .map_err(|e| StoreError::Other(e.to_string()))?
                else {
                    continue;
                };
                if self.is_external_blob_ref(hash, blob) {
                    let expected_size = self
                        .metadata
                        .get(rtxn, hash)
                        .map_err(|e| StoreError::Other(e.to_string()))?
                        .map(Self::decode_blob_meta)
                        .transpose()?
                        .map(|meta| meta.size);
                    external.push((global_idx, *hash, expected_size));
                } else if let Some(pack_ref) = Self::decode_external_pack_ref(blob)? {
                    packed.push((global_idx, pack_ref));
                } else {
                    inline.push((global_idx, blob.to_vec()));
                }
            }
            Ok((inline, external, packed))
        };

        let mut unique_values: Vec<Option<Vec<u8>>> = vec![None; unique_hashes.len()];
        let mut external_pending: Vec<(usize, Hash, Option<u64>)> = Vec::new();
        let mut pack_pending: Vec<(usize, ExternalPackRef)> = Vec::new();

        if unique_hashes.len() >= 32 {
            const GET_MANY_SLICE_LEN: usize = 16;
            let workers = (unique_hashes.len() / GET_MANY_SLICE_LEN).clamp(2, 64);
            let next = AtomicUsize::new(0);
            let parts = std::thread::scope(|scope| -> Result<Vec<Phase1Chunk>, StoreError> {
                let next = &next;
                let unique_hashes = &unique_hashes;
                let handles = (0..workers)
                    .map(|_| {
                        scope.spawn(move || -> Result<Phase1Chunk, StoreError> {
                            let rtxn = self
                                .env
                                .read_txn()
                                .map_err(|e| StoreError::Other(e.to_string()))?;
                            let mut local_inline = Vec::new();
                            let mut local_ext = Vec::new();
                            let mut local_pack = Vec::new();
                            loop {
                                let start = next.fetch_add(GET_MANY_SLICE_LEN, Ordering::Relaxed);
                                if start >= unique_hashes.len() {
                                    break;
                                }
                                let end = (start + GET_MANY_SLICE_LEN).min(unique_hashes.len());
                                let (inl, ext, pck) =
                                    lookup_slice(&rtxn, start, &unique_hashes[start..end])?;
                                local_inline.extend(inl);
                                local_ext.extend(ext);
                                local_pack.extend(pck);
                            }
                            Ok((local_inline, local_ext, local_pack))
                        })
                    })
                    .collect::<Vec<_>>();
                let mut all = Vec::with_capacity(handles.len());
                for handle in handles {
                    all.push(
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
                    );
                }
                Ok(all)
            })?;
            for (inl, ext, pck) in parts {
                for (idx, data) in inl {
                    unique_values[idx] = Some(data);
                }
                external_pending.extend(ext);
                pack_pending.extend(pck);
            }
        } else {
            let rtxn = self
                .env
                .read_txn()
                .map_err(|e| StoreError::Other(e.to_string()))?;
            let (inl, ext, pck) = lookup_slice(&rtxn, 0, &unique_hashes)?;
            for (idx, data) in inl {
                unique_values[idx] = Some(data);
            }
            external_pending = ext;
            pack_pending = pck;
        }

        // Phase 2a: read loose external blobs (parallel when batch is large).
        if external_pending.len() >= 16 {
            let workers = external_pending.len().min(64);
            let next = AtomicUsize::new(0);
            let parts =
                std::thread::scope(|scope| -> Result<Vec<Vec<(usize, Vec<u8>)>>, StoreError> {
                    let next = &next;
                    let external_pending = &external_pending;
                    let handles = (0..workers)
                        .map(|_| {
                            scope.spawn(move || -> Result<Vec<(usize, Vec<u8>)>, StoreError> {
                                let mut local = Vec::new();
                                loop {
                                    let pos = next.fetch_add(1, Ordering::Relaxed);
                                    let Some(&(idx, hash, expected_size)) =
                                        external_pending.get(pos)
                                    else {
                                        break;
                                    };
                                    local.push((
                                        idx,
                                        self.read_external_blob(&hash, expected_size)?,
                                    ));
                                }
                                Ok(local)
                            })
                        })
                        .collect::<Vec<_>>();
                    let mut all = Vec::with_capacity(handles.len());
                    for handle in handles {
                        all.push(
                            handle
                                .join()
                                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
                        );
                    }
                    Ok(all)
                })?;
            for part in parts {
                for (idx, data) in part {
                    unique_values[idx] = Some(data);
                }
            }
        } else {
            for (idx, hash, expected_size) in external_pending {
                unique_values[idx] = Some(self.read_external_blob(&hash, expected_size)?);
            }
        }

        // Phase 2b: group external pack reads by pack file in ascending offset
        // order, open each pack once per group, and coalesce nearby ranges into
        // single contiguous preads to eliminate redundant HDD seeks.
        if !pack_pending.is_empty() {
            pack_pending.sort_unstable_by(|(_, a), (_, b)| {
                a.name.cmp(&b.name).then_with(|| a.offset.cmp(&b.offset))
            });
            let mut pack_groups: Vec<(usize, usize)> = Vec::new();
            let mut group_start = 0usize;
            while group_start < pack_pending.len() {
                let pack_name = pack_pending[group_start].1.name.as_str();
                let mut group_end = group_start + 1;
                while group_end < pack_pending.len() && pack_pending[group_end].1.name == pack_name
                {
                    group_end += 1;
                }
                pack_groups.push((group_start, group_end));
                group_start = group_end;
            }
            if pack_groups.len() >= 2 {
                let workers = pack_groups.len().min(64);
                let next = AtomicUsize::new(0);
                let parts = std::thread::scope(
                    |scope| -> Result<Vec<Vec<(usize, Vec<u8>)>>, StoreError> {
                        let next = &next;
                        let pack_pending = &pack_pending;
                        let pack_groups = &pack_groups;
                        let handles = (0..workers)
                            .map(|_| {
                                scope.spawn(move || -> Result<Vec<(usize, Vec<u8>)>, StoreError> {
                                    let mut local = Vec::new();
                                    let mut scratch = Vec::new();
                                    loop {
                                        let g = next.fetch_add(1, Ordering::Relaxed);
                                        let Some(&(start, end)) = pack_groups.get(g) else {
                                            break;
                                        };
                                        self.read_external_pack_group(
                                            &pack_pending[start..end],
                                            &mut scratch,
                                            &mut local,
                                        )?;
                                    }
                                    Ok(local)
                                })
                            })
                            .collect::<Vec<_>>();
                        let mut all = Vec::with_capacity(handles.len());
                        for handle in handles {
                            all.push(
                                handle
                                    .join()
                                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
                            );
                        }
                        Ok(all)
                    },
                )?;
                for part in parts {
                    for (idx, data) in part {
                        unique_values[idx] = Some(data);
                    }
                }
            } else {
                let mut local = Vec::with_capacity(pack_pending.len());
                let mut scratch = Vec::new();
                self.read_external_pack_group(&pack_pending, &mut scratch, &mut local)?;
                for (idx, data) in local {
                    unique_values[idx] = Some(data);
                }
            }
        }

        let mut results = vec![None; hashes.len()];
        let mut i = 0usize;
        let mut unique_idx = 0usize;
        while i < indexed.len() {
            let hash = indexed[i].0;
            while unique_hashes[unique_idx] != hash {
                unique_idx += 1;
            }
            let mut j = i + 1;
            while j < indexed.len() && indexed[j].0 == hash {
                j += 1;
            }
            let value = unique_values[unique_idx].take();
            for &(_, orig_index) in &indexed[i..j - 1] {
                results[orig_index] = value.clone();
            }
            results[indexed[j - 1].1] = value;
            i = j;
        }
        Ok(results)
    }

    /// Verify that every hash in `sorted_hashes` is committed and hashes to
    /// itself using one LMDB read transaction and one file open per pack.
    pub(crate) fn verify_many_committed_sync(
        &self,
        sorted_hashes: &[Hash],
    ) -> Result<VerifyBatchOutcome, StoreError> {
        if sorted_hashes.is_empty() {
            return Ok(VerifyBatchOutcome::Verified);
        }
        let mut loose_external: Vec<(Hash, Option<u64>)> = Vec::new();
        let mut pack_groups: std::collections::BTreeMap<String, Vec<(u64, u64, Hash)>> =
            std::collections::BTreeMap::new();
        let inspect_chunk = |hashes: &[Hash]| -> Result<
            Result<
                (
                    Vec<(Hash, Option<u64>)>,
                    std::collections::BTreeMap<String, Vec<(u64, u64, Hash)>>,
                ),
                VerifyBatchOutcome,
            >,
            StoreError,
        > {
            let mut chunk_loose = Vec::new();
            let mut chunk_packs: std::collections::BTreeMap<String, Vec<(u64, u64, Hash)>> =
                std::collections::BTreeMap::new();
            let rtxn = self
                .env
                .read_txn()
                .map_err(|e| StoreError::Other(e.to_string()))?;
            for hash in hashes {
                let Some(blob) = self
                    .blobs
                    .get(&rtxn, hash)
                    .map_err(|e| StoreError::Other(e.to_string()))?
                else {
                    return Ok(Err(VerifyBatchOutcome::Missing));
                };
                if self.is_external_blob_ref(hash, blob) {
                    let expected_size = self
                        .metadata
                        .get(&rtxn, hash)
                        .map_err(|e| StoreError::Other(e.to_string()))?
                        .map(Self::decode_blob_meta)
                        .transpose()?
                        .map(|meta| meta.size);
                    chunk_loose.push((*hash, expected_size));
                } else if let Some(pack_ref) = Self::decode_external_pack_ref(blob)? {
                    chunk_packs.entry(pack_ref.name).or_default().push((
                        pack_ref.offset,
                        pack_ref.len,
                        *hash,
                    ));
                } else if hashtree_core::sha256(blob) != *hash {
                    return Ok(Err(VerifyBatchOutcome::Corrupt));
                }
            }
            Ok(Ok((chunk_loose, chunk_packs)))
        };
        if sorted_hashes.len() >= 128 {
            const VERIFY_SLICE_LEN: usize = 16;
            let workers = (sorted_hashes.len() / VERIFY_SLICE_LEN).clamp(2, 64);
            let next = std::sync::atomic::AtomicUsize::new(0);
            let chunk_results = std::thread::scope(|scope| {
                let next = &next;
                let inspect_chunk = &inspect_chunk;
                let handles = (0..workers)
                    .map(|_| {
                        scope.spawn(
                            move || -> Result<
                                Result<
                                    (
                                        Vec<(Hash, Option<u64>)>,
                                        std::collections::BTreeMap<String, Vec<(u64, u64, Hash)>>,
                                    ),
                                    VerifyBatchOutcome,
                                >,
                                StoreError,
                            > {
                                let mut worker_loose = Vec::new();
                                let mut worker_packs: std::collections::BTreeMap<
                                    String,
                                    Vec<(u64, u64, Hash)>,
                                > = std::collections::BTreeMap::new();
                                loop {
                                    let start = next.fetch_add(VERIFY_SLICE_LEN, Ordering::Relaxed);
                                    if start >= sorted_hashes.len() {
                                        break;
                                    }
                                    let end = (start + VERIFY_SLICE_LEN).min(sorted_hashes.len());
                                    match inspect_chunk(&sorted_hashes[start..end])? {
                                        Ok((chunk_loose, chunk_packs)) => {
                                            worker_loose.extend(chunk_loose);
                                            for (pack_name, entries) in chunk_packs {
                                                worker_packs
                                                    .entry(pack_name)
                                                    .or_default()
                                                    .extend(entries);
                                            }
                                        }
                                        Err(outcome) => return Ok(Err(outcome)),
                                    }
                                }
                                Ok(Ok((worker_loose, worker_packs)))
                            },
                        )
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
                    .collect::<Vec<_>>()
            });
            for result in chunk_results {
                match result? {
                    Ok((chunk_loose, chunk_packs)) => {
                        loose_external.extend(chunk_loose);
                        for (pack_name, entries) in chunk_packs {
                            pack_groups.entry(pack_name).or_default().extend(entries);
                        }
                    }
                    Err(outcome) => return Ok(outcome),
                }
            }
        } else {
            match inspect_chunk(sorted_hashes)? {
                Ok((chunk_loose, chunk_packs)) => {
                    loose_external = chunk_loose;
                    pack_groups = chunk_packs;
                }
                Err(outcome) => return Ok(outcome),
            }
        }

        if !pack_groups.is_empty() {
            let config = self.external_blobs.as_ref().ok_or_else(|| {
                StoreError::Other(
                    "external LMDB pack marker found but external blobs are disabled".into(),
                )
            })?;
            let mut buf = Vec::new();
            for (pack_name, mut entries) in pack_groups {
                entries.sort_unstable_by_key(|(offset, _, _)| *offset);
                let file =
                    config.open_relative(&ExternalBlobConfig::relative_pack_path(&pack_name))?;
                for (offset, len, hash) in entries {
                    let read_len = usize::try_from(len).map_err(|_| {
                        StoreError::Other("external pack blob is too large to read".to_string())
                    })?;
                    buf.resize(read_len, 0);
                    read_exact_at_offset(&file, &mut buf, offset)?;
                    if hashtree_core::sha256(&buf) != hash {
                        return Ok(VerifyBatchOutcome::Corrupt);
                    }
                }
            }
        }

        for (hash, expected_size) in loose_external {
            let data = self.read_external_blob(&hash, expected_size)?;
            if hashtree_core::sha256(&data) != hash {
                return Ok(VerifyBatchOutcome::Corrupt);
            }
        }
        Ok(VerifyBatchOutcome::Verified)
    }

    /// Verify every hash in `hashes` against its stored metadata and SHA-256
    /// digest using one LMDB read transaction, physical-offset sequential pack
    /// reads, and bounded parallel reads for loose external files.
    pub fn verify_blobs_sync(&self, hashes: &[Hash]) -> Result<Vec<VerifiedBlob>, StoreError> {
        const PACK_VERIFY_CONCURRENCY: usize = 2;
        const LOOSE_EXTERNAL_VERIFY_CONCURRENCY: usize = 16;

        if hashes.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = vec![VerifiedBlob::Missing; hashes.len()];
        let mut loose_external: Vec<(PathBuf, u64, Hash, usize)> = Vec::new();
        let mut pack_groups: std::collections::BTreeMap<
            String,
            Vec<(u64, u64, Option<u64>, Hash, usize)>,
        > = std::collections::BTreeMap::new();

        {
            let rtxn = self
                .env
                .read_txn()
                .map_err(|e| StoreError::Other(e.to_string()))?;
            for (index, hash) in hashes.iter().enumerate() {
                let Some(blob) = self
                    .blobs
                    .get(&rtxn, hash)
                    .map_err(|e| StoreError::Other(e.to_string()))?
                else {
                    continue;
                };
                let expected_size = self.blob_size_in_txn(&rtxn, hash)?;
                if self.is_external_blob_ref(hash, blob) {
                    if self.external_blobs.is_none() {
                        return Err(StoreError::Other(
                            "external LMDB blob marker found but external blobs are disabled"
                                .into(),
                        ));
                    }
                    let expected_size = expected_size.ok_or_else(|| {
                        StoreError::Other("external LMDB blob is missing size metadata".into())
                    })?;
                    loose_external.push((
                        ExternalBlobConfig::relative_blob_path(hash),
                        expected_size,
                        *hash,
                        index,
                    ));
                } else if let Some(pack_ref) = Self::decode_external_pack_ref(blob)? {
                    if self.external_blobs.is_none() {
                        return Err(StoreError::Other(
                            "external LMDB pack marker found but external blobs are disabled"
                                .into(),
                        ));
                    }
                    pack_groups.entry(pack_ref.name).or_default().push((
                        pack_ref.offset,
                        pack_ref.len,
                        expected_size,
                        *hash,
                        index,
                    ));
                } else {
                    let size = blob.len() as u64;
                    if expected_size.is_some_and(|exp| exp != size)
                        || hashtree_core::sha256(blob) != *hash
                    {
                        results[index] = VerifiedBlob::Corrupt;
                    } else {
                        results[index] = VerifiedBlob::Verified(size);
                    }
                }
            }
        }

        if !pack_groups.is_empty() {
            let config = self.external_blobs.as_ref().ok_or_else(|| {
                StoreError::Other(
                    "external LMDB pack marker found but external blobs are disabled".into(),
                )
            })?;
            let mut groups: Vec<(String, Vec<(u64, u64, Option<u64>, Hash, usize)>)> =
                pack_groups.into_iter().collect();
            for (_, entries) in &mut groups {
                entries.sort_unstable_by_key(|(offset, _, _, _, index)| (*offset, *index));
            }
            let verify_pack = |pack_name: &str,
                               entries: &[(u64, u64, Option<u64>, Hash, usize)],
                               buf: &mut Vec<u8>,
                               cancelled: Option<&AtomicBool>|
             -> Result<Vec<(usize, VerifiedBlob)>, StoreError> {
                let mut file =
                    config.open_relative(&ExternalBlobConfig::relative_pack_path(pack_name))?;
                let file_len = file
                    .metadata()
                    .map_err(|e| StoreError::Other(format!("stat external pack failed: {e}")))?
                    .len();
                let mut cursor = 0u64;
                let mut outcomes = Vec::with_capacity(entries.len());
                for &(offset, len, expected_size, hash, index) in entries {
                    if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                        break;
                    }
                    let end = offset.checked_add(len).ok_or_else(|| {
                        StoreError::Other("external pack range overflow".to_string())
                    })?;
                    if end > file_len {
                        return Err(StoreError::Other(
                            "external pack blob exceeds pack file length".to_string(),
                        ));
                    }
                    let read_len = usize::try_from(len).map_err(|_| {
                        StoreError::Other("external pack blob is too large to read".to_string())
                    })?;
                    if read_len > 0 {
                        if cursor != offset {
                            file.seek(SeekFrom::Start(offset))?;
                        }
                        buf.resize(read_len, 0);
                        file.read_exact(buf)?;
                        cursor = end;
                    } else {
                        buf.clear();
                    }
                    let status = if expected_size.is_some_and(|exp| exp != len)
                        || hashtree_core::sha256(buf) != hash
                    {
                        VerifiedBlob::Corrupt
                    } else {
                        VerifiedBlob::Verified(len)
                    };
                    outcomes.push((index, status));
                }
                Ok(outcomes)
            };

            if groups.len() == 1 {
                let mut buf = Vec::new();
                for (index, status) in verify_pack(&groups[0].0, &groups[0].1, &mut buf, None)? {
                    results[index] = status;
                }
            } else {
                let worker_count = PACK_VERIFY_CONCURRENCY.min(groups.len());
                let next = AtomicUsize::new(0);
                let cancelled = AtomicBool::new(false);
                let (sender, receiver) = mpsc::channel();
                thread::scope(|scope| {
                    for _ in 0..worker_count {
                        let sender = sender.clone();
                        let next = &next;
                        let cancelled = &cancelled;
                        let groups = &groups;
                        scope.spawn(move || {
                            let mut buf = Vec::new();
                            loop {
                                if cancelled.load(Ordering::Acquire) {
                                    break;
                                }
                                let idx = next.fetch_add(1, Ordering::Relaxed);
                                let Some((pack_name, entries)) = groups.get(idx) else {
                                    break;
                                };
                                let res =
                                    verify_pack(pack_name, entries, &mut buf, Some(cancelled));
                                let failed = res.is_err();
                                if failed {
                                    cancelled.store(true, Ordering::Release);
                                }
                                if sender.send(res).is_err() || failed {
                                    break;
                                }
                            }
                        });
                    }
                    drop(sender);
                    let mut first_error = None;
                    for res in receiver {
                        match res {
                            Ok(outcomes) => {
                                for (index, status) in outcomes {
                                    results[index] = status;
                                }
                            }
                            Err(err) => {
                                cancelled.store(true, Ordering::Release);
                                first_error.get_or_insert(err);
                            }
                        }
                    }
                    if let Some(err) = first_error {
                        return Err(err);
                    }
                    Ok(())
                })?;
            }
        }

        if !loose_external.is_empty() {
            let config = self.external_blobs.as_ref().ok_or_else(|| {
                StoreError::Other(
                    "external LMDB blob marker found but external blobs are disabled".into(),
                )
            })?;
            loose_external.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.3.cmp(&b.3)));
            let verify_loose = |relative_path: &Path,
                                expected_size: u64,
                                hash: Hash,
                                buf: &mut Vec<u8>|
             -> Result<VerifiedBlob, StoreError> {
                let file = config.open_relative(relative_path)?;
                let actual_size = file.metadata().map_err(StoreError::Io)?.len();
                if actual_size != expected_size {
                    return Err(StoreError::Other(
                        "external LMDB blob length differs from committed metadata".into(),
                    ));
                }
                let capacity = usize::try_from(expected_size).map_err(|_| {
                    StoreError::Other("external LMDB blob size exceeds usize".into())
                })?;
                if capacity > 0 {
                    buf.resize(capacity, 0);
                    if let Err(error) = read_exact_at_offset(&file, buf, 0) {
                        if error.kind() == std::io::ErrorKind::UnexpectedEof {
                            return Err(StoreError::Other(
                                "external LMDB blob length differs from committed metadata".into(),
                            ));
                        }
                        return Err(StoreError::Io(error));
                    }
                } else {
                    buf.clear();
                }
                if hashtree_core::sha256(buf) != hash {
                    Ok(VerifiedBlob::Corrupt)
                } else {
                    Ok(VerifiedBlob::Verified(expected_size))
                }
            };

            let worker_count = LOOSE_EXTERNAL_VERIFY_CONCURRENCY.min(loose_external.len());
            if worker_count == 1 {
                let mut buf = Vec::new();
                for (relative_path, expected_size, hash, index) in &loose_external {
                    results[*index] = verify_loose(relative_path, *expected_size, *hash, &mut buf)?;
                }
            } else {
                let next = AtomicUsize::new(0);
                let cancelled = AtomicBool::new(false);
                let (sender, receiver) = mpsc::channel();
                thread::scope(|scope| {
                    for _ in 0..worker_count {
                        let sender = sender.clone();
                        let next = &next;
                        let cancelled = &cancelled;
                        let loose_external = &loose_external;
                        scope.spawn(move || {
                            let mut buf = Vec::new();
                            loop {
                                if cancelled.load(Ordering::Acquire) {
                                    break;
                                }
                                let idx = next.fetch_add(1, Ordering::Relaxed);
                                let Some((relative_path, expected_size, hash, result_index)) =
                                    loose_external.get(idx)
                                else {
                                    break;
                                };
                                let res =
                                    verify_loose(relative_path, *expected_size, *hash, &mut buf)
                                        .map(|status| (*result_index, status));
                                let failed = res.is_err();
                                if failed {
                                    cancelled.store(true, Ordering::Release);
                                }
                                if sender.send(res).is_err() || failed {
                                    break;
                                }
                            }
                        });
                    }
                    drop(sender);
                    let mut first_error = None;
                    for res in receiver {
                        match res {
                            Ok((index, status)) => {
                                results[index] = status;
                            }
                            Err(err) => {
                                cancelled.store(true, Ordering::Release);
                                first_error.get_or_insert(err);
                            }
                        }
                    }
                    if let Some(err) = first_error {
                        return Err(err);
                    }
                    Ok(())
                })?;
            }
        }

        Ok(results)
    }

    pub fn get_range_sync(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let rtxn = self
            .env
            .read_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let Some(blob) = self
            .blobs
            .get(&rtxn, hash)
            .map_err(|e| StoreError::Other(e.to_string()))?
        else {
            return Ok(None);
        };

        if self.is_external_blob_ref(hash, blob) {
            drop(rtxn);
            return self.read_external_blob_range(hash, start, end_inclusive);
        }
        if let Some(pack_ref) = Self::decode_external_pack_ref(blob)? {
            drop(rtxn);
            return self.read_external_pack_range(&pack_ref, start, end_inclusive);
        }

        if blob.is_empty() || end_inclusive < start {
            return Ok(Some(Vec::new()));
        }
        let len = blob.len() as u64;
        if start >= len {
            return Ok(Some(Vec::new()));
        }

        let actual_end = end_inclusive.min(len - 1);
        let start = usize::try_from(start)
            .map_err(|_| StoreError::Other("blob range start is too large".to_string()))?;
        let end_exclusive = usize::try_from(actual_end.saturating_add(1))
            .map_err(|_| StoreError::Other("blob range end is too large".to_string()))?;
        Ok(Some(blob[start..end_exclusive].to_vec()))
    }

    pub(crate) fn copy_blob_to_sync(
        &self,
        target: &LmdbBlobStore,
        hash: &Hash,
        expected_size: u64,
        chunk_bytes: usize,
    ) -> Result<bool, StoreError> {
        let actual_size = self
            .blob_size_sync(hash)?
            .ok_or_else(|| StoreError::Other("source blob disappeared during move".into()))?;
        if actual_size != expected_size {
            return Err(StoreError::Other(format!(
                "source blob size changed during move: expected {expected_size}, found {actual_size}"
            )));
        }
        if target.blob_size_sync(hash)?.is_some() {
            match target.verify_blob_streaming(hash, expected_size, chunk_bytes) {
                Ok(()) => return Ok(false),
                Err(_) => {
                    target.delete_sync(hash)?;
                }
            }
        }

        let external = target
            .external_blobs
            .as_ref()
            .filter(|config| expected_size >= config.min_bytes as u64);
        if let Some(config) = external {
            return self.copy_blob_to_external_target(
                target,
                hash,
                expected_size,
                chunk_bytes,
                config,
            );
        }

        let capacity = usize::try_from(expected_size)
            .map_err(|_| StoreError::Other("inline move exceeds addressable memory".into()))?;
        let mut data = Vec::new();
        data.try_reserve_exact(capacity)
            .map_err(|error| StoreError::Other(format!("reserve inline move buffer: {error}")))?;
        let actual_hash = self.stream_blob_chunks(hash, expected_size, chunk_bytes, |chunk| {
            data.extend_from_slice(chunk);
            Ok(())
        })?;
        if actual_hash != *hash {
            return Err(StoreError::Other(
                "source returned corrupt bytes during move".into(),
            ));
        }
        let inserted = target.put_sync(*hash, &data)?;
        target.verify_blob_streaming(hash, expected_size, chunk_bytes)?;
        Ok(inserted)
    }

    fn copy_blob_to_external_target(
        &self,
        target: &LmdbBlobStore,
        hash: &Hash,
        expected_size: u64,
        chunk_bytes: usize,
        config: &ExternalBlobConfig,
    ) -> Result<bool, StoreError> {
        #[cfg(unix)]
        if config.pinned_root.is_some() {
            return Err(StoreError::Other(
                "streaming member relocation is disabled while external paths are authority-pinned"
                    .into(),
            ));
        }
        let path = Self::external_blob_path_for_config(config, hash);
        let parent = path
            .parent()
            .ok_or_else(|| StoreError::Other("external blob path has no parent".into()))?;
        fs::create_dir_all(parent)?;
        let temp_path = unique_temp_path(&path);
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        let actual_hash = self.stream_blob_chunks(hash, expected_size, chunk_bytes, |chunk| {
            file.write_all(chunk).map_err(StoreError::Io)
        });
        let actual_hash = match actual_hash {
            Ok(actual_hash) => actual_hash,
            Err(error) => {
                drop(file);
                let _ = fs::remove_file(&temp_path);
                return Err(error);
            }
        };
        if actual_hash != *hash {
            drop(file);
            let _ = fs::remove_file(&temp_path);
            return Err(StoreError::Other(
                "source returned corrupt bytes during move".into(),
            ));
        }
        file.flush()?;
        if config.sync {
            file.sync_all()?;
        }
        drop(file);

        let mut wtxn = target.env.write_txn().map_err(map_heed_error)?;
        if target
            .blobs
            .get(&wtxn, hash)
            .map_err(map_heed_error)?
            .is_some()
        {
            drop(wtxn);
            let _ = fs::remove_file(&temp_path);
            target.verify_blob_streaming(hash, expected_size, chunk_bytes)?;
            return Ok(false);
        }
        if path.exists() {
            fs::remove_file(&path)?;
        }
        if let Err(error) = external_file::publish(&temp_path, &path, config.sync) {
            let _ = fs::remove_file(&temp_path);
            return Err(error.into());
        }
        let marker = Self::external_blob_ref(hash);
        target
            .blobs
            .put_with_flags(&mut wtxn, PutFlags::NO_OVERWRITE, hash, &marker)
            .map_err(map_heed_error)?;
        target.write_metadata_for_inserted_blobs(&mut wtxn, &[(*hash, expected_size)])?;
        wtxn.commit().map_err(map_heed_error)?;
        if let Err(error) = target.verify_blob_streaming(hash, expected_size, chunk_bytes) {
            let _ = target.delete_sync(hash);
            return Err(error);
        }
        Ok(true)
    }

    pub(crate) fn verify_blob_streaming(
        &self,
        hash: &Hash,
        expected_size: u64,
        chunk_bytes: usize,
    ) -> Result<(), StoreError> {
        let size = self
            .blob_size_sync(hash)?
            .ok_or_else(|| StoreError::Other("target blob disappeared during move".into()))?;
        if size != expected_size {
            return Err(StoreError::Other(format!(
                "target blob size mismatch: expected {expected_size}, found {size}"
            )));
        }
        if self.stream_blob_chunks(hash, size, chunk_bytes, |_| Ok(()))? != *hash {
            return Err(StoreError::Other(
                "target returned corrupt bytes during move".into(),
            ));
        }
        Ok(())
    }

    fn stream_blob_chunks(
        &self,
        hash: &Hash,
        expected_size: u64,
        chunk_bytes: usize,
        mut consume: impl FnMut(&[u8]) -> Result<(), StoreError>,
    ) -> Result<Hash, StoreError> {
        let chunk_bytes = u64::try_from(chunk_bytes.max(1)).unwrap_or(u64::MAX);
        let mut offset = 0u64;
        let mut hasher = Sha256::new();
        while offset < expected_size {
            let end = offset
                .saturating_add(chunk_bytes)
                .min(expected_size)
                .saturating_sub(1);
            let chunk = self
                .get_range_sync(hash, offset, end)?
                .ok_or_else(|| StoreError::Other("blob disappeared during streamed move".into()))?;
            let expected_chunk = end.saturating_sub(offset).saturating_add(1);
            if chunk.len() as u64 != expected_chunk {
                return Err(StoreError::Other(format!(
                    "short streamed blob read: expected {expected_chunk}, found {}",
                    chunk.len()
                )));
            }
            hasher.update(&chunk);
            consume(&chunk)?;
            offset = end.saturating_add(1);
        }
        Ok(hasher.finalize().into())
    }

    pub fn touch_accessed_sync(&self, hash: &Hash, now: u64) -> Result<bool, StoreError> {
        self.touch_many_accessed_sync(std::slice::from_ref(hash), now)
            .map(|updated| updated > 0)
    }

    pub fn touch_many_accessed_sync(&self, hashes: &[Hash], now: u64) -> Result<usize, StoreError> {
        if hashes.is_empty() {
            return Ok(0);
        }

        let mut wtxn = self
            .env
            .write_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let mut to_touch = Vec::new();

        for hash in hashes {
            let meta = self
                .metadata
                .get(&wtxn, hash)
                .map_err(|e| StoreError::Other(e.to_string()))?
                .map(Self::decode_blob_meta)
                .transpose()?;
            let Some(meta) = meta else {
                continue;
            };

            if meta.last_accessed_at >= now {
                continue;
            }
            to_touch.push((*hash, meta));
        }

        let updated = to_touch.len();
        if updated == 0 {
            wtxn.commit()
                .map_err(|e| StoreError::Other(e.to_string()))?;
            return Ok(0);
        }

        let mut order = self
            .allocate_order_range_in_txn(&mut wtxn, updated)
            .map_err(|e| StoreError::Other(e.to_string()))?;

        for (hash, mut meta) in to_touch {
            let old_order_key = Self::encode_order_key(meta.order, &hash);
            let _ = self
                .eviction_order
                .delete(&mut wtxn, &old_order_key)
                .map_err(|e| StoreError::Other(e.to_string()))?;

            meta.order = order;
            order = order.saturating_add(1);
            meta.last_accessed_at = now;
            let meta_bytes = Self::encode_blob_meta(meta);
            let new_order_key = Self::encode_order_key(meta.order, &hash);
            self.metadata
                .put(&mut wtxn, &hash, &meta_bytes)
                .map_err(|e| StoreError::Other(e.to_string()))?;
            self.eviction_order
                .put(&mut wtxn, &new_order_key, &())
                .map_err(|e| StoreError::Other(e.to_string()))?;
        }

        wtxn.commit()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        Ok(updated)
    }

    pub fn last_accessed_at_sync(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        let rtxn = self
            .env
            .read_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        self.metadata
            .get(&rtxn, hash)
            .map_err(|e| StoreError::Other(e.to_string()))?
            .map(Self::decode_blob_meta)
            .transpose()
            .map(|meta| meta.map(|meta| meta.last_accessed_at))
    }

    pub fn many_last_accessed_at_sync(
        &self,
        hashes: &[Hash],
    ) -> Result<Vec<(Hash, u64)>, StoreError> {
        let rtxn = self
            .env
            .read_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let mut results = Vec::new();
        for hash in hashes {
            let Some(meta) = self
                .metadata
                .get(&rtxn, hash)
                .map_err(|e| StoreError::Other(e.to_string()))?
                .map(Self::decode_blob_meta)
                .transpose()?
            else {
                continue;
            };
            results.push((*hash, meta.last_accessed_at));
        }
        Ok(results)
    }

    /// Sync delete operation (for use in sync contexts).
    pub fn delete_sync(&self, hash: &Hash) -> Result<bool, StoreError> {
        let mut wtxn = self
            .env
            .write_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let external_deletion = self.external_blob_deletion_in_txn(&wtxn, hash)?;
        let (existed, _) = self.delete_blob_in_txn(&mut wtxn, hash)?;
        let mut dead_packs = Vec::new();
        if existed {
            if let Some(ExternalBlobDeletion::PackName(pack_name)) = &external_deletion {
                let mut touched = HashSet::with_capacity(1);
                touched.insert(pack_name.clone());
                let (packs, _) = self.collect_unreferenced_footer_packs_in_txn(&wtxn, &touched);
                dead_packs = packs;
            }
        }

        wtxn.commit()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        if existed {
            if let Some(ExternalBlobDeletion::LooseFile(path)) = external_deletion {
                self.remove_external_blob_file(Some(path));
            }
            for pack_name in &dead_packs {
                let _ = self.remove_external_pack_file(pack_name);
            }
        }

        Ok(existed)
    }

    fn prewarm_hashes_for_delete(&self, sorted_hashes: &[Hash]) -> Result<(), StoreError> {
        if sorted_hashes.len() < 128 {
            return Ok(());
        }
        const PREWARM_SLICE_LEN: usize = 16;
        let workers = (sorted_hashes.len() / PREWARM_SLICE_LEN).clamp(2, 64);
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let next = &next;
            let handles = (0..workers)
                .map(|_| {
                    scope.spawn(move || -> Result<(), StoreError> {
                        let rtxn = self.env.read_txn().map_err(map_heed_error)?;
                        let has_pins = !self.pins.is_empty(&rtxn).map_err(map_heed_error)?;
                        let mut keys = Vec::with_capacity(PREWARM_SLICE_LEN);
                        loop {
                            let start = next.fetch_add(PREWARM_SLICE_LEN, Ordering::Relaxed);
                            if start >= sorted_hashes.len() {
                                break;
                            }
                            let end = (start + PREWARM_SLICE_LEN).min(sorted_hashes.len());
                            keys.clear();
                            keys.extend(sorted_hashes[start..end].iter().map(|h| h.as_slice()));
                            let _ = self
                                .blobs
                                .contains_raw_keys_without_data(&rtxn, &keys)
                                .map_err(map_heed_error)?;
                            let _ = self
                                .metadata
                                .contains_raw_keys_without_data(&rtxn, &keys)
                                .map_err(map_heed_error)?;
                            if has_pins {
                                let _ = self
                                    .pins
                                    .contains_raw_keys_without_data(&rtxn, &keys)
                                    .map_err(map_heed_error)?;
                            }
                        }
                        Ok(())
                    })
                })
                .collect::<Vec<_>>();
            let mut first_err = None;
            for handle in handles {
                if let Err(err) = handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                {
                    first_err.get_or_insert(err);
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
            Ok(())
        })
    }

    /// Delete a batch in one LMDB transaction.
    pub fn delete_many_sync(&self, hashes: &[Hash]) -> Result<usize, StoreError> {
        if hashes.is_empty() {
            return Ok(0);
        }
        let mut sorted_hashes = hashes.to_vec();
        sorted_hashes.sort_unstable();
        sorted_hashes.dedup();
        self.prewarm_hashes_for_delete(&sorted_hashes)?;

        let mut wtxn = self
            .env
            .write_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let has_pins = !self
            .pins
            .is_empty(&wtxn)
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let mut external_paths = Vec::new();
        let mut touched_packs = HashSet::new();
        let mut order_keys = Vec::new();
        let mut deleted = 0usize;
        let mut total_bytes_freed = 0u64;
        let mut pinned_count_freed = 0u64;
        let mut pinned_bytes_freed = 0u64;
        for hash in &sorted_hashes {
            let external_deletion = self.external_blob_deletion_in_txn(&wtxn, hash)?;
            let (existed, bytes_freed, pinned_delta, pinned_bytes_delta, order_key) =
                self.delete_blob_without_totals_in_txn(&mut wtxn, hash, !has_pins, false)?;
            if let Some(order_key) = order_key {
                order_keys.push(order_key);
            }
            if existed {
                deleted += 1;
                total_bytes_freed = total_bytes_freed.saturating_add(bytes_freed);
                pinned_count_freed = pinned_count_freed.saturating_add(pinned_delta);
                pinned_bytes_freed = pinned_bytes_freed.saturating_add(pinned_bytes_delta);
                match external_deletion {
                    Some(ExternalBlobDeletion::LooseFile(path)) => external_paths.push(path),
                    Some(ExternalBlobDeletion::PackName(pack_name)) => {
                        touched_packs.insert(pack_name);
                    }
                    None => {}
                }
            }
        }
        order_keys.sort_unstable();
        for order_key in &order_keys {
            let _ = self
                .eviction_order
                .delete(&mut wtxn, order_key)
                .map_err(|e| StoreError::Other(e.to_string()))?;
        }
        if deleted > 0 {
            self.decrement_totals_in_txn(
                &mut wtxn,
                deleted as u64,
                total_bytes_freed,
                pinned_count_freed,
                pinned_bytes_freed,
            )
            .map_err(|e| StoreError::Other(e.to_string()))?;
        }
        let (dead_packs, saw_legacy_pack) =
            self.collect_unreferenced_footer_packs_in_txn(&wtxn, &touched_packs);
        wtxn.commit()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        for path in external_paths {
            self.remove_external_blob_file(Some(path));
        }
        for pack_name in &dead_packs {
            let _ = self.remove_external_pack_file(pack_name);
        }
        if saw_legacy_pack {
            let _ = self.prune_unreferenced_external_packs();
        }
        Ok(deleted)
    }

    fn pin_sync(&self, hash: &Hash) -> Result<(), StoreError> {
        let mut wtxn = self
            .env
            .write_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let previous = self.read_pin_count(&wtxn, hash)?;
        let count = previous.saturating_add(1);
        let encoded = count.to_be_bytes();
        self.pins
            .put(&mut wtxn, hash, &encoded)
            .map_err(|e| StoreError::Other(e.to_string()))?;
        if previous == 0 {
            if let Some(size) = self.blob_size_in_txn(&wtxn, hash)? {
                self.increment_totals_in_txn(&mut wtxn, 0, 0, 1, size)
                    .map_err(|e| StoreError::Other(e.to_string()))?;
            }
        }
        wtxn.commit()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        Ok(())
    }

    fn unpin_sync(&self, hash: &Hash) -> Result<(), StoreError> {
        let mut wtxn = self
            .env
            .write_txn()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let count = self.read_pin_count(&wtxn, hash)?;
        if count == 1 {
            if let Some(size) = self.blob_size_in_txn(&wtxn, hash)? {
                self.decrement_totals_in_txn(&mut wtxn, 0, 0, 1, size)
                    .map_err(|e| StoreError::Other(e.to_string()))?;
            }
        }
        if count <= 1 {
            let _ = self
                .pins
                .delete(&mut wtxn, hash)
                .map_err(|e| StoreError::Other(e.to_string()))?;
        } else {
            let encoded = (count - 1).to_be_bytes();
            self.pins
                .put(&mut wtxn, hash, &encoded)
                .map_err(|e| StoreError::Other(e.to_string()))?;
        }
        wtxn.commit()
            .map_err(|e| StoreError::Other(e.to_string()))?;
        Ok(())
    }

    fn evict_to_target(&self, current_bytes: u64, target_bytes: u64) -> Result<u64, StoreError> {
        if current_bytes <= target_bytes {
            return Ok(0);
        }

        let totals = self.totals()?;
        let evictable_bytes = totals.total_bytes.saturating_sub(totals.pinned_bytes);
        if evictable_bytes == 0 {
            return Ok(0);
        }

        let mut freed_total = 0u64;
        let mut saw_legacy_pack = false;
        let to_free = (current_bytes - target_bytes).min(evictable_bytes);
        let mut last_seen_key: Option<[u8; ORDER_KEY_BYTES]> = None;
        let mut batch: Vec<([u8; ORDER_KEY_BYTES], Hash)> =
            Vec::with_capacity(EVICTION_BATCH_MAX_ITEMS.min(256));

        while freed_total < to_free {
            batch.clear();
            let remaining_to_free = to_free - freed_total;
            let batch_byte_limit = remaining_to_free.min(EVICTION_BATCH_TARGET_BYTES);
            let mut estimated_bytes = 0u64;
            let mut exhausted = true;
            {
                let after = last_seen_key;
                let rtxn = self
                    .env
                    .read_txn()
                    .map_err(|e| StoreError::Other(e.to_string()))?;
                let has_pins = !self
                    .pins
                    .is_empty(&rtxn)
                    .map_err(|e| StoreError::Other(e.to_string()))?;
                let mut collect = |key: &[u8]| -> Result<bool, StoreError> {
                    let order_key: [u8; ORDER_KEY_BYTES] = key
                        .try_into()
                        .map_err(|_| StoreError::Other("invalid eviction order key".into()))?;
                    last_seen_key = Some(order_key);
                    let hash = Self::decode_hash_from_order_key(&order_key)?;
                    if has_pins && self.read_pin_count(&rtxn, &hash)? > 0 {
                        return Ok(false);
                    }
                    let est_size = self
                        .metadata
                        .get(&rtxn, &hash)
                        .map_err(|e| StoreError::Other(e.to_string()))?
                        .map(Self::decode_blob_meta)
                        .transpose()?
                        .map_or(0, |meta| meta.size);
                    batch.push((order_key, hash));
                    estimated_bytes = estimated_bytes.saturating_add(est_size);
                    Ok(batch.len() >= EVICTION_BATCH_MAX_ITEMS
                        || estimated_bytes >= batch_byte_limit)
                };

                if let Some(after) = after {
                    use std::ops::Bound;
                    let range = (Bound::Excluded(after.as_slice()), Bound::<&[u8]>::Unbounded);
                    for item in self
                        .eviction_order
                        .range(&rtxn, &range)
                        .map_err(|e| StoreError::Other(e.to_string()))?
                    {
                        let (key, _) = item.map_err(|e| StoreError::Other(e.to_string()))?;
                        if collect(key)? {
                            exhausted = false;
                            break;
                        }
                    }
                } else {
                    for item in self
                        .eviction_order
                        .iter(&rtxn)
                        .map_err(|e| StoreError::Other(e.to_string()))?
                    {
                        let (key, _) = item.map_err(|e| StoreError::Other(e.to_string()))?;
                        if collect(key)? {
                            exhausted = false;
                            break;
                        }
                    }
                }
            }

            if batch.is_empty() {
                break;
            }

            let mut sorted_indices: Vec<usize> = (0..batch.len()).collect();
            sorted_indices.sort_unstable_by_key(|&idx| batch[idx].1);
            if batch.len() >= 128 {
                let mut sorted_hashes: Vec<Hash> =
                    sorted_indices.iter().map(|&idx| batch[idx].1).collect();
                sorted_hashes.dedup();
                self.prewarm_hashes_for_delete(&sorted_hashes)?;
            }

            let mut wtxn = self
                .env
                .write_txn()
                .map_err(|e| StoreError::Other(e.to_string()))?;
            let has_pins = !self
                .pins
                .is_empty(&wtxn)
                .map_err(|e| StoreError::Other(e.to_string()))?;
            let mut batch_freed = 0u64;
            let mut deleted_count = 0u64;
            let mut batch_external_paths = Vec::new();
            let mut batch_touched_packs = HashSet::new();
            let mut order_keys_to_delete: Vec<[u8; ORDER_KEY_BYTES]> =
                Vec::with_capacity(batch.len());

            for idx in sorted_indices {
                let (order_key, hash) = batch[idx];
                if has_pins && self.read_pin_count(&wtxn, &hash)? > 0 {
                    continue;
                }

                let external_deletion = self.external_blob_deletion_in_txn(&wtxn, &hash)?;
                let (existed, bytes_freed, _, _, meta_order_key) =
                    self.delete_blob_without_totals_in_txn(&mut wtxn, &hash, true, false)?;
                order_keys_to_delete.push(order_key);
                if let Some(meta_order_key) = meta_order_key {
                    if meta_order_key != order_key {
                        order_keys_to_delete.push(meta_order_key);
                    }
                }
                if !existed {
                    continue;
                }

                deleted_count = deleted_count.saturating_add(1);
                batch_freed = batch_freed.saturating_add(bytes_freed);
                match external_deletion {
                    Some(ExternalBlobDeletion::LooseFile(path)) => batch_external_paths.push(path),
                    Some(ExternalBlobDeletion::PackName(pack_name)) => {
                        batch_touched_packs.insert(pack_name);
                    }
                    None => {}
                }
            }

            order_keys_to_delete.sort_unstable();
            order_keys_to_delete.dedup();
            for order_key in &order_keys_to_delete {
                let _ = self
                    .eviction_order
                    .delete(&mut wtxn, order_key)
                    .map_err(|e| StoreError::Other(e.to_string()))?;
            }
            if deleted_count > 0 {
                self.decrement_totals_in_txn(&mut wtxn, deleted_count, batch_freed, 0, 0)
                    .map_err(|e| StoreError::Other(e.to_string()))?;
            }
            let (batch_dead_packs, batch_saw_legacy) =
                self.collect_unreferenced_footer_packs_in_txn(&wtxn, &batch_touched_packs);
            saw_legacy_pack |= batch_saw_legacy;

            wtxn.commit()
                .map_err(|e| StoreError::Other(e.to_string()))?;
            for path in batch_external_paths {
                self.remove_external_blob_file(Some(path));
            }
            for pack_name in &batch_dead_packs {
                let _ = self.remove_external_pack_file(pack_name);
            }
            if batch_freed > 0 {
                freed_total = freed_total.saturating_add(batch_freed);
            }

            if exhausted {
                break;
            }
        }

        if saw_legacy_pack {
            let _ = self.prune_unreferenced_external_packs();
        }

        Ok(freed_total)
    }

    fn delete_blob_without_totals_in_txn(
        &self,
        wtxn: &mut heed::RwTxn,
        hash: &Hash,
        known_unpinned: bool,
        delete_eviction_order: bool,
    ) -> Result<(bool, u64, u64, u64, Option<[u8; ORDER_KEY_BYTES]>), StoreError> {
        let pin_count = if known_unpinned {
            0
        } else {
            self.read_pin_count(wtxn, hash)?
        };
        let meta = self
            .metadata
            .get(wtxn, hash)
            .map_err(|e| StoreError::Other(e.to_string()))?
            .map(Self::decode_blob_meta)
            .transpose()?;
        let data_len = if meta.is_none() {
            self.blobs
                .get(wtxn, hash)
                .map_err(|e| StoreError::Other(e.to_string()))?
                .map(|data| data.len() as u64)
        } else {
            None
        };

        let existed = self
            .blobs
            .delete(wtxn, hash)
            .map_err(|e| StoreError::Other(e.to_string()))?;
        if meta.is_some() {
            let _ = self
                .metadata
                .delete(wtxn, hash)
                .map_err(|e| StoreError::Other(e.to_string()))?;
        }
        if pin_count > 0 {
            let _ = self
                .pins
                .delete(wtxn, hash)
                .map_err(|e| StoreError::Other(e.to_string()))?;
        }
        let meta_order_key = meta.map(|m| Self::encode_order_key(m.order, hash));
        if delete_eviction_order {
            if let Some(order_key) = meta_order_key.as_ref() {
                let _ = self
                    .eviction_order
                    .delete(wtxn, order_key)
                    .map_err(|e| StoreError::Other(e.to_string()))?;
            }
        }
        let bytes_freed = meta.map(|m| m.size).or(data_len).unwrap_or(0);
        let removed = existed || meta.is_some();
        let pinned_count_delta = if removed && pin_count > 0 { 1 } else { 0 };
        let pinned_bytes_delta = if removed && pin_count > 0 {
            bytes_freed
        } else {
            0
        };
        Ok((
            removed,
            bytes_freed,
            pinned_count_delta,
            pinned_bytes_delta,
            meta_order_key,
        ))
    }

    fn delete_blob_in_txn(
        &self,
        wtxn: &mut heed::RwTxn,
        hash: &Hash,
    ) -> Result<(bool, u64), StoreError> {
        let (removed, bytes_freed, pinned_count_delta, pinned_bytes_delta, _) =
            self.delete_blob_without_totals_in_txn(wtxn, hash, false, true)?;
        if removed {
            self.decrement_totals_in_txn(
                wtxn,
                1,
                bytes_freed,
                pinned_count_delta,
                pinned_bytes_delta,
            )
            .map_err(|e| StoreError::Other(e.to_string()))?;
        }
        Ok((removed, bytes_freed))
    }

    fn blob_size_in_txn(&self, txn: &heed::RoTxn, hash: &Hash) -> Result<Option<u64>, StoreError> {
        if let Some(meta) = self
            .metadata
            .get(txn, hash)
            .map_err(|e| StoreError::Other(e.to_string()))?
            .map(Self::decode_blob_meta)
            .transpose()?
        {
            return Ok(Some(meta.size));
        }

        let Some(value) = self
            .blobs
            .get(txn, hash)
            .map_err(|e| StoreError::Other(e.to_string()))?
        else {
            return Ok(None);
        };
        if self.is_external_blob_ref(hash, value) {
            let config = self.external_blobs.as_ref().ok_or_else(|| {
                StoreError::Other(
                    "external LMDB blob marker found but external blobs are disabled".into(),
                )
            })?;
            let path = Self::external_blob_path_for_config(config, hash);
            return path
                .metadata()
                .map(|metadata| Some(metadata.len()))
                .map_err(StoreError::Io);
        }
        if let Some(pack_ref) = Self::decode_external_pack_ref(value)? {
            return Ok(Some(pack_ref.len));
        }
        Ok(Some(value.len() as u64))
    }

    fn read_pin_count(&self, txn: &heed::RoTxn, hash: &[u8]) -> Result<u32, StoreError> {
        self.pins
            .get(txn, hash)
            .map_err(|e| StoreError::Other(e.to_string()))?
            .map(Self::decode_pin_count)
            .transpose()?
            .map_or(Ok(0), Ok)
    }

    fn read_pin_count_lossy(
        &self,
        txn: &heed::RoTxn,
        hash: &[u8],
    ) -> std::result::Result<u32, HeedError> {
        Ok(self
            .pins
            .get(txn, hash)?
            .and_then(Self::decode_pin_count_lossy)
            .unwrap_or(0))
    }

    pub(crate) fn encode_blob_meta(meta: BlobMeta) -> [u8; BLOB_META_BYTES] {
        let mut encoded = [0u8; BLOB_META_BYTES];
        encoded[..8].copy_from_slice(&meta.order.to_be_bytes());
        encoded[8..16].copy_from_slice(&meta.size.to_be_bytes());
        encoded[16..].copy_from_slice(&meta.last_accessed_at.to_be_bytes());
        encoded
    }

    pub(crate) fn decode_blob_meta(bytes: &[u8]) -> Result<BlobMeta, StoreError> {
        if bytes.len() != LEGACY_BLOB_META_BYTES && bytes.len() != BLOB_META_BYTES {
            return Err(StoreError::Other(format!(
                "invalid blob metadata length: {}",
                bytes.len()
            )));
        }
        Ok(BlobMeta {
            order: Self::decode_order(&bytes[..8])?,
            size: u64::from_be_bytes(
                bytes[8..16]
                    .try_into()
                    .map_err(|_| StoreError::Other("invalid blob size bytes".into()))?,
            ),
            last_accessed_at: if bytes.len() >= BLOB_META_BYTES {
                u64::from_be_bytes(
                    bytes[16..24]
                        .try_into()
                        .map_err(|_| StoreError::Other("invalid blob access time bytes".into()))?,
                )
            } else {
                0
            },
        })
    }

    pub(crate) fn encode_store_totals(totals: StoreTotals) -> [u8; STORE_TOTALS_BYTES] {
        let mut encoded = [0u8; STORE_TOTALS_BYTES];
        encoded[0..8].copy_from_slice(&totals.count.to_be_bytes());
        encoded[8..16].copy_from_slice(&totals.total_bytes.to_be_bytes());
        encoded[16..24].copy_from_slice(&totals.pinned_count.to_be_bytes());
        encoded[24..32].copy_from_slice(&totals.pinned_bytes.to_be_bytes());
        encoded
    }

    fn decode_store_totals(bytes: &[u8]) -> Result<StoreTotals, StoreError> {
        Self::decode_store_totals_lossy(bytes).ok_or_else(|| {
            StoreError::Other(format!("invalid store totals length: {}", bytes.len()))
        })
    }

    fn decode_store_totals_lossy(bytes: &[u8]) -> Option<StoreTotals> {
        if bytes.len() != STORE_TOTALS_BYTES {
            return None;
        }
        Some(StoreTotals {
            count: u64::from_be_bytes(bytes[0..8].try_into().ok()?),
            total_bytes: u64::from_be_bytes(bytes[8..16].try_into().ok()?),
            pinned_count: u64::from_be_bytes(bytes[16..24].try_into().ok()?),
            pinned_bytes: u64::from_be_bytes(bytes[24..32].try_into().ok()?),
        })
    }

    pub(crate) fn encode_next_order(next_order: u64) -> [u8; NEXT_ORDER_BYTES] {
        next_order.to_be_bytes()
    }

    fn decode_next_order(bytes: &[u8]) -> Result<u64, StoreError> {
        Self::decode_next_order_lossy(bytes)
            .ok_or_else(|| StoreError::Other(format!("invalid next order length: {}", bytes.len())))
    }

    fn decode_next_order_lossy(bytes: &[u8]) -> Option<u64> {
        if bytes.len() != NEXT_ORDER_BYTES {
            return None;
        }
        Some(u64::from_be_bytes(bytes.try_into().ok()?))
    }

    pub(crate) fn encode_order_key(order: u64, hash: &Hash) -> [u8; ORDER_KEY_BYTES] {
        let mut key = [0u8; ORDER_KEY_BYTES];
        key[..8].copy_from_slice(&order.to_be_bytes());
        key[8..].copy_from_slice(hash);
        key
    }

    fn decode_order(bytes: &[u8]) -> Result<u64, StoreError> {
        if bytes.len() != 8 {
            return Err(StoreError::Other(format!(
                "invalid order length: {}",
                bytes.len()
            )));
        }
        Ok(u64::from_be_bytes(bytes.try_into().map_err(|_| {
            StoreError::Other("invalid order bytes".into())
        })?))
    }

    fn decode_hash_from_order_key(bytes: &[u8]) -> Result<Hash, StoreError> {
        if bytes.len() != ORDER_KEY_BYTES {
            return Err(StoreError::Other(format!(
                "invalid order key length: {}",
                bytes.len()
            )));
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&bytes[8..]);
        Ok(hash)
    }

    pub(crate) fn decode_pin_count(bytes: &[u8]) -> Result<u32, StoreError> {
        Self::decode_pin_count_lossy(bytes)
            .ok_or_else(|| StoreError::Other(format!("invalid pin count length: {}", bytes.len())))
    }

    fn decode_pin_count_lossy(bytes: &[u8]) -> Option<u32> {
        if bytes.len() != PIN_COUNT_BYTES {
            return None;
        }
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    }

    pub(crate) fn external_blob_ref(hash: &Hash) -> Vec<u8> {
        let mut marker = Vec::with_capacity(EXTERNAL_BLOB_MARKER_PREFIX.len() + hash.len());
        marker.extend_from_slice(EXTERNAL_BLOB_MARKER_PREFIX);
        marker.extend_from_slice(hash);
        marker
    }

    pub(crate) fn external_pack_blob_ref(
        pack_name: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, StoreError> {
        let name_len = u16::try_from(pack_name.len())
            .map_err(|_| StoreError::Other("external pack file name is too long".to_string()))?;
        let mut marker =
            Vec::with_capacity(EXTERNAL_PACK_MARKER_PREFIX.len() + 2 + pack_name.len() + 16);
        marker.extend_from_slice(EXTERNAL_PACK_MARKER_PREFIX);
        marker.extend_from_slice(&name_len.to_be_bytes());
        marker.extend_from_slice(pack_name.as_bytes());
        marker.extend_from_slice(&offset.to_be_bytes());
        marker.extend_from_slice(&len.to_be_bytes());
        Ok(marker)
    }

    pub(crate) fn is_external_blob_ref_value(hash: &Hash, value: &[u8]) -> bool {
        value.len() == EXTERNAL_BLOB_MARKER_PREFIX.len() + hash.len()
            && value.starts_with(EXTERNAL_BLOB_MARKER_PREFIX)
            && &value[EXTERNAL_BLOB_MARKER_PREFIX.len()..] == hash
    }

    fn is_external_blob_ref(&self, hash: &Hash, value: &[u8]) -> bool {
        Self::is_external_blob_ref_value(hash, value)
    }

    pub(crate) fn decode_external_pack_ref(
        value: &[u8],
    ) -> Result<Option<ExternalPackRef>, StoreError> {
        if !value.starts_with(EXTERNAL_PACK_MARKER_PREFIX) {
            return Ok(None);
        }

        let rest = &value[EXTERNAL_PACK_MARKER_PREFIX.len()..];
        if rest.len() < 2 + 8 + 8 {
            return Err(StoreError::Other(
                "invalid external LMDB pack marker length".to_string(),
            ));
        }
        let name_len = u16::from_be_bytes(
            rest[..2]
                .try_into()
                .map_err(|_| StoreError::Other("invalid external pack name length".into()))?,
        ) as usize;
        let expected_len = 2usize.saturating_add(name_len).saturating_add(16);
        if rest.len() != expected_len {
            return Err(StoreError::Other(format!(
                "invalid external LMDB pack marker length: {}",
                value.len()
            )));
        }
        let name_bytes = &rest[2..2 + name_len];
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| StoreError::Other("external pack name is not UTF-8".into()))?;
        if name.len() < 2
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            || name.starts_with('.')
            || name.contains("..")
        {
            return Err(StoreError::Other(
                "external pack name is not a safe relative file name".into(),
            ));
        }
        let offset_start = 2 + name_len;
        let offset = u64::from_be_bytes(
            rest[offset_start..offset_start + 8]
                .try_into()
                .map_err(|_| StoreError::Other("invalid external pack offset".into()))?,
        );
        let len = u64::from_be_bytes(
            rest[offset_start + 8..offset_start + 16]
                .try_into()
                .map_err(|_| StoreError::Other("invalid external pack length".into()))?,
        );
        Ok(Some(ExternalPackRef {
            name: name.to_string(),
            offset,
            len,
        }))
    }

    fn external_blob_path_for_config(config: &ExternalBlobConfig, hash: &Hash) -> PathBuf {
        let hex = to_hex(hash);
        config
            .base_path
            .join(&hex[..2])
            .join(&hex[2..4])
            .join(&hex[4..])
    }

    fn external_blob_path(&self, hash: &Hash) -> Option<PathBuf> {
        self.external_blobs
            .as_ref()
            .map(|config| Self::external_blob_path_for_config(config, hash))
    }

    fn external_pack_path_for_config(config: &ExternalBlobConfig, pack_name: &str) -> PathBuf {
        config
            .base_path
            .join("packs")
            .join(&pack_name[..2])
            .join(pack_name)
    }

    #[cfg(test)]
    fn external_pack_path(&self, pack_ref: &ExternalPackRef) -> Option<PathBuf> {
        self.external_blobs
            .as_ref()
            .map(|config| Self::external_pack_path_for_config(config, &pack_ref.name))
    }

    fn external_pack_name(first_hash: &Hash) -> String {
        let hash_hex = to_hex(first_hash);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let counter = EXTERNAL_PACK_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!(
            "{}-{:032x}-{}-{:016x}.pack",
            &hash_hex[..12],
            nanos,
            std::process::id(),
            counter
        )
    }

    fn write_external_blob(
        &self,
        hash: &Hash,
        data: &[u8],
        config: &ExternalBlobConfig,
    ) -> Result<(), StoreError> {
        #[cfg(unix)]
        if let Some(root) = &config.pinned_root {
            return root.write_blob_guarded(
                &ExternalBlobConfig::relative_blob_path(hash),
                data,
                hash,
                config.sync,
                self.physical_space.as_ref(),
            );
        }
        let path = Self::external_blob_path_for_config(config, hash);
        if path.exists() {
            return Ok(());
        }

        let parent = path
            .parent()
            .ok_or_else(|| StoreError::Other("external blob path has no parent".to_string()))?;
        if let Some(guard) = &self.physical_space {
            guard.create_dir_all(parent)?;
            guard.admit_file(&File::open(parent)?, 0, 1)?;
        } else {
            fs::create_dir_all(parent)?;
        }
        let temp_path = unique_temp_path(&path);
        let written = (|| -> Result<(), StoreError> {
            let mut file = File::options()
                .write(true)
                .create_new(true)
                .open(&temp_path)?;
            if let Some(guard) = &self.physical_space {
                guard.write_all(&mut file, data)?;
            } else {
                file.write_all(data)?;
            }
            if config.sync {
                file.sync_all()?;
            }
            Ok(())
        })();
        if let Err(error) = written {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }

        if let Some(guard) = &self.physical_space {
            if let Err(error) = guard.admit_file(&File::open(parent)?, 0, 1) {
                let _ = fs::remove_file(&temp_path);
                return Err(error.into());
            }
        }
        if let Err(error) = external_file::publish(&temp_path, &path, config.sync) {
            let _ = fs::remove_file(&temp_path);
            return Err(error.into());
        }
        Ok(())
    }

    fn write_external_blob_packs(
        &self,
        entries: &[(usize, Hash, &[u8])],
        config: &ExternalBlobConfig,
        pack_target_bytes: usize,
    ) -> Result<(Vec<(usize, Vec<u8>)>, Vec<String>), StoreError> {
        let mut markers = Vec::with_capacity(entries.len());
        let mut created_packs = Vec::new();
        let mut pack_entries = Vec::new();
        let mut pack_bytes = 0usize;

        let write_result: Result<(), StoreError> = (|| {
            for entry in entries {
                let data_len = entry.2.len();
                let would_exceed_target = !pack_entries.is_empty()
                    && pack_bytes.saturating_add(data_len) > pack_target_bytes;
                if would_exceed_target {
                    let (pack_markers, pack_name) =
                        self.write_external_blob_pack(&pack_entries, config)?;
                    created_packs.push(pack_name);
                    markers.extend(pack_markers);
                    pack_entries.clear();
                    pack_bytes = 0;
                }

                pack_entries.push(*entry);
                pack_bytes = pack_bytes.saturating_add(data_len);
            }

            if !pack_entries.is_empty() {
                let (pack_markers, pack_name) =
                    self.write_external_blob_pack(&pack_entries, config)?;
                created_packs.push(pack_name);
                markers.extend(pack_markers);
            }
            Ok(())
        })();

        if let Err(err) = write_result {
            for pack_name in &created_packs {
                let _ = self.remove_external_pack_file(pack_name);
            }
            return Err(err);
        }

        Ok((markers, created_packs))
    }

    fn write_external_blob_pack(
        &self,
        entries: &[(usize, Hash, &[u8])],
        config: &ExternalBlobConfig,
    ) -> Result<(Vec<(usize, Vec<u8>)>, String), StoreError> {
        if entries.is_empty() {
            return Ok((Vec::new(), String::new()));
        }

        const PACK_WRITE_BUFFER_BYTES: usize = 4 * 1024 * 1024;
        let flush_pack_buffer = |file: &mut File,
                                 buffer: &mut Vec<u8>,
                                 guard: Option<&PhysicalSpaceGuard>|
         -> Result<(), StoreError> {
            if buffer.is_empty() {
                return Ok(());
            }
            if let Some(guard) = guard {
                guard.write_all(file, buffer)?;
            } else {
                file.write_all(buffer).map_err(StoreError::Io)?;
            }
            buffer.clear();
            Ok(())
        };

        let pack_name = Self::external_pack_name(&entries[0].1);
        #[cfg(unix)]
        if let Some(root) = &config.pinned_root {
            let relative = ExternalBlobConfig::relative_pack_path(&pack_name);
            return root.create_file(
                &relative,
                config.sync,
                self.physical_space.as_ref(),
                |file| {
                    let mut markers = Vec::with_capacity(entries.len());
                    let mut footer_entries = Vec::with_capacity(entries.len());
                    let mut offset = 0u64;
                    let total_bytes: usize = entries
                        .iter()
                        .map(|(_, _, data)| data.len())
                        .fold(0usize, usize::saturating_add);
                    let mut write_buf =
                        Vec::with_capacity(total_bytes.min(PACK_WRITE_BUFFER_BYTES));
                    for (index, hash, data) in entries {
                        let len = data.len() as u64;
                        if data.len() >= PACK_WRITE_BUFFER_BYTES {
                            flush_pack_buffer(file, &mut write_buf, self.physical_space.as_ref())?;
                            if let Some(guard) = &self.physical_space {
                                guard.write_all(file, data)?;
                            } else {
                                file.write_all(data).map_err(StoreError::Io)?;
                            }
                        } else {
                            if write_buf.len().saturating_add(data.len()) > PACK_WRITE_BUFFER_BYTES
                            {
                                flush_pack_buffer(
                                    file,
                                    &mut write_buf,
                                    self.physical_space.as_ref(),
                                )?;
                            }
                            write_buf.extend_from_slice(data);
                        }
                        markers.push((
                            *index,
                            Self::external_pack_blob_ref(&pack_name, offset, len)?,
                        ));
                        footer_entries.push(PackFooterEntry {
                            hash: *hash,
                            offset,
                            len,
                        });
                        offset = offset.saturating_add(len);
                    }
                    flush_pack_buffer(file, &mut write_buf, self.physical_space.as_ref())?;
                    let footer = encode_pack_footer(&footer_entries, offset)?;
                    if let Some(guard) = &self.physical_space {
                        guard.write_all(file, &footer)?;
                    } else {
                        file.write_all(&footer).map_err(StoreError::Io)?;
                    }
                    Ok((markers, pack_name.clone()))
                },
            );
        }
        let path = Self::external_pack_path_for_config(config, &pack_name);
        let parent = path
            .parent()
            .ok_or_else(|| StoreError::Other("external pack path has no parent".to_string()))?;
        if let Some(guard) = &self.physical_space {
            guard.create_dir_all(parent)?;
            guard.admit_file(&File::open(parent)?, 0, 1)?;
        } else {
            fs::create_dir_all(parent)?;
        }
        let temp_path = unique_temp_path(&path);
        let mut markers = Vec::with_capacity(entries.len());
        let write_result = (|| -> Result<(), StoreError> {
            let mut file = File::options()
                .write(true)
                .create_new(true)
                .open(&temp_path)?;
            let mut footer_entries = Vec::with_capacity(entries.len());
            let mut offset = 0u64;
            let total_bytes: usize = entries
                .iter()
                .map(|(_, _, data)| data.len())
                .fold(0usize, usize::saturating_add);
            let mut write_buf = Vec::with_capacity(total_bytes.min(PACK_WRITE_BUFFER_BYTES));
            for (index, hash, data) in entries {
                let len = data.len() as u64;
                if data.len() >= PACK_WRITE_BUFFER_BYTES {
                    flush_pack_buffer(&mut file, &mut write_buf, self.physical_space.as_ref())?;
                    if let Some(guard) = &self.physical_space {
                        guard.write_all(&mut file, data)?;
                    } else {
                        file.write_all(data)?;
                    }
                } else {
                    if write_buf.len().saturating_add(data.len()) > PACK_WRITE_BUFFER_BYTES {
                        flush_pack_buffer(&mut file, &mut write_buf, self.physical_space.as_ref())?;
                    }
                    write_buf.extend_from_slice(data);
                }
                markers.push((
                    *index,
                    Self::external_pack_blob_ref(&pack_name, offset, len)?,
                ));
                footer_entries.push(PackFooterEntry {
                    hash: *hash,
                    offset,
                    len,
                });
                offset = offset.saturating_add(len);
            }
            flush_pack_buffer(&mut file, &mut write_buf, self.physical_space.as_ref())?;
            let footer = encode_pack_footer(&footer_entries, offset)?;
            if let Some(guard) = &self.physical_space {
                guard.write_all(&mut file, &footer)?;
            } else {
                file.write_all(&footer)?;
            }
            if config.sync {
                file.sync_all()?;
            }
            Ok(())
        })();

        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
        if let Some(guard) = &self.physical_space {
            if let Err(error) = guard.admit_file(&File::open(parent)?, 0, 1) {
                let _ = fs::remove_file(&temp_path);
                return Err(error.into());
            }
        }
        if let Err(error) = external_file::publish(&temp_path, &path, config.sync) {
            let _ = fs::remove_file(&temp_path);
            return Err(error.into());
        }
        Ok((markers, pack_name))
    }

    fn read_external_blob(
        &self,
        hash: &Hash,
        expected_size: Option<u64>,
    ) -> Result<Vec<u8>, StoreError> {
        let config = self.external_blobs.as_ref().ok_or_else(|| {
            StoreError::Other(
                "external LMDB blob marker found but external blobs are disabled".into(),
            )
        })?;
        let file = config.open_relative(&ExternalBlobConfig::relative_blob_path(hash))?;
        let expected_size = expected_size.ok_or_else(|| {
            StoreError::Other("external LMDB blob is missing size metadata".into())
        })?;
        let actual_size = file.metadata().map_err(StoreError::Io)?.len();
        if actual_size != expected_size {
            return Err(StoreError::Other(
                "external LMDB blob length differs from committed metadata".into(),
            ));
        }
        let capacity = usize::try_from(expected_size)
            .map_err(|_| StoreError::Other("external LMDB blob size exceeds usize".into()))?;
        let mut data = vec![0u8; capacity];
        if capacity > 0 {
            if let Err(error) = read_exact_at_offset(&file, &mut data, 0) {
                if error.kind() == std::io::ErrorKind::UnexpectedEof {
                    return Err(StoreError::Other(
                        "external LMDB blob length differs from committed metadata".into(),
                    ));
                }
                return Err(StoreError::Io(error));
            }
        }
        Ok(data)
    }

    fn read_external_blob_range(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let config = self.external_blobs.as_ref().ok_or_else(|| {
            StoreError::Other(
                "external LMDB blob marker found but external blobs are disabled".into(),
            )
        })?;
        let file = config.open_relative(&ExternalBlobConfig::relative_blob_path(hash))?;
        let len = file.metadata()?.len();
        if len == 0 || start >= len || end_inclusive < start {
            return Ok(Some(Vec::new()));
        }

        let actual_end = end_inclusive.min(len - 1);
        let read_len = actual_end.saturating_sub(start).saturating_add(1);
        let read_len = usize::try_from(read_len)
            .map_err(|_| StoreError::Other("blob range is too large to read".to_string()))?;
        let mut data = vec![0; read_len];
        read_exact_at_offset(&file, &mut data, start)?;
        Ok(Some(data))
    }

    fn read_external_pack_group(
        &self,
        group: &[(usize, ExternalPackRef)],
        scratch: &mut Vec<u8>,
        out: &mut Vec<(usize, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        const PACK_COALESCE_GAP_BYTES: u64 = 128 * 1024;
        const PACK_COALESCE_MAX_SPAN_BYTES: u64 = 4 * 1024 * 1024;

        let Some((_, first_ref)) = group.first() else {
            return Ok(());
        };
        if group.len() == 1 {
            out.push((group[0].0, self.read_external_pack_blob(first_ref)?));
            return Ok(());
        }
        let config = self.external_blobs.as_ref().ok_or_else(|| {
            StoreError::Other(
                "external LMDB pack marker found but external blobs are disabled".into(),
            )
        })?;
        #[cfg(unix)]
        let cached_pack = config.open_pack_cached(&first_ref.name)?;
        #[cfg(unix)]
        let (file_handle, pack_len) = (&cached_pack.file, cached_pack.len);
        #[cfg(not(unix))]
        let owned_file =
            config.open_relative(&ExternalBlobConfig::relative_pack_path(&first_ref.name))?;
        #[cfg(not(unix))]
        let (file_handle, pack_len) = {
            let len = owned_file
                .metadata()
                .map_err(|e| StoreError::Other(format!("stat external pack failed: {e}")))?
                .len();
            (&owned_file, len)
        };

        let mut i = 0usize;
        while i < group.len() {
            let start_offset = group[i].1.offset;
            let mut end_offset = start_offset
                .checked_add(group[i].1.len)
                .ok_or_else(|| StoreError::Other("external pack range overflow".to_string()))?;
            if end_offset > pack_len {
                return Err(StoreError::Other(
                    "external pack blob exceeds pack file length".to_string(),
                ));
            }
            let mut j = i + 1;
            while j < group.len() {
                let next_ref = &group[j].1;
                let next_end = next_ref
                    .offset
                    .checked_add(next_ref.len)
                    .ok_or_else(|| StoreError::Other("external pack range overflow".to_string()))?;
                if next_end > pack_len {
                    return Err(StoreError::Other(
                        "external pack blob exceeds pack file length".to_string(),
                    ));
                }
                let gap = next_ref.offset.saturating_sub(end_offset);
                let merged_end = end_offset.max(next_end);
                if gap <= PACK_COALESCE_GAP_BYTES
                    && merged_end.saturating_sub(start_offset) <= PACK_COALESCE_MAX_SPAN_BYTES
                {
                    end_offset = merged_end;
                    j += 1;
                } else {
                    break;
                }
            }

            if j == i + 1 {
                let read_len = usize::try_from(group[i].1.len).map_err(|_| {
                    StoreError::Other("external pack blob is too large to read".to_string())
                })?;
                let mut data = vec![0u8; read_len];
                read_exact_at_offset(&file_handle, &mut data, start_offset)?;
                out.push((group[i].0, data));
            } else {
                let span_len = usize::try_from(end_offset - start_offset).map_err(|_| {
                    StoreError::Other("external pack coalesced span too large".to_string())
                })?;
                scratch.resize(span_len, 0);
                read_exact_at_offset(&file_handle, &mut scratch[..span_len], start_offset)?;
                for &(idx, ref pack_ref) in &group[i..j] {
                    let rel_start = (pack_ref.offset - start_offset) as usize;
                    let rel_len = usize::try_from(pack_ref.len).map_err(|_| {
                        StoreError::Other("external pack blob is too large to read".to_string())
                    })?;
                    out.push((idx, scratch[rel_start..rel_start + rel_len].to_vec()));
                }
            }
            i = j;
        }
        Ok(())
    }

    fn read_external_pack_blob(&self, pack_ref: &ExternalPackRef) -> Result<Vec<u8>, StoreError> {
        let read_len = usize::try_from(pack_ref.len).map_err(|_| {
            StoreError::Other("external pack blob is too large to read".to_string())
        })?;
        let config = self.external_blobs.as_ref().ok_or_else(|| {
            StoreError::Other(
                "external LMDB pack marker found but external blobs are disabled".into(),
            )
        })?;
        let end = pack_ref
            .offset
            .checked_add(pack_ref.len)
            .ok_or_else(|| StoreError::Other("external pack range overflow".to_string()))?;
        #[cfg(unix)]
        {
            let pack = config.open_pack_cached(&pack_ref.name)?;
            if end > pack.len {
                return Err(StoreError::Other(
                    "external pack blob exceeds pack file length".to_string(),
                ));
            }
            let mut data = vec![0; read_len];
            read_exact_at_offset(&pack.file, &mut data, pack_ref.offset)?;
            return Ok(data);
        }
        #[cfg(not(unix))]
        {
            let file =
                config.open_relative(&ExternalBlobConfig::relative_pack_path(&pack_ref.name))?;
            let file_len = file
                .metadata()
                .map_err(|e| StoreError::Other(format!("stat external pack failed: {e}")))?
                .len();
            if end > file_len {
                return Err(StoreError::Other(
                    "external pack blob exceeds pack file length".to_string(),
                ));
            }
            let mut data = vec![0; read_len];
            read_exact_at_offset(&file, &mut data, pack_ref.offset)?;
            Ok(data)
        }
    }

    fn read_external_pack_range(
        &self,
        pack_ref: &ExternalPackRef,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        if pack_ref.len == 0 || start >= pack_ref.len || end_inclusive < start {
            return Ok(Some(Vec::new()));
        }

        let actual_end = end_inclusive.min(pack_ref.len - 1);
        let read_len = actual_end.saturating_sub(start).saturating_add(1);
        let read_len = usize::try_from(read_len).map_err(|_| {
            StoreError::Other("external pack blob range is too large to read".to_string())
        })?;
        let config = self.external_blobs.as_ref().ok_or_else(|| {
            StoreError::Other(
                "external LMDB pack marker found but external blobs are disabled".into(),
            )
        })?;
        let read_offset = pack_ref
            .offset
            .checked_add(start)
            .ok_or_else(|| StoreError::Other("external pack range overflow".to_string()))?;
        let end = read_offset
            .checked_add(read_len as u64)
            .ok_or_else(|| StoreError::Other("external pack range overflow".to_string()))?;
        #[cfg(unix)]
        {
            let pack = config.open_pack_cached(&pack_ref.name)?;
            if end > pack.len {
                return Err(StoreError::Other(
                    "external pack blob range exceeds pack file length".to_string(),
                ));
            }
            let mut data = vec![0; read_len];
            read_exact_at_offset(&pack.file, &mut data, read_offset)?;
            return Ok(Some(data));
        }
        #[cfg(not(unix))]
        {
            let file =
                config.open_relative(&ExternalBlobConfig::relative_pack_path(&pack_ref.name))?;
            let file_len = file
                .metadata()
                .map_err(|e| StoreError::Other(format!("stat external pack failed: {e}")))?
                .len();
            if end > file_len {
                return Err(StoreError::Other(
                    "external pack blob range exceeds pack file length".to_string(),
                ));
            }
            let mut data = vec![0; read_len];
            read_exact_at_offset(&file, &mut data, read_offset)?;
            Ok(Some(data))
        }
    }

    fn external_blob_deletion_for_value(
        &self,
        hash: &Hash,
        value: &[u8],
    ) -> Result<Option<ExternalBlobDeletion>, StoreError> {
        if self.is_external_blob_ref(hash, value) {
            return Ok(self
                .external_blob_path(hash)
                .map(ExternalBlobDeletion::LooseFile));
        }
        if value.len() <= MAX_EXTERNAL_PACK_MARKER_BYTES {
            if let Some(pack_ref) = Self::decode_external_pack_ref(value)? {
                return Ok(Some(ExternalBlobDeletion::PackName(pack_ref.name)));
            }
        }
        Ok(None)
    }

    fn external_blob_deletion_in_txn(
        &self,
        txn: &heed::RoTxn,
        hash: &Hash,
    ) -> Result<Option<ExternalBlobDeletion>, StoreError> {
        if self.external_blobs.is_none() {
            return Ok(None);
        }
        let Some(value) = self
            .blobs
            .get(txn, hash)
            .map_err(|e| StoreError::Other(e.to_string()))?
        else {
            return Ok(None);
        };
        // Inline blobs that happen to start with the external-pack marker
        // prefix must never prevent deletion or eviction.
        Ok(self
            .external_blob_deletion_for_value(hash, value)
            .unwrap_or(None))
    }

    fn collect_unreferenced_footer_packs_in_txn(
        &self,
        wtxn: &heed::RwTxn,
        touched_packs: &HashSet<String>,
    ) -> (Vec<String>, bool) {
        if touched_packs.is_empty() {
            return (Vec::new(), false);
        }
        let Some(config) = &self.external_blobs else {
            return (Vec::new(), false);
        };
        let mut dead_packs = Vec::new();
        let mut saw_legacy_or_unreadable = false;
        for pack_name in touched_packs {
            let relative = ExternalBlobConfig::relative_pack_path(pack_name);
            let file = match config.open_relative(&relative) {
                Ok(file) => file,
                Err(StoreError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    saw_legacy_or_unreadable = true;
                    continue;
                }
            };
            match pack_footer::read_pack_footer(&file) {
                Ok(Some(entries)) => {
                    let mut still_referenced = false;
                    for entry in entries {
                        match self.blobs.get(wtxn, &entry.hash) {
                            Ok(Some(value))
                                if value.len() <= MAX_EXTERNAL_PACK_MARKER_BYTES
                                    && matches!(
                                        Self::decode_external_pack_ref(value),
                                        Ok(Some(pack_ref)) if pack_ref.name == *pack_name
                                    ) =>
                            {
                                still_referenced = true;
                                break;
                            }
                            Ok(_) => {}
                            Err(_) => {
                                still_referenced = true;
                                break;
                            }
                        }
                    }
                    if !still_referenced {
                        dead_packs.push(pack_name.clone());
                    }
                }
                Ok(None) | Err(_) => {
                    saw_legacy_or_unreadable = true;
                }
            }
        }
        (dead_packs, saw_legacy_or_unreadable)
    }

    /// Inspect on-disk external pack files versus live LMDB blob references.
    pub fn audit_external_packs(&self) -> Result<ExternalPackAudit, StoreError> {
        let mut audit = ExternalPackAudit::default();
        let Some(config) = &self.external_blobs else {
            return Ok(audit);
        };
        let rtxn = self.env.read_txn().map_err(map_heed_error)?;
        let mut live_packs: HashMap<String, u64> = HashMap::new();
        for item in self.blobs.iter(&rtxn).map_err(map_heed_error)? {
            let (key, value) = item.map_err(map_heed_error)?;
            let Ok(hash) = <[u8; 32]>::try_from(key) else {
                continue;
            };
            if self.is_external_blob_ref(&hash, value) {
                audit.loose_external_blobs = audit.loose_external_blobs.saturating_add(1);
            } else if value.len() <= MAX_EXTERNAL_PACK_MARKER_BYTES {
                if let Ok(Some(pack_ref)) = Self::decode_external_pack_ref(value) {
                    audit.packed_blobs = audit.packed_blobs.saturating_add(1);
                    audit.live_pack_referenced_bytes = audit
                        .live_pack_referenced_bytes
                        .saturating_add(pack_ref.len);
                    let entry = live_packs.entry(pack_ref.name).or_insert(0);
                    *entry = entry.saturating_add(pack_ref.len);
                } else {
                    audit.inline_blobs = audit.inline_blobs.saturating_add(1);
                }
            } else {
                audit.inline_blobs = audit.inline_blobs.saturating_add(1);
            }
        }
        drop(rtxn);

        let packs_root = config.base_path.join("packs");
        if !packs_root.is_dir() {
            return Ok(audit);
        }
        for shard_entry in fs::read_dir(&packs_root).map_err(StoreError::Io)? {
            let shard_entry = shard_entry.map_err(StoreError::Io)?;
            let shard_path = shard_entry.path();
            if !shard_path.is_dir() {
                continue;
            }
            for file_entry in fs::read_dir(&shard_path).map_err(StoreError::Io)? {
                let file_entry = file_entry.map_err(StoreError::Io)?;
                let file_path = file_entry.path();
                let Some(name) = file_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !name.ends_with(".pack") {
                    continue;
                }
                let Ok(meta) = file_entry.metadata() else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let file_len = meta.len();
                if live_packs.contains_key(name) {
                    audit.live_pack_files = audit.live_pack_files.saturating_add(1);
                    audit.live_pack_bytes_on_disk =
                        audit.live_pack_bytes_on_disk.saturating_add(file_len);
                } else {
                    audit.unreferenced_pack_files = audit.unreferenced_pack_files.saturating_add(1);
                    audit.unreferenced_pack_bytes =
                        audit.unreferenced_pack_bytes.saturating_add(file_len);
                }
            }
        }
        Ok(audit)
    }

    /// Delete external `.pack` files and leftover `.pack.tmp.*` files that have
    /// zero live LMDB references.
    ///
    /// Safe against concurrent writers: all pack writes execute while holding
    /// the LMDB write transaction and use globally unique filenames. Acquiring
    /// `wtxn` across both the `blobs` scan and directory enumeration guarantees
    /// that no candidate collected here can be in-flight or referenced later.
    pub fn prune_unreferenced_external_packs(
        &self,
    ) -> Result<ExternalPackReclaimReport, StoreError> {
        let mut report = ExternalPackReclaimReport::default();
        let Some(config) = &self.external_blobs else {
            return Ok(report);
        };
        let packs_root = config.base_path.join("packs");
        if !packs_root.is_dir() {
            return Ok(report);
        }

        let wtxn = self.env.write_txn().map_err(map_heed_error)?;
        let mut live_packs = HashSet::<String>::new();
        for item in self.blobs.iter(&wtxn).map_err(map_heed_error)? {
            let (_, value) = item.map_err(map_heed_error)?;
            if value.len() > MAX_EXTERNAL_PACK_MARKER_BYTES {
                continue;
            }
            if let Ok(Some(pack_ref)) = Self::decode_external_pack_ref(value) {
                live_packs.insert(pack_ref.name);
            }
        }

        let mut dead_packs: Vec<(String, u64)> = Vec::new();
        let mut dead_temps: Vec<(PathBuf, PathBuf, u64)> = Vec::new();
        let shards = match fs::read_dir(&packs_root) {
            Ok(shards) => shards,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(report),
            Err(err) => return Err(StoreError::Io(err)),
        };
        for shard_entry in shards {
            let shard_entry = match shard_entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(StoreError::Io(err)),
            };
            let shard_path = shard_entry.path();
            if !shard_path.is_dir() {
                continue;
            }
            let shard_name = shard_entry.file_name();
            let files = match fs::read_dir(&shard_path) {
                Ok(files) => files,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(StoreError::Io(err)),
            };
            for file_entry in files {
                let file_entry = match file_entry {
                    Ok(entry) => entry,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(StoreError::Io(err)),
                };
                let file_name = file_entry.file_name();
                let Some(name) = file_name.to_str() else {
                    continue;
                };
                if name.ends_with(".pack") {
                    if live_packs.contains(name) {
                        continue;
                    }
                    let Ok(meta) = file_entry.metadata() else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    dead_packs.push((name.to_string(), meta.len()));
                } else if name.starts_with('.') && name.contains(".pack.tmp.") {
                    let Ok(meta) = file_entry.metadata() else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    let relative = Path::new("packs").join(&shard_name).join(&file_name);
                    dead_temps.push((relative, file_entry.path(), meta.len()));
                }
            }
        }
        drop(wtxn);

        for (pack_name, file_len) in dead_packs {
            if self.remove_external_pack_file(&pack_name) {
                report.removed_pack_files = report.removed_pack_files.saturating_add(1);
                report.removed_pack_bytes = report.removed_pack_bytes.saturating_add(file_len);
            }
        }
        for (relative, full_path, file_len) in dead_temps {
            let removed = {
                #[cfg(unix)]
                if let Some(root) = &config.pinned_root {
                    matches!(root.remove_file_if_exists(&relative, config.sync), Ok(true))
                } else {
                    fs::remove_file(&full_path).is_ok()
                }
                #[cfg(not(unix))]
                {
                    let _ = relative;
                    fs::remove_file(&full_path).is_ok()
                }
            };
            if removed {
                report.removed_temp_files = report.removed_temp_files.saturating_add(1);
                report.removed_temp_bytes = report.removed_temp_bytes.saturating_add(file_len);
                #[cfg(unix)]
                let is_pinned = config.pinned_root.is_some();
                #[cfg(not(unix))]
                let is_pinned = false;
                if !is_pinned {
                    if let Some(parent) = full_path.parent() {
                        let _ = fs::remove_dir(parent);
                    }
                }
            }
        }

        Ok(report)
    }

    fn remove_external_pack_file(&self, pack_name: &str) -> bool {
        let Some(config) = &self.external_blobs else {
            return false;
        };
        config.evict_pack_fd_cache(pack_name);
        let relative = ExternalBlobConfig::relative_pack_path(pack_name);
        #[cfg(unix)]
        if let Some(root) = &config.pinned_root {
            return matches!(root.remove_file_if_exists(&relative, config.sync), Ok(true));
        }
        let path = Self::external_pack_path_for_config(config, pack_name);
        let removed = fs::remove_file(&path).is_ok();
        if removed {
            if let Some(parent) = path.parent() {
                let _ = fs::remove_dir(parent);
            }
        }
        removed
    }

    fn remove_external_blob_file(&self, path: Option<PathBuf>) {
        if let Some(path) = path {
            #[cfg(unix)]
            if let Some(config) = &self.external_blobs {
                if let Some(root) = &config.pinned_root {
                    if let Ok(relative) = path.strip_prefix(&config.base_path) {
                        let _ = root.remove_file(relative, config.sync);
                        return;
                    }
                }
            }
            let _ = fs::remove_file(path);
        }
    }
}

fn read_exact_at_offset(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        file.read_exact_at(buf, offset)
    }
    #[cfg(not(unix))]
    {
        let mut file = file;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf)
    }
}

fn map_heed_error(error: HeedError) -> StoreError {
    match error {
        HeedError::Io(io_error) => StoreError::Io(io_error),
        other => StoreError::Other(other.to_string()),
    }
}

fn is_map_full_store_error(err: &StoreError) -> bool {
    let message = err.to_string();
    message.contains("MDB_MAP_FULL") || message.contains("MapFull")
}

fn env_bool(name: &str) -> Option<bool> {
    std::env::var(name).ok().and_then(|value| {
        let value = value.trim();
        if value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes") {
            Some(true)
        } else if value == "0"
            || value.eq_ignore_ascii_case("false")
            || value.eq_ignore_ascii_case("no")
        {
            Some(false)
        } else {
            None
        }
    })
}

fn env_flags_from_env() -> EnvFlags {
    env_flags_from_bools(
        env_bool(LMDB_NO_READ_AHEAD_ENV).unwrap_or(false),
        env_bool(LMDB_NO_SYNC_ENV).unwrap_or(false),
        env_bool(LMDB_NO_META_SYNC_ENV).unwrap_or(false),
    )
}

fn env_flags_from_bools(no_read_ahead: bool, no_sync: bool, no_meta_sync: bool) -> EnvFlags {
    let mut flags = EnvFlags::empty();
    if no_read_ahead {
        flags |= EnvFlags::NO_READ_AHEAD;
    }
    if no_sync {
        flags |= EnvFlags::NO_SYNC;
    }
    if no_meta_sync {
        flags |= EnvFlags::NO_META_SYNC;
    }
    flags
}

fn unique_temp_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("blob");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    path.with_file_name(format!(".{file_name}.tmp.{}.{}", std::process::id(), nanos))
}

fn unix_timestamp_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Clone)]
pub struct LmdbStats {
    pub count: usize,
    pub total_bytes: u64,
    pub pinned_count: usize,
    pub pinned_bytes: u64,
}

#[async_trait]
impl Store for LmdbBlobStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.put_sync(hash, &data)
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.put_many_sync(&items)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.get_sync(hash)
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.get_many_sync(hashes)
    }

    async fn get_range(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.get_range_sync(hash, start, end_inclusive)
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        self.blob_size_sync(hash)
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.exists(hash)
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        self.existing_hashes_sync(hashes)
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.delete_sync(hash)
    }

    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        self.delete_many_sync(&hashes)
    }

    fn set_max_bytes(&self, max: u64) {
        self.max_bytes.store(max, Ordering::Relaxed);
    }

    fn max_bytes(&self) -> Option<u64> {
        let max = self.max_bytes.load(Ordering::Relaxed);
        if max > 0 {
            Some(max)
        } else {
            None
        }
    }

    async fn stats(&self) -> StoreStats {
        match self.stats() {
            Ok(stats) => StoreStats {
                count: stats.count as u64,
                bytes: stats.total_bytes,
                pinned_count: stats.pinned_count as u64,
                pinned_bytes: stats.pinned_bytes,
            },
            Err(_) => StoreStats::default(),
        }
    }

    async fn evict_if_needed(&self) -> Result<u64, StoreError> {
        let max = self.max_bytes.load(Ordering::Relaxed);
        if max == 0 {
            return Ok(0);
        }

        let current = self.total_bytes()?;
        let mut freed = if current > max {
            let target = max * 9 / 10;
            self.evict_to_target(current, target)?
        } else {
            0
        };
        let reclaimed = self.prune_unreferenced_external_packs()?;
        freed = freed.saturating_add(reclaimed.total_removed_bytes());
        Ok(freed)
    }

    async fn pin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.pin_sync(hash)
    }

    async fn unpin(&self, hash: &Hash) -> Result<(), StoreError> {
        self.unpin_sync(hash)
    }

    fn pin_count(&self, hash: &Hash) -> u32 {
        let Ok(rtxn) = self.env.read_txn() else {
            return 0;
        };
        self.read_pin_count(&rtxn, hash).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::sha256;
    use heed::EnvOpenOptions;
    #[cfg(unix)]
    use std::path::{Path, PathBuf};
    #[cfg(unix)]
    use std::process::Command;
    #[cfg(target_os = "macos")]
    use std::sync::atomic::AtomicUsize;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Barrier,
    };
    use std::time::Duration;
    use tempfile::TempDir;

    #[cfg(unix)]
    const STALE_READER_HELPER_ENV: &str = "HASHTREE_LMDB_STALE_READER_HELPER";
    #[cfg(unix)]
    const STALE_READER_HELPER_MODE_ENV: &str = "HASHTREE_LMDB_STALE_READER_HELPER_MODE";
    #[cfg(unix)]
    const STALE_READER_DB_PATH_ENV: &str = "HASHTREE_LMDB_STALE_READER_DB_PATH";
    #[cfg(unix)]
    const STALE_READER_MARKER_PATH_ENV: &str = "HASHTREE_LMDB_STALE_READER_MARKER_PATH";
    #[cfg(unix)]
    const TEST_MAX_READERS: u32 = 4;

    #[cfg(target_os = "linux")]
    fn generated_pinned_external_root(
        path: &Path,
    ) -> Result<(File, Arc<PinnedExternalRoot>), StoreError> {
        std::fs::create_dir(path).map_err(StoreError::Io)?;
        let retained = File::open(path).map_err(StoreError::Io)?;
        let config = ExternalBlobConfig {
            base_path: PathBuf::from(format!("/proc/self/fd/{}", retained.as_raw_fd())),
            min_bytes: 1,
            sync: true,
            pack_target_bytes: None,
            pinned_root: None,
            pack_fd_cache: Arc::new(PackFdCache::default()),
        }
        .prepare_runtime()?;
        Ok((
            retained,
            config
                .pinned_root
                .expect("Linux procfd external root is pinned"),
        ))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pinned_external_publication_uses_retained_unnamed_file() -> Result<(), StoreError> {
        let temp = TempDir::new().map_err(StoreError::Io)?;
        let root_path = temp.path().join("external");
        let (_retained, root) = generated_pinned_external_root(&root_path)?;
        let data = b"generated pinned O_TMPFILE publication";
        let hash = sha256(data);
        let relative = Path::new("aa").join("bb").join("blob");

        root.write_blob(&relative, data, &hash, true)?;
        root.write_blob(&relative, data, &hash, true)?;

        assert_eq!(
            std::fs::read(root_path.join(&relative)).map_err(StoreError::Io)?,
            data
        );
        assert!(
            std::fs::read_dir(root_path.join("aa").join("bb"))
                .map_err(StoreError::Io)?
                .all(|entry| {
                    !entry
                        .expect("generated external directory entry")
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".hashtree-external.tmp.")
                }),
            "pinned publication must never expose a mutable named temporary"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pinned_external_intermediate_symlink_cannot_touch_victim() -> Result<(), StoreError> {
        let temp = TempDir::new().map_err(StoreError::Io)?;
        let root_path = temp.path().join("external");
        let victim = temp.path().join("victim");
        std::fs::create_dir(&victim).map_err(StoreError::Io)?;
        let (_retained, root) = generated_pinned_external_root(&root_path)?;
        std::os::unix::fs::symlink(&victim, root_path.join("aa")).map_err(StoreError::Io)?;
        let data = b"generated symlink rejection";
        let hash = sha256(data);

        let error = root
            .write_blob(Path::new("aa/bb/blob"), data, &hash, true)
            .expect_err("pinned external traversal followed an intermediate symlink");
        assert!(
            error.to_string().contains("Too many levels")
                || error.to_string().contains("Not a directory"),
            "unexpected pinned symlink error: {error}"
        );
        assert_eq!(
            std::fs::read_dir(&victim).map_err(StoreError::Io)?.count(),
            0,
            "failed pinned write touched the symlink victim"
        );
        Ok(())
    }

    fn count_files_under(path: &std::path::Path) -> std::io::Result<usize> {
        if !path.exists() {
            return Ok(0);
        }
        let mut count = 0usize;
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                count += count_files_under(&entry.path())?;
            } else if metadata.is_file() {
                count += 1;
            }
        }
        Ok(count)
    }

    fn persisted_next_order(store: &LmdbBlobStore) -> Result<u64, StoreError> {
        let rtxn = store.env.read_txn().map_err(map_heed_error)?;
        LmdbBlobStore::read_next_order(store.stats, &rtxn)?
            .ok_or_else(|| StoreError::Other("missing persisted next_order".to_string()))
    }

    fn metadata_order(store: &LmdbBlobStore, hash: &Hash) -> Result<u64, StoreError> {
        let rtxn = store.env.read_txn().map_err(map_heed_error)?;
        let meta = store
            .metadata
            .get(&rtxn, hash)
            .map_err(map_heed_error)?
            .ok_or_else(|| StoreError::Other("missing blob metadata".to_string()))?;
        LmdbBlobStore::decode_blob_meta(meta).map(|meta| meta.order)
    }

    fn delete_persisted_next_order(store: &LmdbBlobStore) -> Result<(), StoreError> {
        let mut wtxn = store.env.write_txn().map_err(map_heed_error)?;
        store
            .stats
            .delete(&mut wtxn, NEXT_ORDER_KEY)
            .map_err(map_heed_error)?;
        wtxn.commit().map_err(map_heed_error)
    }

    #[cfg(unix)]
    fn run_helper(mode: &str, path: &Path, marker: &Path) {
        let output = Command::new(std::env::current_exe().expect("test binary path"))
            .arg("--ignored")
            .arg("--exact")
            .arg("tests::lmdb_stale_reader_helper")
            .env(STALE_READER_HELPER_ENV, "1")
            .env(STALE_READER_HELPER_MODE_ENV, mode)
            .env(STALE_READER_DB_PATH_ENV, path)
            .env(STALE_READER_MARKER_PATH_ENV, marker)
            .env("RUST_TEST_THREADS", "1")
            .output()
            .expect("spawn stale-reader helper");

        assert!(
            output.status.success(),
            "stale-reader helper failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            marker.exists(),
            "stale-reader helper did not run: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn env_flags_from_bools_enables_bulk_ingest_flags() {
        let flags = env_flags_from_bools(true, true, true);

        assert!(flags.contains(EnvFlags::NO_READ_AHEAD));
        assert!(flags.contains(EnvFlags::NO_SYNC));
        assert!(flags.contains(EnvFlags::NO_META_SYNC));
    }

    #[test]
    fn sequential_migration_reader_enables_kernel_read_ahead() -> Result<(), StoreError> {
        let temp = TempDir::new().map_err(StoreError::Io)?;
        let sparse_path = temp.path().join("sparse");
        let sequential_path = temp.path().join("sequential");
        drop(LmdbBlobStore::new(&sparse_path)?);
        drop(LmdbBlobStore::new(&sequential_path)?);

        let sparse = LmdbBlobReader::open(&sparse_path, None)?;
        let sparse_flags = sparse
            .store
            .env
            .flags()
            .map_err(map_heed_error)?
            .ok_or_else(|| {
                StoreError::Other("sparse reader has no LMDB environment flags".into())
            })?;
        assert!(sparse_flags.contains(EnvFlags::NO_READ_AHEAD));

        let sequential = LmdbBlobReader::open_with_external_read_concurrency_inner(
            &sequential_path,
            None,
            1,
            None,
            true,
        )?;
        let sequential_flags = sequential
            .store
            .env
            .flags()
            .map_err(map_heed_error)?
            .ok_or_else(|| {
                StoreError::Other("sequential reader has no LMDB environment flags".into())
            })?;
        assert!(!sequential_flags.contains(EnvFlags::NO_READ_AHEAD));
        Ok(())
    }

    #[tokio::test]
    async fn test_put_get() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        let data = b"hello lmdb";
        let hash = sha256(data);
        store.put(hash, data.to_vec()).await?;

        assert!(store.has(&hash).await?);
        assert_eq!(store.get(&hash).await?, Some(data.to_vec()));

        Ok(())
    }

    #[test]
    fn external_blob_spill_keeps_large_values_out_of_lmdb() -> Result<(), StoreError> {
        for sync in [false, true] {
            let temp = TempDir::new().unwrap();
            let external_dir = temp.path().join("external");
            let store = LmdbBlobStore::with_map_size_and_settings(
                temp.path().join("blobs"),
                16 * 1024 * 1024,
                EnvFlags::empty(),
                |_| {
                    Some(ExternalBlobConfig {
                        base_path: external_dir.clone(),
                        min_bytes: 8,
                        sync,
                        pack_target_bytes: None,
                        #[cfg(unix)]
                        pinned_root: None,
                        #[cfg(unix)]
                        pack_fd_cache: Arc::new(PackFdCache::default()),
                    })
                },
            )?;

            let small = b"tiny";
            let small_hash = sha256(small);
            assert!(store.put_sync(small_hash, small)?);

            let large = b"large external blob payload";
            let large_hash = sha256(large);
            assert!(store.put_sync(large_hash, large)?);

            assert_eq!(store.get_sync(&small_hash)?, Some(small.to_vec()));
            assert_eq!(store.get_sync(&large_hash)?, Some(large.to_vec()));
            assert_eq!(
                store.get_range_sync(&large_hash, 6, 13)?,
                Some(b"external".to_vec())
            );

            let rtxn = store.env.read_txn().map_err(map_heed_error)?;
            let inline_value = store
                .blobs
                .get(&rtxn, &small_hash)
                .map_err(map_heed_error)?
                .expect("small inline value");
            assert_eq!(inline_value, small);
            let external_value = store
                .blobs
                .get(&rtxn, &large_hash)
                .map_err(map_heed_error)?
                .expect("large marker value");
            assert!(store.is_external_blob_ref(&large_hash, external_value));
            drop(rtxn);

            let external_path = store.external_blob_path(&large_hash).unwrap();
            assert_eq!(std::fs::read(&external_path)?, large);
            let stats = store.stats()?;
            assert_eq!(stats.count, 2);
            assert_eq!(stats.total_bytes, (small.len() + large.len()) as u64);

            assert!(store.delete_sync(&large_hash)?);
            assert!(!external_path.exists());
        }
        Ok(())
    }

    #[test]
    fn external_blob_pack_batches_large_values() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let external_dir = temp.path().join("external");
        let store = LmdbBlobStore::with_map_size_and_settings(
            temp.path().join("blobs"),
            16 * 1024 * 1024,
            EnvFlags::empty(),
            |_| {
                Some(ExternalBlobConfig {
                    base_path: external_dir.clone(),
                    min_bytes: 8,
                    sync: true,
                    pack_target_bytes: Some(1024 * 1024),
                    #[cfg(unix)]
                    pinned_root: None,
                    #[cfg(unix)]
                    pack_fd_cache: Arc::new(PackFdCache::default()),
                })
            },
        )?;

        let first = b"first packed blob payload".to_vec();
        let second = b"second packed blob payload".to_vec();
        let tiny = b"tiny".to_vec();
        let first_hash = sha256(&first);
        let second_hash = sha256(&second);
        let tiny_hash = sha256(&tiny);
        let items = vec![
            (first_hash, first.clone()),
            (tiny_hash, tiny.clone()),
            (second_hash, second.clone()),
        ];

        assert_eq!(store.put_many_sync(&items)?, 3);
        assert_eq!(store.get_sync(&first_hash)?, Some(first.clone()));
        assert_eq!(store.get_sync(&second_hash)?, Some(second.clone()));
        assert_eq!(store.get_sync(&tiny_hash)?, Some(tiny.clone()));
        assert_eq!(
            store.get_range_sync(&second_hash, 7, 12)?,
            Some(b"packed".to_vec())
        );

        let rtxn = store.env.read_txn().map_err(map_heed_error)?;
        let first_value = store
            .blobs
            .get(&rtxn, &first_hash)
            .map_err(map_heed_error)?
            .expect("first pack marker");
        let second_value = store
            .blobs
            .get(&rtxn, &second_hash)
            .map_err(map_heed_error)?
            .expect("second pack marker");
        let tiny_value = store
            .blobs
            .get(&rtxn, &tiny_hash)
            .map_err(map_heed_error)?
            .expect("tiny inline value");
        let first_pack =
            LmdbBlobStore::decode_external_pack_ref(first_value)?.expect("first external pack ref");
        let second_pack = LmdbBlobStore::decode_external_pack_ref(second_value)?
            .expect("second external pack ref");
        assert_eq!(first_pack.name, second_pack.name);
        assert_eq!(tiny_value, tiny.as_slice());
        drop(rtxn);

        let pack_path = store.external_pack_path(&first_pack).unwrap();
        assert!(pack_path.exists());
        let pack_bytes = std::fs::read(&pack_path)?;
        let expected_payload = [first.as_slice(), second.as_slice()].concat();
        assert!(pack_bytes.starts_with(&expected_payload));
        let footer_entries = read_pack_footer_path(&pack_path)?
            .expect("newly written pack must carry self-describing footer");
        assert_eq!(
            footer_entries,
            vec![
                PackFooterEntry {
                    hash: first_hash,
                    offset: 0,
                    len: first.len() as u64,
                },
                PackFooterEntry {
                    hash: second_hash,
                    offset: first.len() as u64,
                    len: second.len() as u64,
                },
            ]
        );
        let pack_count_after_first_write = count_files_under(&external_dir.join("packs"))?;

        assert_eq!(store.put_many_sync(&items)?, 0);
        assert_eq!(
            count_files_under(&external_dir.join("packs"))?,
            pack_count_after_first_write,
            "rewriting an already-present batch must not create orphan external pack files"
        );

        assert!(store.delete_sync(&first_hash)?);
        assert!(pack_path.exists());
        assert_eq!(store.get_sync(&second_hash)?, Some(second));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pack_fd_cache_stays_bounded_and_serves_concurrent_reads() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let external_dir = temp.path().join("external");
        let store = Arc::new(LmdbBlobStore::with_map_size_and_settings(
            temp.path().join("blobs"),
            64 * 1024 * 1024,
            EnvFlags::empty(),
            |_| {
                Some(ExternalBlobConfig::from(ExternalBlobOptions {
                    base_path: external_dir.clone(),
                    min_bytes: 16,
                    sync: false,
                    pack_target_bytes: Some(64),
                }))
            },
        )?);

        // Create > PACK_FD_CACHE_CAPACITY distinct packs (each pack holds 1 x 96-byte blob).
        let total = PACK_FD_CACHE_CAPACITY + 24;
        let items: Vec<(Hash, Vec<u8>)> = (0..total)
            .map(|i| {
                let mut payload = vec![(i % 251) as u8; 96];
                payload[..8].copy_from_slice(&(i as u64).to_le_bytes());
                (sha256(&payload), payload)
            })
            .collect();
        assert_eq!(store.put_many_sync(&items)?, total);

        // Read all items concurrently across 8 threads, verifying both full and range reads.
        let items_ref = &items;
        std::thread::scope(|scope| {
            let handles = (0..8)
                .map(|worker| {
                    let store = Arc::clone(&store);
                    scope.spawn(move || {
                        for (idx, (hash, expected)) in items_ref.iter().enumerate() {
                            if idx % 8 != worker {
                                continue;
                            }
                            assert_eq!(store.get_sync(hash)?, Some(expected.clone()));
                            assert_eq!(
                                store.get_range_sync(hash, 8, 23)?,
                                Some(expected[8..24].to_vec())
                            );
                        }
                        Ok::<_, StoreError>(())
                    })
                })
                .collect::<Vec<_>>();
            for handle in handles {
                handle.join().unwrap()?;
            }
            Ok::<_, StoreError>(())
        })?;

        let cache_len = store
            .external_blobs
            .as_ref()
            .expect("external blobs configured")
            .pack_fd_cache
            .inner
            .lock()
            .unwrap()
            .entries
            .len();
        assert!(
            cache_len > 0 && cache_len <= PACK_FD_CACHE_CAPACITY,
            "pack_fd_cache size {cache_len} must stay within 1..={PACK_FD_CACHE_CAPACITY}"
        );
        Ok(())
    }

    #[test]
    fn terminal_member_audit_rejects_truncated_external_pack() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let external_dir = temp.path().join("external");
        let store = LmdbBlobStore::with_map_size_and_settings(
            temp.path().join("blobs"),
            16 * 1024 * 1024,
            EnvFlags::empty(),
            |_| {
                Some(ExternalBlobConfig {
                    base_path: external_dir,
                    min_bytes: 8,
                    sync: true,
                    pack_target_bytes: Some(1024 * 1024),
                    #[cfg(unix)]
                    pinned_root: None,
                    #[cfg(unix)]
                    pack_fd_cache: Arc::new(PackFdCache::default()),
                })
            },
        )?;
        let first = b"first packed audit body".to_vec();
        let second = b"second packed audit body".to_vec();
        let items = vec![(sha256(&first), first), (sha256(&second), second)];
        assert_eq!(store.put_many_sync(&items)?, 2);
        store.validate_exact_member_state()?;

        let rtxn = store.env.read_txn().map_err(map_heed_error)?;
        let marker = store
            .blobs
            .get(&rtxn, &items[0].0)
            .map_err(map_heed_error)?
            .expect("external pack marker");
        let pack =
            LmdbBlobStore::decode_external_pack_ref(marker)?.expect("decoded external pack marker");
        drop(rtxn);
        let pack_path = store.external_pack_path(&pack).expect("external pack path");
        let payload_end = (items[0].1.len() + items[1].1.len()) as u64;
        std::fs::OpenOptions::new()
            .write(true)
            .open(pack_path)?
            .set_len(payload_end - 1)?;

        let error = store
            .validate_exact_member_state()
            .expect_err("truncated external pack must fail physical audit");
        assert!(error.to_string().contains("exceeds physical pack size"));
        Ok(())
    }

    #[tokio::test]
    async fn test_delete() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        let data = b"delete me";
        let hash = sha256(data);
        store.put(hash, data.to_vec()).await?;
        assert!(store.has(&hash).await?);

        assert!(store.delete(&hash).await?);
        assert!(!store.has(&hash).await?);
        assert!(!store.delete(&hash).await?);

        Ok(())
    }

    #[test]
    fn batch_delete_removes_unique_hashes_in_one_operation() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;
        let first = sha256(b"batch-delete-first");
        let second = sha256(b"batch-delete-second");
        let retained = sha256(b"batch-delete-retained");
        store.put_sync(first, b"batch-delete-first")?;
        store.put_sync(second, b"batch-delete-second")?;
        store.put_sync(retained, b"batch-delete-retained")?;

        assert_eq!(store.delete_many_sync(&[first, second, first])?, 2);
        assert!(!store.exists(&first)?);
        assert!(!store.exists(&second)?);
        assert!(store.exists(&retained)?);
        assert_eq!(store.stats()?.count, 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_list() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        let d1 = b"one";
        let d2 = b"two";
        let d3 = b"three";
        let h1 = sha256(d1);
        let h2 = sha256(d2);
        let h3 = sha256(d3);

        store.put(h1, d1.to_vec()).await?;
        store.put(h2, d2.to_vec()).await?;
        store.put(h3, d3.to_vec()).await?;

        let hashes = store.list()?;
        assert_eq!(hashes.len(), 3);
        assert!(hashes.contains(&h1));
        assert!(hashes.contains(&h2));
        assert!(hashes.contains(&h3));

        Ok(())
    }

    #[test]
    fn scan_hashes_after_is_bounded_ordered_and_resumable() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;
        for index in 0..11 {
            let data = format!("cursor blob {index:02}").into_bytes();
            store.put_sync(sha256(&data), &data)?;
        }
        let mut expected = store.list()?;
        expected.sort_unstable();

        let mut actual = Vec::new();
        let mut cursor = None;
        loop {
            let page = store.scan_hashes_after(cursor, 3)?;
            assert!(page.len() <= 3);
            if page.is_empty() {
                break;
            }
            cursor = page.last().copied();
            actual.extend(page);
        }
        assert_eq!(actual, expected);
        assert!(store.scan_hashes_after(cursor, 0)?.is_empty());
        Ok(())
    }

    #[test]
    fn existing_hashes_in_sorted_candidates_marks_present_hashes() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        let h1 = sha256(b"range present one");
        let h2 = sha256(b"range present two");
        let missing = sha256(b"range missing");
        store.put_sync(h1, b"range present one")?;
        store.put_sync(h2, b"range present two")?;

        let mut candidates = vec![missing, h2, h1, h1];
        candidates.sort_unstable();
        let existing = store.existing_hashes_in_sorted_candidates(&candidates)?;

        assert_eq!(existing.len(), candidates.len());
        for (hash, exists) in candidates.iter().zip(existing) {
            assert_eq!(exists, *hash == h1 || *hash == h2);
        }

        Ok(())
    }

    #[test]
    fn exact_blob_key_candidates_allow_sparse_overlap_and_require_strict_order(
    ) -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;
        let mut entries = [
            b"raw key one".as_slice(),
            b"raw key two".as_slice(),
            b"raw key three".as_slice(),
        ]
        .map(|data| (sha256(data), data));
        entries.sort_unstable_by_key(|(hash, _)| *hash);
        for (hash, data) in entries {
            store.put_sync(hash, data)?;
        }
        let hashes = entries.map(|(hash, _)| hash);

        assert_eq!(
            store.existing_blob_keys_in_sorted_candidates(&[hashes[0], hashes[2]])?,
            vec![true, true],
            "already-covered raw keys may occur between new audit candidates"
        );
        assert!(store.blob_keys_match_bounded_raw_range(&[hashes[0], hashes[2]], hashes[2], 3,)?);
        assert!(
            !store.blob_keys_match_bounded_raw_range(&[hashes[0], hashes[2]], hashes[2], 2,)?,
            "the proof must not scan beyond the checkpoint key count"
        );
        let error = store
            .existing_blob_keys_in_sorted_candidates(&[hashes[0], hashes[0]])
            .expect_err("duplicate candidates must fail closed");
        assert!(error.to_string().contains("unique and strictly sorted"));
        Ok(())
    }

    #[test]
    fn generated_partial_metadata_source_scans_and_audits_every_raw_blob_row(
    ) -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("blobs");
        let external_dir = temp.path().join("external");
        let legacy_data = b"generated legacy loose external blob without metadata";
        let legacy_hash = sha256(legacy_data);
        let new_data = b"new inline";
        let new_hash = sha256(new_data);

        let store = LmdbBlobStore::with_map_size_and_settings(
            &path,
            16 * 1024 * 1024,
            EnvFlags::empty(),
            |_| {
                Some(ExternalBlobConfig {
                    base_path: external_dir.clone(),
                    min_bytes: 16,
                    sync: true,
                    pack_target_bytes: None,
                    #[cfg(unix)]
                    pinned_root: None,
                    #[cfg(unix)]
                    pack_fd_cache: Arc::new(PackFdCache::default()),
                })
            },
        )?;
        store.put_sync(legacy_hash, legacy_data)?;
        let mut wtxn = store.env.write_txn().map_err(map_heed_error)?;
        store
            .metadata
            .delete(&mut wtxn, &legacy_hash)
            .map_err(map_heed_error)?;
        wtxn.commit().map_err(map_heed_error)?;
        store.put_sync(new_hash, new_data)?;
        store.force_sync()?;
        drop(store);

        let mixed_reader = LmdbBlobReader::open(
            &path,
            Some(ExternalBlobOptions {
                base_path: external_dir,
                min_bytes: 1,
                sync: true,
                pack_target_bytes: None,
            }),
        )?;
        let mut expected = vec![legacy_hash, new_hash];
        expected.sort_unstable();
        assert_eq!(mixed_reader.scan_hashes_after(None, 8)?, expected);
        let audit = mixed_reader.validate_terminal_migration_keyset()?;
        assert_eq!(audit.blob_entries, 2);
        assert_eq!(audit.metadata_entries, 1);
        assert_eq!(audit.blob_only_entries, 1);
        assert!(!audit.legacy_blob_only);
        assert_eq!(audit.inline_entries, 1);
        assert_eq!(audit.loose_external_entries, 1);
        assert_eq!(audit.packed_external_entries, 0);
        let mut cursor = None;
        let mut evidence = Vec::new();
        loop {
            let source = crate::migration::audit_lmdb_source_batch_with_max_buffer_bytes(
                &mixed_reader,
                cursor,
                1,
                1024 * 1024,
            )?;
            if source.source_exhausted {
                break;
            }
            assert_eq!(source.scanned, 1);
            assert_eq!(source.verified, 1);
            cursor = source.last_hash;
            evidence.extend(source.verified_source_entries);
        }
        assert_eq!(
            evidence.iter().map(|(hash, _)| *hash).collect::<Vec<_>>(),
            expected
        );

        let pool = PoolStore::open(temp.path().join("pool"), PoolStoreConfig::default())?;
        pool.add_member(PoolMemberConfig::new(
            temp.path().join("pool-member"),
            16 * 1024 * 1024,
        ))?;
        let union = evidence
            .iter()
            .map(|(hash, size)| (*hash, *size, 0usize))
            .collect::<Vec<_>>();
        let migrated =
            crate::migration::reconcile_lmdb_source_union_page_with_max_buffer_bytes_and_authorizer(
                &[&mixed_reader],
                &pool,
                &union,
                1024 * 1024,
                &mut |_, _| Ok(()),
            )?;
        assert_eq!(migrated.scanned, 2);
        assert_eq!(migrated.verified, 2);
        assert_eq!(migrated.inserted, 2);
        assert_eq!(pool.get_sync(&legacy_hash)?, Some(legacy_data.to_vec()));
        assert_eq!(pool.get_sync(&new_hash)?, Some(new_data.to_vec()));
        Ok(())
    }

    #[test]
    fn generated_metadata_without_raw_blob_row_is_rejected() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("blobs");
        let data = b"generated metadata-only row";
        let hash = sha256(data);
        let store = LmdbBlobStore::new(&path)?;
        store.put_sync(hash, data)?;
        let mut wtxn = store.env.write_txn().map_err(map_heed_error)?;
        store
            .blobs
            .delete(&mut wtxn, &hash)
            .map_err(map_heed_error)?;
        wtxn.commit().map_err(map_heed_error)?;
        store.force_sync()?;
        drop(store);

        let reader = LmdbBlobReader::open(&path, None)?;
        assert_eq!(
            reader.existing_hashes_in_sorted_candidates(&[hash])?,
            vec![true],
            "the legacy metadata-or-blob helper demonstrates why it cannot prove raw keys"
        );
        assert_eq!(
            reader.existing_blob_keys_in_sorted_candidates(&[hash])?,
            vec![false],
            "metadata-only rows must not satisfy exact raw source membership"
        );
        assert!(reader.scan_hashes_from(hash, 1)?.is_empty());
        let error = reader
            .validate_terminal_migration_keyset()
            .expect_err("metadata without a raw blob row must withhold completion");
        assert!(error.to_string().contains("has no raw blob row"));
        Ok(())
    }

    #[test]
    fn key_only_reconciliation_never_reads_an_already_stored_source_value() -> Result<(), StoreError>
    {
        let temp = TempDir::new().unwrap();
        let source_path = temp.path().join("source");
        let valid = vec![0x42; 128 * 1024];
        let hash = sha256(&valid);
        let source = LmdbBlobStore::new(&source_path)?;
        source.put_sync(hash, &valid)?;

        // Keep the authoritative content-addressed source key but corrupt its
        // value at equal length. A reconciliation that touches the source
        // value must fail; the key-only Stored path must not.
        let corrupt = vec![0xa5; valid.len()];
        let mut wtxn = source.env.write_txn().map_err(map_heed_error)?;
        source
            .blobs
            .put(&mut wtxn, &hash, &corrupt)
            .map_err(map_heed_error)?;
        wtxn.commit().map_err(map_heed_error)?;
        source.force_sync()?;
        drop(source);
        let source = LmdbBlobReader::open(&source_path, None)?;

        let pool = PoolStore::open(temp.path().join("pool"), PoolStoreConfig::default())?;
        pool.add_member(PoolMemberConfig::new(
            temp.path().join("pool-member"),
            16 * 1024 * 1024,
        ))?;
        assert!(pool.put_sync(hash, &valid)?);
        pool.force_sync()?;

        let batch =
            crate::migration::reconcile_lmdb_source_batch_with_max_buffer_bytes_and_authorizer(
                &source,
                &pool,
                None,
                1,
                1024 * 1024,
                &mut |_, _| Ok(()),
            )?;
        assert_eq!(batch.scanned, 1);
        assert_eq!(batch.already_present, 1);
        assert_eq!(batch.verified, 0);
        assert_eq!(batch.source_read_groups, 0);
        assert_eq!(batch.source_entries, vec![(hash, valid.len() as u64)]);
        assert_eq!(pool.get_sync(&hash)?, Some(valid));
        Ok(())
    }

    #[test]
    fn key_only_reconciliation_still_hashes_a_missing_target_source_body() -> Result<(), StoreError>
    {
        let temp = TempDir::new().unwrap();
        let source_path = temp.path().join("source");
        let valid = b"a missing target must be recovered from verified source bytes";
        let hash = sha256(valid);
        let source = LmdbBlobStore::new(&source_path)?;
        source.put_sync(hash, valid)?;
        let corrupt = vec![0x3c; valid.len()];
        let mut wtxn = source.env.write_txn().map_err(map_heed_error)?;
        source
            .blobs
            .put(&mut wtxn, &hash, &corrupt)
            .map_err(map_heed_error)?;
        wtxn.commit().map_err(map_heed_error)?;
        source.force_sync()?;
        drop(source);
        let source = LmdbBlobReader::open(&source_path, None)?;

        let pool = PoolStore::open(temp.path().join("pool"), PoolStoreConfig::default())?;
        pool.add_member(PoolMemberConfig::new(
            temp.path().join("pool-member"),
            16 * 1024 * 1024,
        ))?;
        let error =
            crate::migration::reconcile_lmdb_source_batch_with_max_buffer_bytes_and_authorizer(
                &source,
                &pool,
                None,
                1,
                1024 * 1024,
                &mut |_, _| Ok(()),
            )
            .expect_err("missing target must not accept corrupt source bytes");
        assert!(error
            .to_string()
            .contains("differs from its content-addressed key"));
        assert_eq!(pool.get_sync(&hash)?, None);
        Ok(())
    }

    #[test]
    fn terminal_source_key_audit_is_streaming_and_order_bound() -> Result<(), StoreError> {
        let mut hashes = vec![
            sha256(b"terminal source key one"),
            sha256(b"terminal source key two"),
            sha256(b"terminal source key three"),
        ];
        hashes.sort_unstable();
        let mut paged = LmdbSourceKeyAuditBuilder::new();
        paged.append_sorted(&hashes[..1])?;
        paged.append_sorted(&hashes[1..])?;
        let paged = paged.finish();

        let mut single = LmdbSourceKeyAuditBuilder::new();
        single.append_sorted(&hashes)?;
        assert_eq!(paged, single.finish());
        assert_eq!(paged.blob_entries, 3);

        let mut invalid = LmdbSourceKeyAuditBuilder::new();
        invalid.append_sorted(&hashes[1..])?;
        assert!(invalid
            .append_sorted(&hashes[..1])
            .expect_err("global key order must be strict")
            .to_string()
            .contains("globally unique"));
        Ok(())
    }

    #[tokio::test]
    async fn test_blob_last_accessed_persists_and_updates_eviction_order() -> Result<(), StoreError>
    {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        let first = sha256(b"first");
        let second = sha256(b"second");
        store.put(first, b"first".to_vec()).await?;
        store.put(second, b"second".to_vec()).await?;

        assert!(store.last_accessed_at_sync(&first)?.unwrap_or(0) > 0);
        let access_time = unix_timestamp_now().saturating_add(1000);
        store.touch_accessed_sync(&first, access_time)?;

        assert_eq!(store.last_accessed_at_sync(&first)?, Some(access_time));
        assert!(store.delete_sync(&first)?);
        assert!(store.exists(&second)?);

        Ok(())
    }

    #[test]
    fn duplicate_put_is_noop_and_preserves_blob_last_accessed() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        let data = b"already here";
        let hash = sha256(data);
        assert!(store.put_sync(hash, data)?);
        let accessed = store.last_accessed_at_sync(&hash)?;
        let next_order = persisted_next_order(&store)?;

        assert!(!store.put_sync(hash, data)?);
        assert_eq!(store.last_accessed_at_sync(&hash)?, accessed);
        assert_eq!(persisted_next_order(&store)?, next_order);

        let stats = store.stats()?;
        assert_eq!(stats.count, 1);
        assert_eq!(stats.total_bytes, data.len() as u64);

        Ok(())
    }

    #[test]
    fn next_order_persists_across_reopen_and_counts_only_new_blobs() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("blobs");
        let first = sha256(b"order first");
        let second = sha256(b"order second");
        let third = sha256(b"order third");

        {
            let store = LmdbBlobStore::new(&path)?;
            assert!(store.put_sync(first, b"order first")?);
            assert!(store.put_sync(second, b"order second")?);
            assert_eq!(metadata_order(&store, &first)?, 0);
            assert_eq!(metadata_order(&store, &second)?, 1);
            assert_eq!(persisted_next_order(&store)?, 2);

            assert!(!store.put_sync(first, b"order first")?);
            assert_eq!(
                store.put_many_sync(&[(second, b"order second".to_vec())])?,
                0
            );
            assert_eq!(persisted_next_order(&store)?, 2);
        }

        let reopened = LmdbBlobStore::new(&path)?;
        assert_eq!(persisted_next_order(&reopened)?, 2);
        assert!(reopened.put_sync(third, b"order third")?);
        assert_eq!(metadata_order(&reopened, &third)?, 2);
        assert_eq!(persisted_next_order(&reopened)?, 3);

        Ok(())
    }

    #[test]
    fn legacy_store_without_next_order_seeds_high_counter_without_tail_scan(
    ) -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("blobs");
        let existing = sha256(b"legacy existing");
        let new = sha256(b"legacy new");

        {
            let store = LmdbBlobStore::new(&path)?;
            assert!(store.put_sync(existing, b"legacy existing")?);
            delete_persisted_next_order(&store)?;
        }

        let reopened = LmdbBlobStore::new(&path)?;
        let migrated_next_order = persisted_next_order(&reopened)?;
        assert!(migrated_next_order >= NEXT_ORDER_MIGRATION_FLOOR);
        assert!(reopened.put_sync(new, b"legacy new")?);
        assert_eq!(metadata_order(&reopened, &new)?, migrated_next_order);
        assert_eq!(
            persisted_next_order(&reopened)?,
            migrated_next_order.saturating_add(1)
        );

        Ok(())
    }

    #[test]
    fn put_many_report_counts_only_new_hashes_and_bytes() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        let existing = b"existing";
        let existing_hash = sha256(existing);
        assert!(store.put_sync(existing_hash, existing)?);

        let new_one = b"new one";
        let new_two = b"new two";
        let new_one_hash = sha256(new_one);
        let new_two_hash = sha256(new_two);
        let items = vec![
            (existing_hash, existing.to_vec()),
            (new_one_hash, new_one.to_vec()),
            (new_one_hash, new_one.to_vec()),
            (new_two_hash, new_two.to_vec()),
        ];

        let report = store.put_many_report_sync(&items)?;

        assert_eq!(report.total, 4);
        assert_eq!(report.inserted, 2);
        assert_eq!(
            report.inserted_bytes,
            (new_one.len() + new_two.len()) as u64
        );
        assert_eq!(report.inserted_hashes, vec![new_one_hash, new_two_hash]);
        assert_eq!(store.put_many_sync(&items)?, 0);
        assert_eq!(
            store.stats()?.total_bytes,
            (existing.len() + new_one.len() + new_two.len()) as u64
        );

        Ok(())
    }

    #[test]
    fn put_many_report_chunks_large_inline_batch_and_preserves_order_and_pins(
    ) -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        let existing = b"chunked existing blob".to_vec();
        let existing_hash = sha256(&existing);
        assert!(store.put_sync(existing_hash, &existing)?);
        store.pin_sync(&existing_hash)?;

        let mut items = Vec::with_capacity(4302);
        let mut expected_new_hashes = Vec::with_capacity(4300);
        let mut expected_bytes = 0u64;
        items.push((existing_hash, existing.clone()));
        for i in 0..4300u32 {
            let data = format!("chunked-inline-blob-{i:04}").into_bytes();
            let hash = sha256(&data);
            expected_bytes += data.len() as u64;
            expected_new_hashes.push(hash);
            items.push((hash, data));
            if i == 10 {
                // Duplicate within the same large batch must be counted once.
                let dup = format!("chunked-inline-blob-{i:04}").into_bytes();
                items.push((hash, dup));
            }
        }

        let report = store.put_many_report_sync(&items)?;
        assert_eq!(report.total, items.len());
        assert_eq!(report.inserted, 4300);
        assert_eq!(report.inserted_bytes, expected_bytes);
        assert_eq!(report.inserted_hashes, expected_new_hashes);
        assert_eq!(store.put_many_sync(&items)?, 0);
        assert_eq!(
            store.get_sync(&expected_new_hashes[4299])?.as_deref(),
            Some(b"chunked-inline-blob-4299".as_slice())
        );

        Ok(())
    }

    fn assert_unbounded_map_full_preserves_history(batch_write: bool) -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::with_exact_map_size_and_external_blob_options(
            temp.path().join("blobs"),
            512 * 1024,
            None,
        )?;
        assert!(store.max_bytes().is_none());
        let mut retained = Vec::new();
        let mut exhausted = false;
        for batch in 0..128u64 {
            let items = (0..1usize)
                .map(|offset| {
                    let mut bytes = vec![0x5a; 16 * 1024];
                    let sequence = batch + offset as u64;
                    bytes[..8].copy_from_slice(&sequence.to_le_bytes());
                    (sha256(&bytes), bytes)
                })
                .collect::<Vec<_>>();
            let result = if !batch_write {
                store.put_sync(items[0].0, &items[0].1).map(usize::from)
            } else {
                store.put_many_sync(&items)
            };
            match result {
                Ok(_) => retained.extend(items),
                Err(error) => {
                    assert!(is_map_full_store_error(&error), "unexpected error: {error}");
                    exhausted = true;
                    break;
                }
            }
        }
        assert!(!retained.is_empty());
        for (hash, bytes) in &retained {
            assert!(
                store.get_sync(hash)?.as_deref() == Some(bytes.as_slice()),
                "map pressure deleted previously committed history"
            );
        }
        assert!(
            exhausted,
            "bounded map must reject a write instead of evicting archive history"
        );
        assert_eq!(store.stats()?.count, retained.len());
        Ok(())
    }

    #[test]
    fn unbounded_single_write_map_full_preserves_history() -> Result<(), StoreError> {
        assert_unbounded_map_full_preserves_history(false)
    }

    #[test]
    fn unbounded_batch_write_map_full_preserves_history() -> Result<(), StoreError> {
        assert_unbounded_map_full_preserves_history(true)
    }

    #[test]
    fn duplicate_heavy_batch_does_not_evict_by_candidate_bytes() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;
        store.set_max_bytes(35);

        let first = [1u8; 10];
        let second = [2u8; 10];
        let third = [3u8; 10];
        let new = [4u8; 5];
        let first_hash = sha256(&first);
        let second_hash = sha256(&second);
        let third_hash = sha256(&third);
        let new_hash = sha256(&new);
        assert!(store.put_sync(first_hash, &first)?);
        assert!(store.put_sync(second_hash, &second)?);
        assert!(store.put_sync(third_hash, &third)?);
        assert_eq!(store.stats()?.total_bytes, 30);

        let report = store.put_many_report_sync(&[
            (first_hash, first.to_vec()),
            (second_hash, second.to_vec()),
            (new_hash, new.to_vec()),
        ])?;

        assert_eq!(report.inserted, 1);
        assert_eq!(report.inserted_bytes, 5);
        assert_eq!(store.stats()?.total_bytes, 35);
        assert!(store.exists(&first_hash)?);
        assert!(store.exists(&second_hash)?);
        assert!(store.exists(&third_hash)?);
        assert!(store.exists(&new_hash)?);

        Ok(())
    }

    #[test]
    fn test_decodes_legacy_blob_metadata_without_access_time() -> Result<(), StoreError> {
        let mut encoded = [0u8; LEGACY_BLOB_META_BYTES];
        encoded[..8].copy_from_slice(&7u64.to_be_bytes());
        encoded[8..].copy_from_slice(&42u64.to_be_bytes());

        let meta = LmdbBlobStore::decode_blob_meta(&encoded)?;

        assert_eq!(meta.order, 7);
        assert_eq!(meta.size, 42);
        assert_eq!(meta.last_accessed_at, 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_stats() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        let d1 = b"hello";
        let d2 = b"world";
        store.put(sha256(d1), d1.to_vec()).await?;
        store.put(sha256(d2), d2.to_vec()).await?;

        let stats = store.stats()?;
        assert_eq!(stats.count, 2);
        assert_eq!(stats.total_bytes, 10);

        Ok(())
    }

    #[tokio::test]
    async fn test_stats_persist_across_reopen_and_mutations() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("blobs");
        let h1 = sha256(b"hello");
        let h2 = sha256(b"world!");
        let h3 = sha256(b"prepin");

        {
            let store = LmdbBlobStore::new(&path)?;
            store.put(h1, b"hello".to_vec()).await?;
            store.put(h2, b"world!".to_vec()).await?;
            store.pin(&h1).await?;
            store.pin(&h3).await?;
            store.put(h3, b"prepin".to_vec()).await?;

            let stats = store.stats()?;
            assert_eq!(stats.count, 3);
            assert_eq!(stats.total_bytes, 17);
            assert_eq!(stats.pinned_count, 2);
            assert_eq!(stats.pinned_bytes, 11);
        }

        {
            let reopened = LmdbBlobStore::new(&path)?;
            let stats = reopened.stats()?;
            assert_eq!(stats.count, 3);
            assert_eq!(stats.total_bytes, 17);
            assert_eq!(stats.pinned_count, 2);
            assert_eq!(stats.pinned_bytes, 11);

            assert!(reopened.delete(&h1).await?);
            let stats = reopened.stats()?;
            assert_eq!(stats.count, 2);
            assert_eq!(stats.total_bytes, 12);
            assert_eq!(stats.pinned_count, 1);
            assert_eq!(stats.pinned_bytes, 6);
        }

        let reopened = LmdbBlobStore::new(&path)?;
        let stats = reopened.stats()?;
        assert_eq!(stats.count, 2);
        assert_eq!(stats.total_bytes, 12);
        assert_eq!(stats.pinned_count, 1);
        assert_eq!(stats.pinned_bytes, 6);

        Ok(())
    }

    #[tokio::test]
    async fn test_deduplication() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        let data = b"same";
        let hash = sha256(data);
        assert!(store.put(hash, data.to_vec()).await?); // Returns true (newly stored)
        assert!(!store.put(hash, data.to_vec()).await?); // Returns false (already existed)

        assert_eq!(store.list()?.len(), 1);

        Ok(())
    }

    #[tokio::test]
    async fn test_max_bytes() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;

        assert!(store.max_bytes().is_none());

        store.set_max_bytes(1000);
        assert_eq!(store.max_bytes(), Some(1000));

        store.set_max_bytes(0);
        assert!(store.max_bytes().is_none());

        Ok(())
    }

    #[test]
    fn test_with_max_bytes_expands_lmdb_map_size() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let requested = (DEFAULT_MAP_SIZE as u64) + 64 * 1024 * 1024;
        let store = LmdbBlobStore::with_max_bytes(temp.path().join("blobs"), requested)?;

        assert!(
            store.map_size_bytes() as u64 >= requested,
            "expected LMDB map to grow to at least {requested} bytes, got {}",
            store.map_size_bytes()
        );
        assert_eq!(store.max_bytes(), Some(requested));

        Ok(())
    }

    #[tokio::test]
    async fn test_eviction_over_limit() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;
        store.set_max_bytes(25);

        let h1 = sha256(b"aaaaaaaaaa");
        let h2 = sha256(b"bbbbbbbbbb");
        let h3 = sha256(b"cccccccccc");

        store.put(h1, b"aaaaaaaaaa".to_vec()).await?;
        store.put(h2, b"bbbbbbbbbb".to_vec()).await?;
        store.put(h3, b"cccccccccc".to_vec()).await?;

        let freed = store.evict_if_needed().await?;
        assert_eq!(
            freed, 0,
            "write path should have already evicted stale blobs"
        );

        assert!(
            !store.has(&h1).await?,
            "oldest blob should be evicted before the third write"
        );
        assert!(store.has(&h2).await?);
        assert!(store.has(&h3).await?);

        let stats = store.stats()?;
        assert!(
            stats.total_bytes <= 22,
            "store should be reduced to 90% target"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_eviction_respects_pins() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let store = LmdbBlobStore::new(temp.path().join("blobs"))?;
        store.set_max_bytes(25);

        let h1 = sha256(b"aaaaaaaaaa");
        let h2 = sha256(b"bbbbbbbbbb");
        let h3 = sha256(b"cccccccccc");

        store.put(h1, b"aaaaaaaaaa".to_vec()).await?;
        store.put(h2, b"bbbbbbbbbb".to_vec()).await?;
        store.pin(&h1).await?;
        store.put(h3, b"cccccccccc".to_vec()).await?;

        let freed = store.evict_if_needed().await?;
        assert_eq!(
            freed, 0,
            "write path should have already evicted stale blobs"
        );

        assert!(store.has(&h1).await?, "pinned blob must not be evicted");
        assert!(
            !store.has(&h2).await?,
            "oldest unpinned blob should be evicted before the third write"
        );
        assert!(store.has(&h3).await?);

        Ok(())
    }

    #[tokio::test]
    async fn test_reopen_with_existing_eviction_order() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("blobs");

        {
            let store = LmdbBlobStore::new(&path)?;
            let h1 = sha256(b"aaaaaaaaaa");
            let h2 = sha256(b"bbbbbbbbbb");
            store.put(h1, b"aaaaaaaaaa".to_vec()).await?;
            store.put(h2, b"bbbbbbbbbb".to_vec()).await?;
        }

        let reopened = LmdbBlobStore::new(&path)?;
        let h3 = sha256(b"cccccccccc");
        assert!(reopened.put(h3, b"cccccccccc".to_vec()).await?);
        assert!(reopened.has(&h3).await?);

        Ok(())
    }

    #[tokio::test]
    async fn test_reopen_with_lower_max_bytes_evicts_existing_blobs() -> Result<(), StoreError> {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("blobs");

        {
            let store = LmdbBlobStore::new(&path)?;
            let h1 = sha256(b"aaaaaaaaaa");
            let h2 = sha256(b"bbbbbbbbbb");
            let h3 = sha256(b"cccccccccc");
            store.put(h1, b"aaaaaaaaaa".to_vec()).await?;
            store.put(h2, b"bbbbbbbbbb".to_vec()).await?;
            store.put(h3, b"cccccccccc".to_vec()).await?;
        }

        let reopened = LmdbBlobStore::with_max_bytes(&path, 25)?;
        let h1 = sha256(b"aaaaaaaaaa");
        let h2 = sha256(b"bbbbbbbbbb");
        let h3 = sha256(b"cccccccccc");

        assert!(
            !reopened.has(&h1).await?,
            "oldest blob should be evicted when reopening over the new cap"
        );
        assert!(reopened.has(&h2).await?);
        assert!(reopened.has(&h3).await?);

        let stats = reopened.stats()?;
        assert!(
            stats.total_bytes <= 22,
            "reopened store should be reduced to the 90% target"
        );

        Ok(())
    }

    #[test]
    fn test_supports_many_concurrent_readers() -> Result<(), Box<dyn std::error::Error>> {
        const READER_THREADS: usize = 160;

        let temp = TempDir::new()?;
        let store = Arc::new(LmdbBlobStore::new(temp.path().join("blobs"))?);
        let hash = sha256(b"many readers");
        store.put_sync(hash, b"many readers")?;

        let start = Arc::new(Barrier::new(READER_THREADS + 1));
        let release = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::with_capacity(READER_THREADS);

        for _ in 0..READER_THREADS {
            let env = heed::Env::clone(&store.env);
            let start = Arc::clone(&start);
            let release = Arc::clone(&release);
            handles.push(std::thread::spawn(move || -> Result<(), String> {
                start.wait();
                let _rtxn = env.read_txn().map_err(|err| err.to_string())?;
                while !release.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            }));
        }

        start.wait();
        std::thread::sleep(Duration::from_millis(50));
        release.store(true, Ordering::Relaxed);

        let results: Vec<Result<(), String>> = handles
            .into_iter()
            .map(|handle| handle.join().expect("reader thread panicked"))
            .collect();

        let failures: Vec<String> = results.into_iter().filter_map(Result::err).collect();
        assert!(
            failures.is_empty(),
            "concurrent reader failures: {}",
            failures.join(" | ")
        );
        assert!(store.exists(&hash)?);

        Ok(())
    }

    #[test]
    fn managed_environment_closes_after_last_store_handle() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = TempDir::new()?;
        let path = temp.path().join("blobs");
        let first = LmdbBlobStore::new(&path)?;
        let hash = sha256(b"shared environment lifecycle");
        first.put_sync(hash, b"shared environment lifecycle")?;
        let second = LmdbBlobStore::new(&path)?;
        // Heed normalizes Windows verbatim paths before using them as cache keys.
        let environment_path = second.env.path().to_path_buf();

        drop(first);
        assert!(
            heed::env_closing_event(&environment_path).is_some(),
            "the environment must remain open while another managed store owns it"
        );
        assert_eq!(
            second.get_sync(&hash)?,
            Some(b"shared environment lifecycle".to_vec())
        );

        drop(second);
        assert!(
            heed::env_closing_event(&environment_path).is_none(),
            "the last managed store must remove Heed's cached environment"
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn managed_writers_do_not_exhaust_darwin_sem_undo_slots(
    ) -> Result<(), Box<dyn std::error::Error>> {
        const WRITERS: usize = 16;

        let temp = TempDir::new()?;
        let stores = (0..WRITERS)
            .map(|index| LmdbBlobStore::new(temp.path().join(format!("member-{index}"))))
            .collect::<Result<Vec<_>, _>>()?;
        let start = Arc::new(Barrier::new(WRITERS));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let handles = stores
            .into_iter()
            .map(|store| {
                let start = Arc::clone(&start);
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                std::thread::spawn(move || -> Result<(), String> {
                    start.wait();
                    let txn = store.env.write_txn().map_err(|error| error.to_string())?;
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(75));
                    active.fetch_sub(1, Ordering::SeqCst);
                    drop(txn);
                    Ok(())
                })
            })
            .collect::<Vec<_>>();

        let failures = handles
            .into_iter()
            .filter_map(|handle| handle.join().expect("writer thread panicked").err())
            .collect::<Vec<_>>();
        assert!(
            failures.is_empty(),
            "Darwin SEM_UNDO exhaustion rejected managed writers: {}",
            failures.join(" | ")
        );
        assert!(peak.load(Ordering::SeqCst) > 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_reclaims_stale_reader_slots() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let path = temp.path().join("blobs");
        let data = b"hello stale readers";
        let hash = sha256(data);

        run_helper("setup", &path, &temp.path().join("setup.marker"));

        for index in 0..TEST_MAX_READERS {
            let marker = temp.path().join(format!("helper-{index}.marker"));
            run_helper("stale", &path, &marker);
        }

        let store = LmdbBlobStore::with_map_size(&path, 1024 * 1024)?;
        assert!(store.exists(&hash)?);

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_reopens_existing_env_with_larger_map_size() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let path = temp.path().join("blobs");
        run_helper("small-map", &path, &temp.path().join("small-map.marker"));

        let reopened = LmdbBlobStore::with_map_size(&path, 8 * 1024 * 1024)?;
        assert!(reopened.map_size_bytes() >= 8 * 1024 * 1024);

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_reopens_existing_env_with_smaller_requested_map_size(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let path = temp.path().join("blobs");
        let hash = sha256(b"large existing blob");
        run_helper("large-map", &path, &temp.path().join("large-map.marker"));

        let existing_size = std::fs::metadata(path.join("data.mdb"))?.len();
        assert!(
            existing_size > 1024 * 1024,
            "test setup should create an environment larger than the reopen request"
        );

        let reopened = LmdbBlobStore::with_map_size(&path, 1024 * 1024)?;
        assert!(
            reopened.map_size_bytes() as u64 >= existing_size,
            "expected map size to cover existing data.mdb size {existing_size}, got {}",
            reopened.map_size_bytes()
        );
        assert!(reopened.exists(&hash)?);

        Ok(())
    }

    #[test]
    fn test_streaming_eviction_skips_pinned_and_handles_all_pinned(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let store = LmdbBlobStore::with_map_size(temp.path().join("blobs"), 32 * 1024 * 1024)?;

        let mut pinned_items = Vec::new();
        let mut pinned_hashes = Vec::new();
        for idx in 0u32..64 {
            let mut data = vec![0u8; 256];
            data[..4].copy_from_slice(&idx.to_le_bytes());
            let hash = sha256(&data);
            pinned_items.push((hash, data));
            pinned_hashes.push(hash);
        }
        store.put_many_sync(&pinned_items)?;
        for hash in &pinned_hashes {
            store.pin_sync(hash)?;
        }

        let mut unpinned_items = Vec::new();
        let mut unpinned_hashes = Vec::new();
        for idx in 64u32..128 {
            let mut data = vec![1u8; 256];
            data[..4].copy_from_slice(&idx.to_le_bytes());
            let hash = sha256(&data);
            unpinned_items.push((hash, data));
            unpinned_hashes.push(hash);
        }
        store.put_many_sync(&unpinned_items)?;

        // Set limit so target (90% + trigger = 19024) exceeds pinned bytes (16384) + trigger (1024),
        // evicting oldest unpinned blobs in FIFO order while keeping pinned + newest blobs.
        store.set_max_bytes(20_000);
        let trigger = vec![0xabu8; 1024];
        let trigger_hash = sha256(&trigger);
        store.put_sync(trigger_hash, &trigger)?;

        // Every pinned blob must still exist.
        for hash in &pinned_hashes {
            assert!(store.exists(hash)?, "pinned blob was evicted");
        }
        // Oldest unpinned blobs should be evicted while newest trigger blob survives.
        assert!(!store.exists(&unpinned_hashes[0])?);
        assert!(store.exists(&trigger_hash)?);

        // When everything remaining is pinned and total > max_bytes, eviction short-circuits in O(1).
        store.pin_sync(&trigger_hash)?;
        for hash in &unpinned_hashes {
            if store.exists(hash)? {
                store.pin_sync(hash)?;
            }
        }
        store.set_max_bytes(1024);
        assert_eq!(store.evict_to_target(store.total_bytes()?, 1024)?, 0);
        Ok(())
    }

    #[test]
    fn test_get_sync_and_range_inline_loose_and_packed() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let ext_dir = temp.path().join("ext");
        let store = LmdbBlobStore::with_map_size_and_external_blob_options(
            temp.path().join("blobs"),
            16 * 1024 * 1024,
            Some(ExternalBlobOptions {
                base_path: ext_dir.clone(),
                min_bytes: 64,
                sync: false,
                pack_target_bytes: Some(4096),
            }),
        )?;

        let inline = b"tiny-inline-blob".to_vec();
        let inline_hash = sha256(&inline);
        store.put_sync(inline_hash, &inline)?;

        let loose = (0u8..128).collect::<Vec<_>>();
        let loose_hash = sha256(&loose);
        store.put_sync(loose_hash, &loose)?;

        let packed_a = vec![0x41u8; 200];
        let packed_b = (0u8..200).collect::<Vec<_>>();
        let packed_a_hash = sha256(&packed_a);
        let packed_b_hash = sha256(&packed_b);
        store.put_many_sync(&[
            (packed_a_hash, packed_a.clone()),
            (packed_b_hash, packed_b.clone()),
        ])?;

        assert_eq!(store.get_sync(&inline_hash)?, Some(inline.clone()));
        assert_eq!(
            store.get_range_sync(&inline_hash, 5, 10)?,
            Some(inline[5..=10].to_vec())
        );
        assert_eq!(store.get_sync(&loose_hash)?, Some(loose.clone()));
        assert_eq!(
            store.get_range_sync(&loose_hash, 10, 40)?,
            Some(loose[10..=40].to_vec())
        );
        assert_eq!(store.get_sync(&packed_a_hash)?, Some(packed_a.clone()));
        assert_eq!(store.get_sync(&packed_b_hash)?, Some(packed_b.clone()));
        assert_eq!(
            store.get_range_sync(&packed_b_hash, 25, 75)?,
            Some(packed_b[25..=75].to_vec())
        );

        // Verify loose external file corruption (wrong length) is still caught.
        let loose_path = ext_dir.join(ExternalBlobConfig::relative_blob_path(&loose_hash));
        std::fs::write(&loose_path, b"truncated")?;
        let err = store
            .get_sync(&loose_hash)
            .expect_err("corrupt loose length must error");
        assert!(err.to_string().contains("length differs"), "{err}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "used as a subprocess helper by test_reclaims_stale_reader_slots"]
    fn lmdb_stale_reader_helper() {
        let Some(db_path) = std::env::var_os(STALE_READER_DB_PATH_ENV) else {
            return;
        };
        let marker_path =
            PathBuf::from(std::env::var_os(STALE_READER_MARKER_PATH_ENV).expect("marker path"));
        std::fs::write(&marker_path, b"started").expect("write helper marker");

        let _env_flag = std::env::var_os(STALE_READER_HELPER_ENV).expect("helper mode enabled");
        let mode = std::env::var(STALE_READER_HELPER_MODE_ENV).expect("helper mode");
        let db_path = PathBuf::from(db_path);
        std::fs::create_dir_all(&db_path).expect("create helper db dir");
        let helper_map_size = if mode == "large-map" {
            8 * 1024 * 1024
        } else {
            1024 * 1024
        };
        let env = unsafe {
            EnvOpenOptions::new()
                .map_size(helper_map_size)
                .max_dbs(DATABASE_COUNT)
                .max_readers(TEST_MAX_READERS)
                .open(&db_path)
                .expect("open lmdb env")
        };
        match mode.as_str() {
            "setup" => {
                let mut wtxn = env.write_txn().expect("open write txn");
                let blobs: Database<Bytes, Bytes> = env
                    .create_database(&mut wtxn, Some("blobs"))
                    .expect("create blobs database");
                let data = b"hello stale readers";
                let hash = sha256(data);
                blobs.put(&mut wtxn, &hash, data).expect("seed blob");
                wtxn.commit().expect("commit setup txn");
                std::process::exit(0);
            }
            "stale" => {
                let _rtxn = env.read_txn().expect("open read txn");
                std::process::exit(0);
            }
            "small-map" => {
                let mut wtxn = env.write_txn().expect("open write txn");
                let _blobs: Database<Bytes, Bytes> = env
                    .create_database(&mut wtxn, Some("blobs"))
                    .expect("create blobs database");
                let _metadata: Database<Bytes, Bytes> = env
                    .create_database(&mut wtxn, Some("metadata"))
                    .expect("create metadata database");
                let _eviction_order: Database<Bytes, Unit> = env
                    .create_database(&mut wtxn, Some("eviction_order"))
                    .expect("create eviction_order database");
                let _pins: Database<Bytes, Bytes> = env
                    .create_database(&mut wtxn, Some("pins"))
                    .expect("create pins database");
                wtxn.commit().expect("commit small-map setup txn");
                std::process::exit(0);
            }
            "large-map" => {
                let mut wtxn = env.write_txn().expect("open write txn");
                let blobs: Database<Bytes, Bytes> = env
                    .create_database(&mut wtxn, Some("blobs"))
                    .expect("create blobs database");
                let _metadata: Database<Bytes, Bytes> = env
                    .create_database(&mut wtxn, Some("metadata"))
                    .expect("create metadata database");
                let _eviction_order: Database<Bytes, Unit> = env
                    .create_database(&mut wtxn, Some("eviction_order"))
                    .expect("create eviction_order database");
                let _pins: Database<Bytes, Bytes> = env
                    .create_database(&mut wtxn, Some("pins"))
                    .expect("create pins database");
                let data = vec![42u8; 3 * 1024 * 1024];
                let hash = sha256(b"large existing blob");
                blobs.put(&mut wtxn, &hash, &data).expect("seed blob");
                wtxn.commit().expect("commit large-map setup txn");
                std::process::exit(0);
            }
            other => panic!("unknown helper mode: {other}"),
        }
    }

    #[test]
    #[ignore = "benchmark for LMDB open contention, eviction, and batch reads"]
    fn measure_open_evict_and_batch_reads() {
        use std::time::{Duration, Instant};

        const COUNT: usize = 4096;
        const BLOB_SIZE: usize = 16 * 1024;
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("blobs");
        let store = LmdbBlobStore::new(&path).expect("create store");

        let mut items = Vec::with_capacity(COUNT);
        let mut hashes = Vec::with_capacity(COUNT);
        for i in 0..COUNT {
            let mut buf = vec![0u8; BLOB_SIZE];
            buf[..8].copy_from_slice(&(i as u64).to_le_bytes());
            buf[BLOB_SIZE - 8..].copy_from_slice(&(i as u64 ^ 0x5a5a_5a5a).to_le_bytes());
            let hash = sha256(&buf);
            hashes.push(hash);
            items.push((hash, buf));
        }
        store.put_many_sync(&items).expect("seed blobs");
        drop(items);
        drop(store);

        // 1. Measure repeated opens on existing store (solo, cold reopen each time).
        let open_solo_start = Instant::now();
        for _ in 0..20 {
            let reopened = LmdbBlobStore::new(&path).expect("reopen");
            assert_eq!(reopened.stats().expect("stats").count, COUNT);
        }
        let open_solo_ms = open_solo_start.elapsed().as_secs_f64() * 1000.0;

        let store = LmdbBlobStore::new(&path).expect("reopen store");

        // 2. Measure open while another thread holds an LMDB write_txn for 150ms.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let writer = std::thread::scope(|scope| {
            let env = &store.env;
            let holder = scope.spawn(move || {
                let _wtxn = env.write_txn().expect("hold wtxn");
                locked_tx.send(()).expect("signal locked");
                std::thread::sleep(Duration::from_millis(150));
            });
            locked_rx.recv().expect("wait locked");
            let open_contended_start = Instant::now();
            let reopened = LmdbBlobStore::new(&path).expect("reopen while writer active");
            let open_contended_ms = open_contended_start.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(reopened.stats().expect("stats").count, COUNT);
            holder.join().expect("writer join");
            open_contended_ms
        });

        // 3. Measure sequential vs batched exists & get on 4096 hashes.
        let seq_has_start = Instant::now();
        let mut found = 0usize;
        for hash in &hashes {
            if store.exists(hash).expect("exists") {
                found += 1;
            }
        }
        let seq_has_ms = seq_has_start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(found, COUNT);

        let batch_has_start = Instant::now();
        let batch_present = store.has_many_sync(&hashes).expect("has_many");
        let batch_has_ms = batch_has_start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(batch_present.iter().filter(|&&b| b).count(), COUNT);

        let seq_get_start = Instant::now();
        let mut total_bytes = 0usize;
        for hash in &hashes {
            total_bytes += store.get_sync(hash).expect("get").expect("present").len();
        }
        let seq_get_ms = seq_get_start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(total_bytes, COUNT * BLOB_SIZE);

        let batch_get_start = Instant::now();
        let batch_values = store.get_many_sync(&hashes).expect("get_many");
        let batch_get_ms = batch_get_start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            batch_values
                .iter()
                .map(|v| v.as_ref().expect("present").len())
                .sum::<usize>(),
            COUNT * BLOB_SIZE
        );

        // 4. Measure evict_to_target (evicting half the store = 2048 blobs = 32 MiB).
        let current = store.total_bytes().expect("total bytes");
        let target = current / 2;
        let evict_start = Instant::now();
        let freed = store.evict_to_target(current, target).expect("evict");
        let evict_ms = evict_start.elapsed().as_secs_f64() * 1000.0;
        assert!(freed >= current - target);

        // 5. Measure delete_many_sync on remaining 2048 blobs.
        let remaining: Vec<Hash> = store.list().expect("list");
        let del_start = Instant::now();
        let deleted = store.delete_many_sync(&remaining).expect("delete_many");
        let del_ms = del_start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(deleted, remaining.len());

        println!(
            "LMDB_BENCH open_20x_ms={open_solo_ms:.2} open_under_writer_ms={writer:.2} seq_has_4096_ms={seq_has_ms:.2} batch_has_4096_ms={batch_has_ms:.2} seq_get_4096_ms={seq_get_ms:.2} batch_get_4096_ms={batch_get_ms:.2} evict_2048_ms={evict_ms:.2} delete_many_2048_ms={del_ms:.2}"
        );
    }

    #[test]
    fn open_existing_store_does_not_block_on_active_writer() {
        use std::time::{Duration, Instant};

        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("blobs");
        let store = LmdbBlobStore::new(&path).expect("create store");
        let data = b"hello lock-free open".to_vec();
        let hash = sha256(&data);
        store.put_sync(hash, &data).expect("seed blob");

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let elapsed = std::thread::scope(|scope| {
            let env = &store.env;
            let holder = scope.spawn(move || {
                let _wtxn = env.write_txn().expect("hold write txn");
                locked_tx.send(()).expect("signal locked");
                std::thread::sleep(Duration::from_millis(150));
            });
            locked_rx.recv().expect("wait locked");
            let started = Instant::now();
            let reopened = LmdbBlobStore::new(&path).expect("reopen while writer active");
            let elapsed = started.elapsed();
            assert_eq!(reopened.get_sync(&hash).expect("get"), Some(data));
            holder.join().expect("join writer");
            elapsed
        });

        assert!(
            elapsed < Duration::from_millis(100),
            "reopening an existing LMDB store blocked on an active writer: {elapsed:?}"
        );
    }

    #[test]
    fn has_many_and_get_many_preserve_order_duplicates_and_missing() {
        let dir = TempDir::new().expect("tempdir");
        let store = LmdbBlobStore::new(dir.path().join("blobs")).expect("create store");

        let mut items = Vec::new();
        for i in 0..96u32 {
            let bytes = format!("blob-item-{i:04}").into_bytes();
            let hash = sha256(&bytes);
            items.push((hash, bytes));
        }
        store.put_many_sync(&items).expect("seed");

        let missing_a = sha256(b"missing-a");
        let missing_b = sha256(b"missing-b");
        let query = vec![
            items[70].0,
            missing_a,
            items[3].0,
            items[70].0,
            items[95].0,
            missing_b,
            items[0].0,
        ];
        // Also test parallel path (>= 64 unique hashes).
        let mut big_query: Vec<Hash> = items.iter().map(|(h, _)| *h).rev().collect();
        big_query.push(missing_a);
        big_query.push(items[5].0);

        assert_eq!(
            store.has_many_sync(&query).expect("small has_many"),
            vec![true, false, true, true, true, false, true]
        );
        let small_got = store.get_many_sync(&query).expect("small get_many");
        assert_eq!(small_got[0].as_deref(), Some(items[70].1.as_slice()));
        assert_eq!(small_got[1], None);
        assert_eq!(small_got[2].as_deref(), Some(items[3].1.as_slice()));
        assert_eq!(small_got[3].as_deref(), Some(items[70].1.as_slice()));
        assert_eq!(small_got[4].as_deref(), Some(items[95].1.as_slice()));
        assert_eq!(small_got[5], None);
        assert_eq!(small_got[6].as_deref(), Some(items[0].1.as_slice()));

        let big_present = store.has_many_sync(&big_query).expect("big has_many");
        assert_eq!(big_present.len(), big_query.len());
        assert!(big_present[..96].iter().all(|&p| p));
        assert!(!big_present[96]);
        assert!(big_present[97]);

        let big_got = store.get_many_sync(&big_query).expect("big get_many");
        assert_eq!(big_got[0].as_deref(), Some(items[95].1.as_slice()));
        assert_eq!(big_got[95].as_deref(), Some(items[0].1.as_slice()));
        assert_eq!(big_got[96], None);
        assert_eq!(big_got[97].as_deref(), Some(items[5].1.as_slice()));
    }

    #[test]
    fn get_many_sync_reads_external_packs_inline_and_loose_across_workers() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("blobs");
        let ext_dir = dir.path().join("ext");
        let ext_opts = ExternalBlobOptions {
            base_path: ext_dir.clone(),
            min_bytes: 32,
            sync: false,
            pack_target_bytes: Some(2048),
        };
        let store = LmdbBlobStore::with_map_size_and_external_blob_options(
            &db_path,
            16 * 1024 * 1024,
            Some(ext_opts.clone()),
        )
        .expect("create packed store");

        // Write 80 packed blobs spanning multiple packs + 16 inline blobs + 20 loose external blobs.
        let mut packed_items = Vec::new();
        for i in 0..80u32 {
            let mut bytes = vec![(i % 251) as u8; 192];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            packed_items.push((sha256(&bytes), bytes));
        }
        assert_eq!(store.put_many_sync(&packed_items).expect("put packed"), 80);

        let mut inline_items = Vec::new();
        for i in 0..16u32 {
            let bytes = format!("tiny-{i:04}").into_bytes();
            inline_items.push((sha256(&bytes), bytes));
        }
        assert_eq!(store.put_many_sync(&inline_items).expect("put inline"), 16);

        let mut loose_items = Vec::new();
        for i in 0..20u32 {
            let mut bytes = vec![((i + 7) % 251) as u8; 96];
            bytes[..4].copy_from_slice(&(10_000 + i).to_le_bytes());
            let hash = sha256(&bytes);
            store.put_sync(hash, &bytes).expect("put loose");
            loose_items.push((hash, bytes));
        }
        store.force_sync().expect("sync store");

        let missing = sha256(b"missing-packed-query");
        let mut query = Vec::new();
        let mut expected = Vec::new();
        for item in packed_items.iter().rev() {
            query.push(item.0);
            expected.push(Some(item.1.clone()));
        }
        query.push(missing);
        expected.push(None);
        for item in &inline_items {
            query.push(item.0);
            expected.push(Some(item.1.clone()));
        }
        for item in loose_items.iter().rev() {
            query.push(item.0);
            expected.push(Some(item.1.clone()));
        }
        // Duplicates across storage tiers.
        query.push(packed_items[0].0);
        expected.push(Some(packed_items[0].1.clone()));
        query.push(loose_items[3].0);
        expected.push(Some(loose_items[3].1.clone()));

        assert_eq!(
            store.get_many_sync(&query).expect("store get_many"),
            expected
        );
        drop(store);

        let reader = LmdbBlobReader::open(&db_path, Some(ext_opts)).expect("open reader");
        assert_eq!(
            reader.get_many_sync(&query).expect("reader get_many"),
            expected
        );
    }

    #[test]
    fn get_many_sync_coalesces_nearby_pack_reads_and_splits_large_gaps() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("blobs");
        let ext_dir = dir.path().join("ext");
        let ext_opts = ExternalBlobOptions {
            base_path: ext_dir,
            min_bytes: 32,
            sync: false,
            pack_target_bytes: Some(2 * 1024 * 1024),
        };
        let store = LmdbBlobStore::with_map_size_and_external_blob_options(
            &db_path,
            16 * 1024 * 1024,
            Some(ext_opts),
        )
        .expect("create packed store");

        // Write a sequence of blobs into a single large pack: two tight clusters
        // separated by >256 KiB of unread filler blobs so coalescing exercises
        // both merged spans and gap splitting inside one pack.
        let mut items = Vec::new();
        for i in 0..40u32 {
            let len = if (5..25).contains(&i) {
                20 * 1024
            } else {
                1024
            };
            let mut bytes = vec![((i * 17) % 251) as u8; len];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            items.push((sha256(&bytes), bytes));
        }
        assert_eq!(store.put_many_sync(&items).expect("put pack"), 40);
        store.force_sync().expect("sync store");

        let selected: Vec<usize> = vec![0, 2, 4, 26, 28, 30, 39, 2];
        let query: Vec<Hash> = selected.iter().map(|&idx| items[idx].0).collect();
        let expected: Vec<Option<Vec<u8>>> = selected
            .iter()
            .map(|&idx| Some(items[idx].1.clone()))
            .collect();
        assert_eq!(
            store.get_many_sync(&query).expect("coalesced get_many"),
            expected
        );
    }

    #[test]
    fn evict_to_target_preserves_fifo_pins_and_totals_across_large_batch() {
        let dir = TempDir::new().expect("tempdir");
        let store = LmdbBlobStore::new(dir.path().join("blobs")).expect("create store");

        let mut hashes = Vec::new();
        let mut items = Vec::new();
        for i in 0..320u32 {
            let mut bytes = vec![0u8; 4096];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            let hash = sha256(&bytes);
            hashes.push(hash);
            items.push((hash, bytes));
        }
        // Insert older cohort first, then newer cohort, so eviction_order strictly
        // separates the two cohorts even though put_many sorts within each batch.
        store
            .put_many_sync(&items[..162])
            .expect("seed older batch");
        store
            .put_many_sync(&items[162..])
            .expect("seed newer batch");

        // Pin two blobs in the older cohort so FIFO eviction must skip them and preserve pinned stats.
        store.pin_sync(&hashes[0]).expect("pin 0");
        store.pin_sync(&hashes[5]).expect("pin 5");

        let before = store.stats().expect("stats before");
        assert_eq!(before.count, 320);
        assert_eq!(before.pinned_count, 2);
        assert_eq!(before.pinned_bytes, 2 * 4096);

        // Evict half (160 blobs = 640 KiB).
        let freed = store
            .evict_to_target(before.total_bytes, 160 * 4096)
            .expect("evict");
        assert_eq!(freed, 160 * 4096);

        let after = store.stats().expect("stats after");
        assert_eq!(after.count, 160);
        assert_eq!(after.total_bytes, 160 * 4096);
        assert_eq!(after.pinned_count, 2);
        assert_eq!(after.pinned_bytes, 2 * 4096);

        // Pinned early blobs remain; oldest 160 unpinned blobs were evicted; newest 158 remain.
        assert!(store.exists(&hashes[0]).expect("pinned 0"));
        assert!(store.exists(&hashes[5]).expect("pinned 5"));
        assert!(!store.exists(&hashes[1]).expect("evicted 1"));
        assert!(!store.exists(&hashes[161]).expect("evicted 161"));
        assert!(store.exists(&hashes[162]).expect("retained 162"));
        assert!(store.exists(&hashes[319]).expect("retained 319"));

        // Secondary DB entry counts must stay exact.
        let rtxn = store.env.read_txn().expect("rtxn");
        assert_eq!(store.blobs.len(&rtxn).expect("blobs len"), 160);
        assert_eq!(store.metadata.len(&rtxn).expect("meta len"), 160);
        assert_eq!(store.eviction_order.len(&rtxn).expect("order len"), 160);
        assert_eq!(store.pins.len(&rtxn).expect("pins len"), 2);
    }

    #[test]
    fn delete_and_evict_remove_unreferenced_footer_packs_while_preserving_live_siblings() {
        let dir = TempDir::new().expect("tempdir");
        let blobs_dir = dir.path().join("blobs");
        let external_dir = dir.path().join("blob-files-v1");
        let options = ExternalBlobOptions {
            base_path: external_dir,
            min_bytes: 64,
            sync: false,
            pack_target_bytes: Some(1024 * 1024),
        };
        let store = LmdbBlobStore::with_external_blob_options(&blobs_dir, Some(options))
            .expect("create packed store");

        let b1 = vec![0x11u8; 256];
        let b2 = vec![0x22u8; 256];
        let h1 = sha256(&b1);
        let h2 = sha256(&b2);
        assert_eq!(
            store
                .put_many_sync(&[(h1, b1.clone()), (h2, b2.clone())])
                .expect("put pack 1"),
            2
        );
        // Warm PackFdCache for pack 1.
        assert_eq!(store.get_sync(&h1).expect("get h1"), Some(b1.clone()));
        assert_eq!(store.get_sync(&h2).expect("get h2"), Some(b2.clone()));

        let pack1_path = {
            let rtxn = store.env.read_txn().expect("rtxn");
            let val = store.blobs.get(&rtxn, &h1).expect("get").expect("present");
            let pack_ref = LmdbBlobStore::decode_external_pack_ref(val)
                .expect("decode")
                .expect("pack ref");
            store.external_pack_path(&pack_ref).expect("pack path")
        };
        assert!(pack1_path.is_file(), "pack 1 should exist on disk");

        // Deleting one of two blobs keeps the pack alive and the sibling readable.
        assert!(store.delete_sync(&h1).expect("delete h1"));
        assert!(
            pack1_path.is_file(),
            "pack 1 must remain while h2 still references it"
        );
        assert_eq!(
            store.get_sync(&h2).expect("get h2 after h1 delete"),
            Some(b2)
        );

        // Deleting the last blob in pack 1 immediately unlinks pack 1.
        assert!(store.delete_sync(&h2).expect("delete h2"));
        assert!(
            !pack1_path.exists(),
            "pack 1 must be removed once its last blob is deleted"
        );

        // Now test eviction across two separate packs (older cohort + newer cohort).
        let b3 = vec![0x33u8; 256];
        let b4 = vec![0x44u8; 256];
        let h3 = sha256(&b3);
        let h4 = sha256(&b4);
        assert_eq!(
            store
                .put_many_sync(&[(h3, b3), (h4, b4)])
                .expect("put pack 2"),
            2
        );
        let pack2_path = {
            let rtxn = store.env.read_txn().expect("rtxn");
            let val = store.blobs.get(&rtxn, &h3).expect("get").expect("present");
            let pack_ref = LmdbBlobStore::decode_external_pack_ref(val)
                .expect("decode")
                .expect("pack ref");
            store.external_pack_path(&pack_ref).expect("pack path")
        };

        let b5 = vec![0x55u8; 256];
        let b6 = vec![0x66u8; 256];
        let h5 = sha256(&b5);
        let h6 = sha256(&b6);
        assert_eq!(
            store
                .put_many_sync(&[(h5, b5.clone()), (h6, b6.clone())])
                .expect("put pack 3"),
            2
        );
        let pack3_path = {
            let rtxn = store.env.read_txn().expect("rtxn");
            let val = store.blobs.get(&rtxn, &h5).expect("get").expect("present");
            let pack_ref = LmdbBlobStore::decode_external_pack_ref(val)
                .expect("decode")
                .expect("pack ref");
            store.external_pack_path(&pack_ref).expect("pack path")
        };

        assert_ne!(pack2_path, pack3_path);
        let freed = store.evict_to_target(1024, 512).expect("evict pack 2");
        assert_eq!(freed, 512);
        assert!(
            !pack2_path.exists(),
            "evicted pack 2 must be removed from disk"
        );
        assert!(pack3_path.is_file(), "live pack 3 must remain on disk");
        assert_eq!(store.get_sync(&h5).expect("get h5"), Some(b5));
        assert_eq!(store.get_sync(&h6).expect("get h6"), Some(b6));
    }

    #[tokio::test]
    async fn evict_if_needed_prunes_orphaned_legacy_packs_and_temps_even_under_logical_quota() {
        let dir = TempDir::new().expect("tempdir");
        let blobs_dir = dir.path().join("blobs");
        let external_dir = dir.path().join("blob-files-v1");
        let options = ExternalBlobOptions {
            base_path: external_dir.clone(),
            min_bytes: 64,
            sync: false,
            pack_target_bytes: Some(1024 * 1024),
        };
        let store = LmdbBlobStore::with_external_blob_options(&blobs_dir, Some(options))
            .expect("create packed store");

        let live_data = vec![0x77u8; 512];
        let live_hash = sha256(&live_data);
        assert_eq!(
            store
                .put_many_sync(&[(live_hash, live_data.clone())])
                .expect("put live pack"),
            1
        );

        // Plant an unreferenced legacy footerless pack and a leftover temp file.
        let orphan_shard = external_dir.join("packs").join("aa");
        fs::create_dir_all(&orphan_shard).expect("create orphan shard");
        let orphan_pack = orphan_shard.join("aa0000000000-legacy.pack");
        let orphan_temp = orphan_shard.join(".aa0000000000.pack.tmp.99999.1");
        fs::write(&orphan_pack, vec![0xAAu8; 4096]).expect("write orphan pack");
        fs::write(&orphan_temp, vec![0xBBu8; 1024]).expect("write orphan temp");

        let audit_before = store.audit_external_packs().expect("audit before");
        assert_eq!(audit_before.live_pack_files, 1);
        assert_eq!(audit_before.unreferenced_pack_files, 1);
        assert_eq!(audit_before.unreferenced_pack_bytes, 4096);

        // Logical bytes (512) are well under max_bytes (1 MiB), yet evict_if_needed
        // must still reclaim orphaned external packs and temp files.
        store.set_max_bytes(1024 * 1024);
        let freed = Store::evict_if_needed(&store).await.expect("evict");
        assert_eq!(freed, 4096 + 1024);
        assert!(!orphan_pack.exists(), "orphan pack must be deleted");
        assert!(!orphan_temp.exists(), "orphan temp must be deleted");
        assert_eq!(
            store.get_sync(&live_hash).expect("live blob"),
            Some(live_data)
        );

        let audit_after = store.audit_external_packs().expect("audit after");
        assert_eq!(audit_after.live_pack_files, 1);
        assert_eq!(audit_after.unreferenced_pack_files, 0);
        assert_eq!(audit_after.unreferenced_pack_bytes, 0);
    }
}
