use super::member::{open_member_reader, verify_member_path};
use super::{
    decode_manifest, map_heed, validate_controlled_manifest, LocationRecord, PoolCatalogLocation,
    PoolManifest, PoolMemberConfig, PoolMemberId, PoolMemberState, PoolStoreConfig,
    CATALOG_DATABASES, CATALOG_MAX_READERS, EXTERNAL_MARKER_NAME, MANIFEST_KEY, MEMBER_MARKER_NAME,
};
use crate::{managed_env::ManagedEnv, ExternalBlobOptions, LmdbBlobReader};
use async_trait::async_trait;
use hashtree_core::store::{slice_blob_range, Store, StoreError, StoreStats};
use hashtree_core::{sha256, to_hex, types::Hash};
use heed::types::Bytes;
use heed::{Database, EnvFlags};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

struct ReadOnlyPoolStoreInner {
    // Keep the catalog environment alive for the named database handle.
    _env: ManagedEnv,
    manifest: Database<Bytes, Bytes>,
    opened_manifest_bytes: Vec<u8>,
    opened_manifest_sha256: String,
    locations: Database<Bytes, Bytes>,
    members: HashMap<PoolMemberId, Arc<LmdbBlobReader>>,
    manifest_snapshot: ReadOnlyPoolManifestSnapshot,
}

/// Strictly read-only view of an existing PoolStore catalog and its members.
///
/// Unlike [`super::PoolStore::open`], this constructor never creates a path,
/// opens a write transaction, repairs pending records, records temperature
/// samples, or starts a worker. It is intended for live-data verification.
/// LMDB can still update reader bookkeeping in `lock.mdb`; `data.mdb` remains
/// read-only. On Windows, catalog growth requires reopening the reader after
/// a `MapResized` error because its mapping covers the file size at open.
#[derive(Clone)]
pub struct ReadOnlyPoolStore {
    inner: Arc<ReadOnlyPoolStoreInner>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOnlyPoolCatalogAudit {
    pub stored_locations: u64,
    pub sha256: String,
    pub manifest_sha256: String,
}

/// One exact member record from a read-only Pool manifest snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOnlyPoolManifestMember {
    pub id: PoolMemberId,
    pub state: PoolMemberState,
    pub config: PoolMemberConfig,
}

/// The exact stored Pool manifest observed while opening a read-only reader.
///
/// `sha256` covers the stored manifest bytes, including generation, member
/// ordering, member states, and every member configuration field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOnlyPoolManifestSnapshot {
    pub generation: u64,
    pub sha256: Hash,
    pub members: Vec<ReadOnlyPoolManifestMember>,
}

fn require_opened_manifest(
    current: &[u8],
    opened: &[u8],
    opened_sha256: &str,
) -> Result<(), StoreError> {
    if current != opened {
        return Err(StoreError::Other(format!(
            "pool manifest changed after read-only members were opened: expected {opened_sha256}, found {}",
            to_hex(&sha256(current))
        )));
    }
    Ok(())
}

impl ReadOnlyPoolStore {
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, StoreError> {
        Self::open_inner(path.as_ref(), None)
    }

    /// Open an exact, read-only Pool authority captured by a controller.
    ///
    /// A controlled open requires a pinned catalog LMDB identity, the exact
    /// manifest SHA-256, one exact runtime binding for every manifest member,
    /// and disabled temperature tracking. Member readers use only those
    /// runtime paths and pinned LMDB identities.
    pub fn open_controlled<P: AsRef<Path>>(
        path: P,
        config: PoolStoreConfig,
    ) -> Result<Self, StoreError> {
        if config.temperature.enabled {
            return Err(StoreError::Other(
                "controlled read-only Pool open requires temperature tracking to be disabled"
                    .into(),
            ));
        }
        if config.catalog_lmdb_identity.is_none()
            || config.expected_manifest_sha256.is_none()
            || config.member_runtime_paths.is_empty()
        {
            return Err(StoreError::Other(
                "controlled read-only Pool open requires catalog identity, exact manifest SHA-256, and every member runtime binding".into(),
            ));
        }
        Self::open_inner(path.as_ref(), Some(config))
    }

    fn open_inner(path: &Path, config: Option<PoolStoreConfig>) -> Result<Self, StoreError> {
        if !path.join("data.mdb").is_file() {
            return Err(StoreError::Other(format!(
                "read-only pool catalog is missing at {}",
                path.display()
            )));
        }

        let mut options = ManagedEnv::read_only_options(path).map_err(map_heed)?;
        options
            .max_dbs(CATALOG_DATABASES)
            .max_readers(CATALOG_MAX_READERS);
        unsafe {
            options.flags(EnvFlags::NO_READ_AHEAD);
        }
        let env = unsafe {
            match config
                .as_ref()
                .and_then(|config| config.catalog_lmdb_identity)
            {
                Some(identity) => ManagedEnv::open_pinned(&options, path, identity),
                None => ManagedEnv::open(&options, path),
            }
        }
        .map_err(|error| {
            StoreError::Other(format!(
                "open read-only pool catalog {}: {error}",
                path.display()
            ))
        })?;
        let rtxn = env.read_txn().map_err(map_heed)?;
        let manifest_db = env
            .open_database::<Bytes, Bytes>(&rtxn, Some("manifest"))
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other("pool manifest database is missing".into()))?;
        let locations = env
            .open_database::<Bytes, Bytes>(&rtxn, Some("locations"))
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other("pool locations database is missing".into()))?;
        let manifest_bytes = manifest_db
            .get(&rtxn, MANIFEST_KEY)
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other("pool manifest is missing".into()))?;
        let opened_manifest_bytes = manifest_bytes.to_vec();
        let opened_manifest_sha256 = to_hex(&sha256(&opened_manifest_bytes));
        let mut member_runtime_paths = config
            .as_ref()
            .map(|config| {
                config
                    .member_runtime_paths
                    .iter()
                    .map(|binding| (binding.id, binding.clone()))
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_default();
        if config
            .as_ref()
            .is_some_and(|config| member_runtime_paths.len() != config.member_runtime_paths.len())
        {
            return Err(StoreError::Other(
                "duplicate runtime path binding for controlled read-only Pool open".into(),
            ));
        }
        let manifest = match config
            .as_ref()
            .and_then(|config| config.expected_manifest_sha256)
        {
            Some(expected) => validate_controlled_manifest(
                &opened_manifest_bytes,
                expected,
                &member_runtime_paths,
            )?,
            None => decode_manifest(&opened_manifest_bytes)?,
        };
        let manifest_snapshot = ReadOnlyPoolManifestSnapshot {
            generation: manifest.generation,
            sha256: sha256(&opened_manifest_bytes),
            members: manifest
                .members
                .iter()
                .map(|member| ReadOnlyPoolManifestMember {
                    id: member.id,
                    state: member.state,
                    config: member.config.clone(),
                })
                .collect(),
        };
        // Publish DBI handles before later transactions use them.
        rtxn.commit().map_err(map_heed)?;

        let members = if config.is_some() {
            open_controlled_members(&manifest, &mut member_runtime_paths)?
        } else {
            open_members(&manifest)?
        };
        Ok(Self {
            inner: Arc::new(ReadOnlyPoolStoreInner {
                _env: env,
                manifest: manifest_db,
                opened_manifest_bytes,
                opened_manifest_sha256,
                locations,
                members,
                manifest_snapshot,
            }),
        })
    }

    /// Return the exact manifest snapshot captured by this reader.
    ///
    /// This first proves that the live manifest still matches the opened
    /// bytes, so callers cannot accidentally pin a stale topology.
    pub fn manifest_snapshot(&self) -> Result<ReadOnlyPoolManifestSnapshot, StoreError> {
        let rtxn = self.inner._env.read_txn().map_err(map_heed)?;
        let manifest = self
            .inner
            .manifest
            .get(&rtxn, MANIFEST_KEY)
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other("pool manifest is missing".into()))?;
        require_opened_manifest(
            manifest,
            &self.inner.opened_manifest_bytes,
            &self.inner.opened_manifest_sha256,
        )?;
        decode_manifest(manifest)?;
        Ok(self.inner.manifest_snapshot.clone())
    }

    /// Batch check committed catalog residency (`Stored` or `Moving`) in caller
    /// order without reading member payloads. Verifies the opened manifest pin
    /// and returns `false` for absent or `Pending` records.
    pub fn committed_hashes_sync(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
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
        let unique_committed = if unique.len() >= 128 {
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            const LOOKUP_SLICE_LEN: usize = 16;
            let workers = (unique.len() / LOOKUP_SLICE_LEN).clamp(2, 64);
            let next = AtomicUsize::new(0);
            let flags: Vec<AtomicBool> =
                (0..unique.len()).map(|_| AtomicBool::new(false)).collect();
            std::thread::scope(|scope| {
                let next = &next;
                let flags = &flags;
                let unique = &unique;
                let handles = (0..workers)
                    .map(|_| {
                        scope.spawn(move || -> Result<(), StoreError> {
                            let rtxn = self.inner._env.read_txn().map_err(map_heed)?;
                            let manifest = self
                                .inner
                                .manifest
                                .get(&rtxn, MANIFEST_KEY)
                                .map_err(map_heed)?
                                .ok_or_else(|| {
                                    StoreError::Other("pool manifest is missing".into())
                                })?;
                            require_opened_manifest(
                                manifest,
                                &self.inner.opened_manifest_bytes,
                                &self.inner.opened_manifest_sha256,
                            )?;
                            loop {
                                let start = next.fetch_add(LOOKUP_SLICE_LEN, Ordering::Relaxed);
                                if start >= unique.len() {
                                    break;
                                }
                                let end = (start + LOOKUP_SLICE_LEN).min(unique.len());
                                for (offset, hash) in unique[start..end].iter().enumerate() {
                                    if let Some(encoded) =
                                        self.inner.locations.get(&rtxn, hash).map_err(map_heed)?
                                    {
                                        let location = LocationRecord::decode(encoded)?;
                                        if !matches!(location, LocationRecord::Pending { .. }) {
                                            flags[start + offset].store(true, Ordering::Relaxed);
                                        }
                                    }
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
            flags.into_iter().map(AtomicBool::into_inner).collect()
        } else {
            let rtxn = self.inner._env.read_txn().map_err(map_heed)?;
            let manifest = self
                .inner
                .manifest
                .get(&rtxn, MANIFEST_KEY)
                .map_err(map_heed)?
                .ok_or_else(|| StoreError::Other("pool manifest is missing".into()))?;
            require_opened_manifest(
                manifest,
                &self.inner.opened_manifest_bytes,
                &self.inner.opened_manifest_sha256,
            )?;
            unique
                .iter()
                .map(|hash| {
                    self.inner
                        .locations
                        .get(&rtxn, hash)
                        .map_err(map_heed)?
                        .map(LocationRecord::decode)
                        .transpose()
                        .map(|location| {
                            location.is_some_and(|location| {
                                !matches!(location, LocationRecord::Pending { .. })
                            })
                        })
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut results = vec![false; hashes.len()];
        let mut unique_idx = 0usize;
        for (hash, orig_index) in indexed {
            while unique[unique_idx] != hash {
                unique_idx += 1;
            }
            results[orig_index] = unique_committed[unique_idx];
        }
        Ok(results)
    }

    /// Return exact catalog state for many hashes in one read transaction.
    ///
    /// `Pending` and `Moving` are deliberately preserved so crash recovery
    /// cannot mistake physical bytes for committed catalog residency.
    pub fn blob_catalog_locations(
        &self,
        hashes: &[Hash],
    ) -> Result<Vec<PoolCatalogLocation>, StoreError> {
        let rtxn = self.inner._env.read_txn().map_err(map_heed)?;
        let manifest = self
            .inner
            .manifest
            .get(&rtxn, MANIFEST_KEY)
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other("pool manifest is missing".into()))?;
        require_opened_manifest(
            manifest,
            &self.inner.opened_manifest_bytes,
            &self.inner.opened_manifest_sha256,
        )?;
        hashes
            .iter()
            .map(|hash| {
                let record = self
                    .inner
                    .locations
                    .get(&rtxn, hash)
                    .map_err(map_heed)?
                    .map(LocationRecord::decode)
                    .transpose()?;
                Ok(match record {
                    None => PoolCatalogLocation::Missing,
                    Some(LocationRecord::Pending { member, size }) => {
                        PoolCatalogLocation::Pending { member, size }
                    }
                    Some(LocationRecord::Stored { member, size }) => {
                        PoolCatalogLocation::Stored { member, size }
                    }
                    Some(LocationRecord::Moving {
                        source,
                        target,
                        size,
                    }) => PoolCatalogLocation::Moving {
                        source,
                        target,
                        size,
                    },
                })
            })
            .collect()
    }

    fn read_location(&self, hash: &Hash) -> Result<Option<LocationRecord>, StoreError> {
        let rtxn = self.inner._env.read_txn().map_err(map_heed)?;
        self.inner
            .locations
            .get(&rtxn, hash)
            .map_err(map_heed)?
            .map(LocationRecord::decode)
            .transpose()
    }

    /// Prove that the entire catalog contains only committed locations.
    ///
    /// Terminal verification must not silently read through an interrupted
    /// pending write or member move, even when one of its copies happens to
    /// contain valid bytes.
    pub fn validate_committed_catalog(&self) -> Result<ReadOnlyPoolCatalogAudit, StoreError> {
        let rtxn = self.inner._env.read_txn().map_err(map_heed)?;
        let manifest = self
            .inner
            .manifest
            .get(&rtxn, MANIFEST_KEY)
            .map_err(map_heed)?
            .ok_or_else(|| StoreError::Other("pool manifest is missing".into()))?;
        require_opened_manifest(
            manifest,
            &self.inner.opened_manifest_bytes,
            &self.inner.opened_manifest_sha256,
        )?;
        // Decode again so corruption cannot be hidden by byte equality alone.
        decode_manifest(manifest)?;
        let mut digest = Sha256::new();
        digest.update(b"hashtree-read-only-pool-catalog-v1\0");
        digest.update((manifest.len() as u64).to_be_bytes());
        digest.update(manifest);
        let mut stored = 0u64;
        for item in self.inner.locations.iter(&rtxn).map_err(map_heed)? {
            let (hash, encoded) = item.map_err(map_heed)?;
            let hash: Hash = hash
                .try_into()
                .map_err(|_| StoreError::Other("invalid pool catalog hash key".into()))?;
            let location = LocationRecord::decode(encoded)?;
            match location {
                LocationRecord::Stored { member, .. } => {
                    if !self.inner.members.contains_key(&member) {
                        return Err(StoreError::Other(format!(
                            "pool catalog location {} references unknown member {member}",
                            to_hex(&hash)
                        )));
                    }
                    stored = stored.checked_add(1).ok_or_else(|| {
                        StoreError::Other("pool catalog location count overflow".into())
                    })?;
                }
                LocationRecord::Pending { .. } => {
                    return Err(StoreError::Other(format!(
                        "pool catalog contains pending location {}",
                        to_hex(&hash)
                    )));
                }
                LocationRecord::Moving { .. } => {
                    return Err(StoreError::Other(format!(
                        "pool catalog contains moving location {}",
                        to_hex(&hash)
                    )));
                }
            }
            digest.update(hash);
            digest.update((encoded.len() as u64).to_be_bytes());
            digest.update(encoded);
        }
        let digest: Hash = digest.finalize().into();
        Ok(ReadOnlyPoolCatalogAudit {
            stored_locations: stored,
            sha256: to_hex(&digest),
            manifest_sha256: self.inner.opened_manifest_sha256.clone(),
        })
    }

    /// Require every member that stores external blobs to fsync those files
    /// before committing its catalog location. LMDB environment sync alone
    /// cannot make an external file durable when this manifest flag is false.
    pub fn require_durable_external_blob_writes(&self) -> Result<(), StoreError> {
        let manifest = decode_manifest(&self.inner.opened_manifest_bytes)?;
        for member in manifest.members {
            if member.config.external_blob_dir.is_some() && !member.config.external_blob_sync {
                return Err(StoreError::Other(format!(
                    "pool member {} has external_blob_sync disabled",
                    member.id
                )));
            }
        }
        Ok(())
    }

    pub fn get_sync(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(location) = self.read_location(hash)? else {
            return Ok(None);
        };
        let id = match location {
            LocationRecord::Stored { member, .. } => member,
            LocationRecord::Pending { .. } => {
                return Err(StoreError::Other(format!(
                    "read-only terminal verification rejected pending pool location {}",
                    to_hex(hash)
                )));
            }
            LocationRecord::Moving { .. } => {
                return Err(StoreError::Other(format!(
                    "read-only terminal verification rejected moving pool location {}",
                    to_hex(hash)
                )));
            }
        };
        let member = self.inner.members.get(&id).ok_or_else(|| {
            StoreError::Other(format!("pool location references unknown member {id}"))
        })?;
        match member.get_sync(hash)? {
            Some(data) if sha256(&data) == *hash && data.len() as u64 == location.size() => {
                Ok(Some(data))
            }
            Some(_) => Err(StoreError::Other(format!(
                "read-only pool member {id} returned corrupt or size-mismatched bytes"
            ))),
            None => Err(StoreError::Other(format!(
                "pool catalog location {} references missing bytes on member {id}",
                to_hex(hash)
            ))),
        }
    }

    /// Sync batched get preserving caller order with sorted catalog lookup,
    /// per-member batched reads, and parallel SHA-256 verification.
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
            .map(|(idx, hash)| (hash, idx))
            .collect();
        indexed.sort_unstable_by_key(|(hash, _)| *hash);
        let mut unique: Vec<Hash> = Vec::with_capacity(indexed.len());
        for (hash, _) in &indexed {
            if unique.last() != Some(hash) {
                unique.push(*hash);
            }
        }

        let locations: Vec<Option<LocationRecord>> = if unique.len() >= 32 {
            use std::sync::atomic::{AtomicUsize, Ordering};
            const LOOKUP_SLICE_LEN: usize = 16;
            let workers = (unique.len() / LOOKUP_SLICE_LEN).clamp(2, 64);
            let next = AtomicUsize::new(0);
            type LocChunk = Result<Vec<(usize, Option<LocationRecord>)>, StoreError>;
            let chunks: Vec<LocChunk> = std::thread::scope(|scope| {
                let next = &next;
                let unique = &unique;
                let handles = (0..workers)
                    .map(|_| {
                        scope.spawn(move || {
                            let rtxn = self.inner._env.read_txn().map_err(map_heed)?;
                            let manifest = self
                                .inner
                                .manifest
                                .get(&rtxn, MANIFEST_KEY)
                                .map_err(map_heed)?
                                .ok_or_else(|| {
                                    StoreError::Other("pool manifest is missing".into())
                                })?;
                            require_opened_manifest(
                                manifest,
                                &self.inner.opened_manifest_bytes,
                                &self.inner.opened_manifest_sha256,
                            )?;
                            let mut local = Vec::new();
                            loop {
                                let start = next.fetch_add(LOOKUP_SLICE_LEN, Ordering::Relaxed);
                                if start >= unique.len() {
                                    break;
                                }
                                let end = (start + LOOKUP_SLICE_LEN).min(unique.len());
                                for (offset, hash) in unique[start..end].iter().enumerate() {
                                    let loc = self
                                        .inner
                                        .locations
                                        .get(&rtxn, hash)
                                        .map_err(map_heed)?
                                        .map(LocationRecord::decode)
                                        .transpose()?;
                                    local.push((start + offset, loc));
                                }
                            }
                            Ok(local)
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
                    .collect()
            });
            let mut out = vec![None; unique.len()];
            for chunk in chunks {
                for (idx, loc) in chunk? {
                    out[idx] = loc;
                }
            }
            out
        } else {
            let rtxn = self.inner._env.read_txn().map_err(map_heed)?;
            let manifest = self
                .inner
                .manifest
                .get(&rtxn, MANIFEST_KEY)
                .map_err(map_heed)?
                .ok_or_else(|| StoreError::Other("pool manifest is missing".into()))?;
            require_opened_manifest(
                manifest,
                &self.inner.opened_manifest_bytes,
                &self.inner.opened_manifest_sha256,
            )?;
            unique
                .iter()
                .map(|hash| {
                    self.inner
                        .locations
                        .get(&rtxn, hash)
                        .map_err(map_heed)?
                        .map(LocationRecord::decode)
                        .transpose()
                })
                .collect::<Result<Vec<_>, _>>()?
        };

        let mut by_member: BTreeMap<PoolMemberId, Vec<(usize, Hash, u64)>> = BTreeMap::new();
        for (u_idx, (&hash, location)) in unique.iter().zip(&locations).enumerate() {
            let Some(location) = *location else {
                continue;
            };
            match location {
                LocationRecord::Stored { member, size } => {
                    by_member
                        .entry(member)
                        .or_default()
                        .push((u_idx, hash, size));
                }
                LocationRecord::Pending { .. } => {
                    return Err(StoreError::Other(format!(
                        "read-only terminal verification rejected pending pool location {}",
                        to_hex(&hash)
                    )));
                }
                LocationRecord::Moving { .. } => {
                    return Err(StoreError::Other(format!(
                        "read-only terminal verification rejected moving pool location {}",
                        to_hex(&hash)
                    )));
                }
            }
        }

        let read_member = |member_id: PoolMemberId,
                           items: Vec<(usize, Hash, u64)>|
         -> Result<Vec<(usize, Vec<u8>)>, StoreError> {
            let member = self.inner.members.get(&member_id).ok_or_else(|| {
                StoreError::Other(format!(
                    "pool location references unknown member {member_id}"
                ))
            })?;
            let member_hashes: Vec<Hash> = items.iter().map(|(_, h, _)| *h).collect();
            let raw_values = member.get_many_sync(&member_hashes)?;
            if items.len() >= 16 {
                let workers = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
                    .min(items.len())
                    .max(2);
                let chunk_len = items.len().div_ceil(workers);
                let zipped: Vec<(usize, Hash, u64, Option<Vec<u8>>)> = items
                    .into_iter()
                    .zip(raw_values)
                    .map(|((u_idx, hash, size), data)| (u_idx, hash, size, data))
                    .collect();
                let parts: Vec<Result<Vec<(usize, Vec<u8>)>, StoreError>> = std::thread::scope(
                    |scope| {
                        let handles = zipped
                            .chunks(chunk_len)
                            .map(|chunk| {
                                scope.spawn(move || {
                                    let mut local = Vec::with_capacity(chunk.len());
                                    for (u_idx, hash, expected_size, data) in chunk {
                                        match data {
                                            Some(bytes)
                                                if bytes.len() as u64 == *expected_size
                                                    && sha256(bytes) == *hash =>
                                            {
                                                local.push((*u_idx, bytes.clone()));
                                            }
                                            Some(_) => {
                                                return Err(StoreError::Other(format!(
                                                    "read-only pool member {member_id} returned corrupt or size-mismatched bytes"
                                                )));
                                            }
                                            None => {
                                                return Err(StoreError::Other(format!(
                                                    "pool catalog location {} references missing bytes on member {member_id}",
                                                    to_hex(hash)
                                                )));
                                            }
                                        }
                                    }
                                    Ok(local)
                                })
                            })
                            .collect::<Vec<_>>();
                        handles
                            .into_iter()
                            .map(|h| {
                                h.join()
                                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                            })
                            .collect()
                    },
                );
                let mut verified = Vec::new();
                for part in parts {
                    verified.extend(part?);
                }
                Ok(verified)
            } else {
                let mut verified = Vec::with_capacity(items.len());
                for ((u_idx, hash, expected_size), data) in items.into_iter().zip(raw_values) {
                    match data {
                        Some(bytes)
                            if bytes.len() as u64 == expected_size && sha256(&bytes) == hash =>
                        {
                            verified.push((u_idx, bytes));
                        }
                        Some(_) => {
                            return Err(StoreError::Other(format!(
                                "read-only pool member {member_id} returned corrupt or size-mismatched bytes"
                            )));
                        }
                        None => {
                            return Err(StoreError::Other(format!(
                                "pool catalog location {} references missing bytes on member {member_id}",
                                to_hex(&hash)
                            )));
                        }
                    }
                }
                Ok(verified)
            }
        };

        let mut unique_values: Vec<Option<Vec<u8>>> = vec![None; unique.len()];
        if by_member.len() <= 1 {
            for (member_id, items) in by_member {
                for (u_idx, bytes) in read_member(member_id, items)? {
                    unique_values[u_idx] = Some(bytes);
                }
            }
        } else {
            let parts: Vec<Result<Vec<(usize, Vec<u8>)>, StoreError>> =
                std::thread::scope(|scope| {
                    let handles = by_member
                        .into_iter()
                        .map(|(member_id, items)| {
                            scope.spawn(move || read_member(member_id, items))
                        })
                        .collect::<Vec<_>>();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join()
                                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                        })
                        .collect()
                });
            for part in parts {
                for (u_idx, bytes) in part? {
                    unique_values[u_idx] = Some(bytes);
                }
            }
        }

        let mut results = vec![None; hashes.len()];
        let mut i = 0usize;
        let mut u_idx = 0usize;
        while i < indexed.len() {
            let hash = indexed[i].0;
            while unique[u_idx] != hash {
                u_idx += 1;
            }
            let mut j = i + 1;
            while j < indexed.len() && indexed[j].0 == hash {
                j += 1;
            }
            let value = unique_values[u_idx].take();
            for &(_, orig_idx) in &indexed[i..j - 1] {
                results[orig_idx] = value.clone();
            }
            results[indexed[j - 1].1] = value;
            i = j;
        }
        Ok(results)
    }

    pub fn blob_size_sync(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        let Some(location) = self.read_location(hash)? else {
            return Ok(None);
        };
        match location {
            LocationRecord::Stored { member, size } => {
                let member_store = self.inner.members.get(&member).ok_or_else(|| {
                    StoreError::Other(format!("pool location references unknown member {member}"))
                })?;
                match member_store.blob_size_sync(hash)? {
                    Some(member_size) if member_size == size => Ok(Some(size)),
                    Some(member_size) => Err(StoreError::Other(format!(
                        "pool catalog size {size} for {} differs from member {member} size {member_size}",
                        to_hex(hash)
                    ))),
                    None => Err(StoreError::Other(format!(
                        "pool catalog location {} references missing bytes on member {member}",
                        to_hex(hash)
                    ))),
                }
            }
            LocationRecord::Pending { .. } => Err(StoreError::Other(format!(
                "read-only terminal verification rejected pending pool location {}",
                to_hex(hash)
            ))),
            LocationRecord::Moving { .. } => Err(StoreError::Other(format!(
                "read-only terminal verification rejected moving pool location {}",
                to_hex(hash)
            ))),
        }
    }

    pub fn get_range_sync(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.get_sync(hash)?
            .map(|data| slice_blob_range(&data, start, end_inclusive))
            .transpose()
    }
}

fn open_members(
    manifest: &PoolManifest,
) -> Result<HashMap<PoolMemberId, Arc<LmdbBlobReader>>, StoreError> {
    let mut stores = HashMap::with_capacity(manifest.members.len());
    for member in &manifest.members {
        let config = &member.config;
        verify_member_path(&config.path, MEMBER_MARKER_NAME, member.id)?;
        let external = external_options(member.id, config)?;
        if stores
            .insert(
                member.id,
                Arc::new(LmdbBlobReader::open(&config.path, external)?),
            )
            .is_some()
        {
            return Err(StoreError::Other(format!(
                "pool manifest repeats member {}",
                member.id
            )));
        }
    }
    Ok(stores)
}

fn open_controlled_members(
    manifest: &PoolManifest,
    bindings: &mut HashMap<PoolMemberId, super::PoolMemberRuntimePaths>,
) -> Result<HashMap<PoolMemberId, Arc<LmdbBlobReader>>, StoreError> {
    let mut stores = HashMap::with_capacity(manifest.members.len());
    for member in &manifest.members {
        let binding = bindings.remove(&member.id).ok_or_else(|| {
            StoreError::Other(format!(
                "controlled read-only Pool open has no runtime binding for member {}",
                member.id
            ))
        })?;
        let mut runtime_config = member.config.clone();
        runtime_config.path = binding.runtime_path;
        runtime_config.external_blob_dir = binding.runtime_external_path;
        let reader = open_member_reader(
            member.id,
            &runtime_config,
            Some(binding.lmdb_identity),
            false,
            1,
        )?;
        if stores.insert(member.id, Arc::new(reader)).is_some() {
            return Err(StoreError::Other(format!(
                "pool manifest repeats member {}",
                member.id
            )));
        }
    }
    if let Some(unexpected) = bindings.keys().next() {
        return Err(StoreError::Other(format!(
            "controlled read-only Pool open has runtime binding for unknown member {unexpected}"
        )));
    }
    Ok(stores)
}

fn external_options(
    id: PoolMemberId,
    config: &PoolMemberConfig,
) -> Result<Option<ExternalBlobOptions>, StoreError> {
    match (
        config.external_blob_dir.as_ref(),
        config.external_blob_min_bytes,
    ) {
        (Some(path), Some(min_bytes)) => {
            verify_member_path(path, EXTERNAL_MARKER_NAME, id)?;
            Ok(Some(ExternalBlobOptions {
                base_path: path.clone(),
                min_bytes: usize::try_from(min_bytes).map_err(|_| {
                    StoreError::Other("pool external blob threshold exceeds usize".into())
                })?,
                sync: config.external_blob_sync,
                pack_target_bytes: config
                    .external_pack_target_bytes
                    .map(usize::try_from)
                    .transpose()
                    .map_err(|_| {
                        StoreError::Other("pool external pack target exceeds usize".into())
                    })?,
            }))
        }
        (None, None) => Ok(None),
        _ => Err(StoreError::Other(
            "invalid pool external blob configuration".into(),
        )),
    }
}

fn read_only_error() -> StoreError {
    StoreError::Other("read-only PoolStore does not permit mutation".into())
}

#[async_trait]
impl Store for ReadOnlyPoolStore {
    async fn put(&self, _hash: Hash, _data: Vec<u8>) -> Result<bool, StoreError> {
        Err(read_only_error())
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
        self.get_sync(hash)?
            .map(|data| slice_blob_range(&data, start, end_inclusive))
            .transpose()
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        self.blob_size_sync(hash)
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        Ok(self.get_sync(hash)?.is_some())
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        self.committed_hashes_sync(hashes)
    }

    async fn delete(&self, _hash: &Hash) -> Result<bool, StoreError> {
        Err(read_only_error())
    }

    async fn stats(&self) -> StoreStats {
        StoreStats::default()
    }

    async fn pin(&self, _hash: &Hash) -> Result<(), StoreError> {
        Err(read_only_error())
    }

    async fn unpin(&self, _hash: &Hash) -> Result<(), StoreError> {
        Err(read_only_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        PinnedLmdbFileIdentity, PinnedLmdbIdentity, PoolMemberRuntimePaths, PoolStore,
        PoolStoreConfig,
    };
    use std::fs;
    #[cfg(unix)]
    use std::fs::File;
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;
    use tempfile::TempDir;

    const MUTATE_CATALOG_ENV: &str = "HASHTREE_READ_ONLY_MUTATE_CATALOG";
    const MUTATE_MEMBER_ENV: &str = "HASHTREE_READ_ONLY_MUTATE_MEMBER";

    fn file_sha256(path: &Path) -> Hash {
        sha256(&fs::read(path).expect("read LMDB data file"))
    }

    fn file_modified(path: &Path) -> std::time::SystemTime {
        fs::metadata(path)
            .expect("read LMDB data file metadata")
            .modified()
            .expect("read LMDB data file mtime")
    }

    fn pool_config() -> PoolStoreConfig {
        let mut config = PoolStoreConfig::default();
        config.temperature.enabled = false;
        config
    }

    #[cfg(unix)]
    fn lmdb_identity(path: &Path) -> PinnedLmdbIdentity {
        let data = fs::metadata(path.join("data.mdb")).expect("data.mdb metadata");
        let lock = fs::metadata(path.join("lock.mdb")).expect("lock.mdb metadata");
        PinnedLmdbIdentity {
            data: PinnedLmdbFileIdentity {
                device: data.dev(),
                inode: data.ino(),
            },
            lock: PinnedLmdbFileIdentity {
                device: lock.dev(),
                inode: lock.ino(),
            },
        }
    }

    #[cfg(unix)]
    struct PinnedDirectory {
        _directory: File,
        runtime_path: std::path::PathBuf,
    }

    #[cfg(unix)]
    fn pin_directory(path: &Path) -> PinnedDirectory {
        let directory = File::open(path).expect("open directory");
        #[cfg(target_os = "linux")]
        let runtime_path =
            std::path::PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        #[cfg(not(target_os = "linux"))]
        let runtime_path = path.to_path_buf();
        PinnedDirectory {
            _directory: directory,
            runtime_path,
        }
    }

    #[cfg(unix)]
    #[test]
    fn controlled_open_exposes_exact_manifest_and_catalog_states() {
        let temp = TempDir::new().expect("temp dir");
        let catalog = temp.path().join("catalog");
        let source_path = temp.path().join("source");
        let target_path = temp.path().join("target");
        let source_config = PoolMemberConfig::new(source_path.clone(), 16 * 1024 * 1024);
        let target_config = PoolMemberConfig::new(target_path.clone(), 16 * 1024 * 1024);
        let pool = PoolStore::open(&catalog, pool_config()).expect("open pool");
        let source = pool
            .add_member(source_config.clone())
            .expect("add source member");
        let target = pool
            .add_member(target_config.clone())
            .expect("add target member");

        let stored_data = b"controlled read-only stored bytes";
        let stored_hash = sha256(stored_data);
        pool.put_sync(stored_hash, stored_data)
            .expect("put stored blob");
        let stored_location = pool
            .read_location(&stored_hash)
            .expect("read stored location")
            .expect("stored catalog record");
        let missing_hash = sha256(b"controlled read-only missing");
        let pending_hash = sha256(b"controlled read-only pending");
        let moving_hash = sha256(b"controlled read-only moving");
        let mut wtxn = pool.env.write_txn().expect("catalog write txn");
        pool.set_location_txn(
            &mut wtxn,
            pending_hash,
            Some(LocationRecord::Pending {
                member: source,
                size: 37,
            }),
        )
        .expect("write pending");
        pool.set_location_txn(
            &mut wtxn,
            moving_hash,
            Some(LocationRecord::Moving {
                source,
                target,
                size: 41,
            }),
        )
        .expect("write moving");
        wtxn.commit().expect("commit catalog states");
        pool.force_sync().expect("sync pool");
        drop(pool);

        let ordinary =
            ReadOnlyPoolStore::open(&catalog).expect("open ordinary read-only snapshot reader");
        let expected_snapshot = ordinary.manifest_snapshot().expect("manifest snapshot");
        assert_eq!(
            expected_snapshot.sha256,
            sha256(&ordinary.inner.opened_manifest_bytes)
        );
        assert_eq!(expected_snapshot.members.len(), 2);
        assert_eq!(
            expected_snapshot
                .members
                .iter()
                .find(|member| member.id == source)
                .expect("source snapshot")
                .config,
            source_config
        );
        assert_eq!(
            expected_snapshot
                .members
                .iter()
                .find(|member| member.id == target)
                .expect("target snapshot")
                .config,
            target_config
        );
        drop(ordinary);

        let catalog_identity = lmdb_identity(&catalog);
        let source_identity = lmdb_identity(&source_path);
        let target_identity = lmdb_identity(&target_path);
        let catalog_pin = pin_directory(&catalog);
        let source_pin = pin_directory(&source_path);
        let target_pin = pin_directory(&target_path);
        let mut controlled = pool_config();
        controlled.catalog_lmdb_identity = Some(catalog_identity);
        controlled.expected_manifest_sha256 = Some(expected_snapshot.sha256);
        controlled.member_runtime_paths = vec![
            PoolMemberRuntimePaths {
                id: source,
                configured_path: source_path,
                runtime_path: source_pin.runtime_path.clone(),
                configured_external_path: None,
                runtime_external_path: None,
                lmdb_identity: source_identity,
            },
            PoolMemberRuntimePaths {
                id: target,
                configured_path: target_path,
                runtime_path: target_pin.runtime_path.clone(),
                configured_external_path: None,
                runtime_external_path: None,
                lmdb_identity: target_identity,
            },
        ];

        let mut enabled_temperature = controlled.clone();
        enabled_temperature.temperature.enabled = true;
        assert!(
            ReadOnlyPoolStore::open_controlled(&catalog_pin.runtime_path, enabled_temperature)
                .err()
                .expect("temperature-enabled controlled open must fail")
                .to_string()
                .contains("temperature tracking")
        );

        let mut wrong_manifest = controlled.clone();
        wrong_manifest.expected_manifest_sha256 = Some(sha256(b"wrong manifest authority"));
        assert!(
            ReadOnlyPoolStore::open_controlled(&catalog_pin.runtime_path, wrong_manifest)
                .err()
                .expect("wrong manifest authority must fail")
                .to_string()
                .contains("manifest SHA-256 differs")
        );

        let mut missing_binding = controlled.clone();
        missing_binding.member_runtime_paths.pop();
        assert!(
            ReadOnlyPoolStore::open_controlled(&catalog_pin.runtime_path, missing_binding)
                .err()
                .expect("incomplete member authority must fail")
                .to_string()
                .contains("pinned pool topology")
        );

        let reader = ReadOnlyPoolStore::open_controlled(&catalog_pin.runtime_path, controlled)
            .expect("open controlled read-only Pool");
        assert_eq!(
            reader.manifest_snapshot().expect("controlled snapshot"),
            expected_snapshot
        );
        let expected_stored = match stored_location {
            LocationRecord::Stored { member, size } => PoolCatalogLocation::Stored { member, size },
            other => panic!("put committed unexpected location {other:?}"),
        };
        let locations = reader
            .blob_catalog_locations(&[missing_hash, pending_hash, stored_hash, moving_hash])
            .expect("read exact catalog states");
        assert_eq!(
            locations,
            vec![
                PoolCatalogLocation::Missing,
                PoolCatalogLocation::Pending {
                    member: source,
                    size: 37,
                },
                expected_stored,
                PoolCatalogLocation::Moving {
                    source,
                    target,
                    size: 41,
                },
            ]
        );
        assert_eq!(
            reader.get_sync(&stored_hash).expect("read stored blob"),
            Some(stored_data.to_vec())
        );
    }

    #[tokio::test]
    async fn reads_real_pool_without_mutating_data_files() {
        let temp = TempDir::new().expect("temp dir");
        let catalog = temp.path().join("catalog");
        let member = temp.path().join("member");
        let pool = PoolStore::open(&catalog, pool_config()).expect("open pool");
        pool.add_member(PoolMemberConfig::new(member.clone(), 1024 * 1024))
            .expect("add member");
        let data = b"read-only terminal audit bytes";
        let hash = sha256(data);
        pool.put_sync(hash, data).expect("put blob");
        pool.force_sync().expect("sync pool");
        drop(pool);

        let catalog_data = catalog.join("data.mdb");
        let member_data = member.join("data.mdb");
        let catalog_before = file_sha256(&catalog_data);
        let member_before = file_sha256(&member_data);
        let catalog_mtime_before = file_modified(&catalog_data);
        let member_mtime_before = file_modified(&member_data);
        let reader = ReadOnlyPoolStore::open(&catalog).expect("open read-only pool");
        reader
            .require_durable_external_blob_writes()
            .expect("ordinary pool members use durable external writes");
        let audit = reader
            .validate_committed_catalog()
            .expect("validate catalog");
        assert_eq!(audit.stored_locations, 1);
        assert_eq!(audit.manifest_sha256.len(), 64);
        assert_eq!(
            reader.get_sync(&hash).expect("get blob"),
            Some(data.to_vec())
        );
        assert_eq!(
            reader.blob_size_sync(&hash).expect("blob size"),
            Some(data.len() as u64)
        );
        assert_eq!(
            reader.get_range(&hash, 5, 8).await.expect("blob range"),
            Some(data[5..=8].to_vec())
        );
        assert!(reader.has(&hash).await.expect("has blob"));
        assert!(reader.put(hash, data.to_vec()).await.is_err());
        assert!(reader.delete(&hash).await.is_err());
        assert!(reader.pin(&hash).await.is_err());
        assert!(reader.unpin(&hash).await.is_err());
        drop(reader);

        assert_eq!(file_sha256(&catalog_data), catalog_before);
        assert_eq!(file_sha256(&member_data), member_before);
        assert_eq!(file_modified(&catalog_data), catalog_mtime_before);
        assert_eq!(file_modified(&member_data), member_mtime_before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_pool_read_allows_nested_reader_on_tokio_worker() {
        let temp = TempDir::new().expect("generated Pool root");
        let catalog = temp.path().join("catalog");
        let member = temp.path().join("member");
        let pool = PoolStore::open(&catalog, pool_config()).expect("open generated Pool");
        pool.add_member(PoolMemberConfig::new(member, 16 * 1024 * 1024))
            .expect("add generated member");
        let body = b"real nested Pool reader body";
        let hash = sha256(body);
        pool.put_sync(hash, body).expect("store generated body");
        pool.force_sync().expect("sync generated Pool");
        drop(pool);

        let reader = ReadOnlyPoolStore::open(&catalog).expect("open production Pool reader");
        tokio::task::block_in_place(|| {
            let held = reader
                .inner
                ._env
                .read_txn()
                .expect("hold first catalog read transaction");
            assert_eq!(
                reader
                    .get_sync(&hash)
                    .expect("open nested production catalog transaction"),
                Some(body.to_vec())
            );
            drop(held);
        });
    }

    #[test]
    fn durable_writer_check_rejects_unsynced_external_pool_members() {
        let temp = TempDir::new().expect("temp dir");
        let catalog = temp.path().join("catalog");
        let member = temp.path().join("member");
        let external = temp.path().join("external");
        let pool = PoolStore::open(&catalog, pool_config()).expect("open pool");
        pool.add_member(
            PoolMemberConfig::new(member, 1024 * 1024)
                .with_external_blobs(external, 1, false, None),
        )
        .expect("add unsynced external member");
        pool.force_sync().expect("sync pool manifest");
        drop(pool);

        let reader = ReadOnlyPoolStore::open(&catalog).expect("open read-only pool");
        let error = reader
            .require_durable_external_blob_writes()
            .expect_err("unsynced external member must fail durable writer validation");
        assert!(error.to_string().contains("external_blob_sync disabled"));
    }

    #[test]
    fn rejects_pending_and_moving_catalog_records() {
        let temp = TempDir::new().expect("temp dir");
        let catalog = temp.path().join("catalog");
        let pool = PoolStore::open(&catalog, pool_config()).expect("open pool");
        let source = pool
            .add_member(PoolMemberConfig::new(
                temp.path().join("source"),
                1024 * 1024,
            ))
            .expect("add source");
        let target = pool
            .add_member(PoolMemberConfig::new(
                temp.path().join("target"),
                1024 * 1024,
            ))
            .expect("add target");
        let pending_hash = sha256(b"pending audit record");
        let moving_hash = sha256(b"moving audit record");
        let mut wtxn = pool.env.write_txn().expect("catalog write txn");
        pool.set_location_txn(
            &mut wtxn,
            pending_hash,
            Some(LocationRecord::Pending {
                member: source,
                size: 20,
            }),
        )
        .expect("write pending location");
        pool.set_location_txn(
            &mut wtxn,
            moving_hash,
            Some(LocationRecord::Moving {
                source,
                target,
                size: 19,
            }),
        )
        .expect("write moving location");
        wtxn.commit().expect("commit interrupted records");
        pool.force_sync().expect("sync catalog");
        drop(pool);

        let reader = ReadOnlyPoolStore::open(&catalog).expect("open read-only pool");
        let error = reader
            .validate_committed_catalog()
            .expect_err("catalog with interrupted records must fail");
        assert!(
            error.to_string().contains("pending") || error.to_string().contains("moving"),
            "unexpected catalog error: {error}"
        );
        assert!(reader
            .get_sync(&pending_hash)
            .expect_err("pending read must fail")
            .to_string()
            .contains("pending"));
        assert!(reader
            .get_sync(&moving_hash)
            .expect_err("moving read must fail")
            .to_string()
            .contains("moving"));
        assert!(reader
            .blob_size_sync(&pending_hash)
            .expect_err("pending size must fail")
            .to_string()
            .contains("pending"));
        assert!(reader
            .blob_size_sync(&moving_hash)
            .expect_err("moving size must fail")
            .to_string()
            .contains("moving"));
    }

    #[test]
    fn rejects_stored_location_with_missing_member_bytes() {
        let temp = TempDir::new().expect("temp dir");
        let catalog = temp.path().join("catalog");
        let member_path = temp.path().join("member");
        let pool = PoolStore::open(&catalog, pool_config()).expect("open pool");
        let member = pool
            .add_member(PoolMemberConfig::new(member_path, 1024 * 1024))
            .expect("add member");
        let data = b"catalogued but physically missing";
        let hash = sha256(data);
        pool.put_sync(hash, data).expect("put blob");
        let member_store = pool.get_member(member).expect("open member");
        assert!(member_store
            .delete_sync(&hash)
            .expect("delete only member bytes"));
        pool.force_sync().expect("sync corrupt physical state");
        drop(member_store);
        drop(pool);

        let reader = ReadOnlyPoolStore::open(&catalog).expect("open read-only pool");
        let get_error = reader
            .get_sync(&hash)
            .expect_err("stored location without bytes must fail closed");
        assert!(get_error.to_string().contains(&to_hex(&hash)));
        assert!(get_error.to_string().contains(&member.to_string()));
        assert!(get_error.to_string().contains("missing bytes"));
        let size_error = reader
            .blob_size_sync(&hash)
            .expect_err("size must verify physical bytes");
        assert!(size_error.to_string().contains("missing bytes"));
    }

    #[test]
    fn rejects_catalog_location_for_unknown_member() {
        let temp = TempDir::new().expect("temp dir");
        let catalog = temp.path().join("catalog");
        let pool = PoolStore::open(&catalog, pool_config()).expect("open pool");
        pool.add_member(PoolMemberConfig::new(
            temp.path().join("member"),
            1024 * 1024,
        ))
        .expect("add member");
        let hash = sha256(b"unknown member audit record");
        let unknown = PoolMemberId::new();
        let mut wtxn = pool.env.write_txn().expect("catalog write txn");
        pool.set_location_txn(
            &mut wtxn,
            hash,
            Some(LocationRecord::Stored {
                member: unknown,
                size: 27,
            }),
        )
        .expect("write unknown member location");
        wtxn.commit().expect("commit unknown member record");
        pool.force_sync().expect("sync catalog");
        drop(pool);

        let reader = ReadOnlyPoolStore::open(&catalog).expect("open read-only pool");
        assert!(reader
            .validate_committed_catalog()
            .expect_err("unknown catalog member must fail")
            .to_string()
            .contains("unknown member"));
        assert!(reader
            .get_sync(&hash)
            .expect_err("unknown member read must fail")
            .to_string()
            .contains("unknown member"));
        assert!(reader
            .blob_size_sync(&hash)
            .expect_err("unknown member size must fail")
            .to_string()
            .contains("unknown member"));
    }

    #[test]
    fn rejects_manifest_snapshot_that_differs_from_opened_members() {
        let opened = br#"{"version":1,"members":[]}"#;
        let opened_sha256 = to_hex(&sha256(opened));
        require_opened_manifest(opened, opened, &opened_sha256).unwrap();

        let changed = br#"{"version":1,"members":[{"id":"changed"}]}"#;
        let error = require_opened_manifest(changed, opened, &opened_sha256)
            .expect_err("changed manifest snapshot must fail");
        assert!(error.to_string().contains(&opened_sha256));
        assert!(error.to_string().contains(&to_hex(&sha256(changed))));
    }

    #[test]
    #[ignore = "subprocess entry point for read-only PoolStore manifest mutation"]
    fn read_only_manifest_mutator_helper() {
        let Some(catalog) = std::env::var_os(MUTATE_CATALOG_ENV) else {
            return;
        };
        let member = std::env::var_os(MUTATE_MEMBER_ENV).expect("mutator member path");
        let pool = PoolStore::open(catalog, pool_config()).expect("open catalog writer");
        pool.add_member(PoolMemberConfig::new(member.into(), 1024 * 1024))
            .expect("mutate pool manifest");
        pool.force_sync().expect("sync mutated manifest");
    }

    #[test]
    fn live_catalog_audit_rejects_manifest_changed_after_reader_open() {
        check_live_catalog_manifest_change(true);
    }

    #[test]
    fn live_catalog_growth_invalidates_reader_without_crashing() {
        check_live_catalog_manifest_change(false);
    }

    fn check_live_catalog_manifest_change(reserve_catalog_space: bool) {
        let temp = TempDir::new().expect("temp dir");
        let catalog = temp.path().join("catalog");
        let initial_member = temp.path().join("initial-member");
        let added_member = temp.path().join("added-member");
        let pool = PoolStore::open(&catalog, pool_config()).expect("open pool");
        pool.add_member(PoolMemberConfig::new(initial_member, 1024 * 1024))
            .expect("add initial member");
        pool.force_sync().expect("sync initial manifest");
        drop(pool);

        let catalog_data = catalog.join("data.mdb");
        if reserve_catalog_space {
            // Keep this mutation within the existing mapping so it still
            // exercises the exact manifest comparison on every platform.
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&catalog_data)
                .expect("open closed catalog for preallocation");
            file.set_len(file.metadata().expect("catalog metadata").len() + 128 * 1024)
                .expect("reserve catalog pages");
        }
        let opened_size = fs::metadata(&catalog_data).expect("catalog size").len();
        let reader = ReadOnlyPoolStore::open(&catalog).expect("open pinned read-only pool");
        reader
            .validate_committed_catalog()
            .expect("initial catalog matches opened manifest");

        let output = Command::new(std::env::current_exe().expect("test binary"))
            .arg("--ignored")
            .arg("--exact")
            .arg("pool::read_only::tests::read_only_manifest_mutator_helper")
            .env(MUTATE_CATALOG_ENV, &catalog)
            .env(MUTATE_MEMBER_ENV, &added_member)
            .env("RUST_TEST_THREADS", "1")
            .output()
            .expect("run manifest mutator helper");
        assert!(
            output.status.success(),
            "manifest mutator failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let changed_size = fs::metadata(&catalog_data)
            .expect("changed catalog size")
            .len();
        if reserve_catalog_space {
            assert_eq!(
                changed_size, opened_size,
                "manifest change must fit the mapping"
            );
        } else {
            assert!(changed_size > opened_size, "writer must grow the catalog");
        }
        let error = reader
            .validate_committed_catalog()
            .expect_err("changed live manifest must differ from opened member snapshot");
        let expected = if cfg!(windows) && !reserve_catalog_space {
            "MDB_MAP_RESIZED"
        } else {
            "manifest changed after read-only members were opened"
        };
        assert!(
            error.to_string().contains(expected),
            "unexpected live manifest mismatch: {error}"
        );
        drop(reader);
        let reopened = ReadOnlyPoolStore::open(&catalog).expect("reopen changed catalog");
        assert_eq!(
            reopened
                .manifest_snapshot()
                .expect("new manifest")
                .members
                .len(),
            2
        );
    }

    #[test]
    fn read_only_get_many_sync_reads_multi_member_packs_and_rejects_pending() {
        let temp = TempDir::new().expect("temp dir");
        let catalog = temp.path().join("catalog");
        let member_a = temp.path().join("member-a");
        let member_b = temp.path().join("member-b");
        let pool = PoolStore::open(&catalog, pool_config()).expect("open pool");

        let mut cfg_a = PoolMemberConfig::new(member_a.clone(), 16 * 1024 * 1024);
        cfg_a.map_size_bytes = 32 * 1024 * 1024;
        cfg_a.external_blob_dir = Some(temp.path().join("member-a-ext"));
        cfg_a.external_blob_min_bytes = Some(1);
        cfg_a.external_pack_target_bytes = Some(2048);
        let id_a = pool.add_member(cfg_a).expect("add member a");

        let mut items_a = Vec::new();
        for i in 0..48u32 {
            let mut data = vec![(i % 251) as u8; 160];
            data[..4].copy_from_slice(&i.to_le_bytes());
            items_a.push((sha256(&data), data));
        }
        assert_eq!(pool.put_many_sync(&items_a).expect("put a"), 48);

        let mut cfg_b = PoolMemberConfig::new(member_b.clone(), 16 * 1024 * 1024);
        cfg_b.map_size_bytes = 32 * 1024 * 1024;
        let id_b = pool.add_member(cfg_b).expect("add member b");
        pool.begin_drain(id_a).expect("drain a");

        let mut items_b = Vec::new();
        for i in 0..48u32 {
            let data = format!("member-b-item-{i:04}").into_bytes();
            items_b.push((sha256(&data), data));
        }
        assert_eq!(pool.put_many_sync(&items_b).expect("put b"), 48);
        pool.force_sync().expect("sync pool");
        drop(pool);

        let missing = sha256(b"read-only-missing");
        let mut query = Vec::new();
        let mut expected = Vec::new();
        for i in 0..48usize {
            query.push(items_a[47 - i].0);
            expected.push(Some(items_a[47 - i].1.clone()));
            query.push(items_b[i].0);
            expected.push(Some(items_b[i].1.clone()));
            if i == 11 {
                query.push(missing);
                expected.push(None);
                query.push(items_a[0].0);
                expected.push(Some(items_a[0].1.clone()));
            }
        }

        let reader = ReadOnlyPoolStore::open(&catalog).expect("open read-only pool");
        assert!(Store::supports_batch_get(&reader));
        assert_eq!(reader.get_many_sync(&query).expect("get_many"), expected);
        assert_eq!(
            reader.get_many_sync(&[missing]).expect("single missing"),
            vec![None]
        );
        assert_eq!(
            reader.get_many_sync(&[]).expect("empty"),
            Vec::<Option<Vec<u8>>>::new()
        );
        drop(reader);

        // Mark one blob Pending in catalog and confirm ReadOnlyPoolStore::get_many_sync rejects it.
        let pool = PoolStore::open(&catalog, pool_config()).expect("reopen pool");
        {
            let mut wtxn = pool.env.write_txn().expect("catalog wtxn");
            pool.set_location_txn(
                &mut wtxn,
                items_b[0].0,
                Some(LocationRecord::Pending {
                    member: id_b,
                    size: items_b[0].1.len() as u64,
                }),
            )
            .expect("set pending");
            wtxn.commit().expect("commit pending");
        }
        pool.force_sync().expect("sync pending");
        drop(pool);

        let reader = ReadOnlyPoolStore::open(&catalog).expect("reopen read-only pool");
        let err = reader
            .get_many_sync(&[items_a[0].0, items_b[0].0])
            .expect_err("pending location must be rejected");
        assert!(
            err.to_string().contains("rejected pending pool location"),
            "unexpected error: {err}"
        );
    }
}
