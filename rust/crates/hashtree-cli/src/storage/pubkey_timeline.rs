use super::{BlobMetadata, HashtreeStore};
use crate::server::blossom::BlobDescriptor;
use anyhow::Result;
use hashtree_core::{from_hex, to_hex, types::Hash};
use heed::RwTxn;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::ops::Bound;

pub(super) const DEFAULT_BLOB_MIME_TYPE: &str = "application/octet-stream";
pub(super) const TIMELINE_KEY_LEN: usize = 72;
pub(super) const TIMELINE_READY_KEY: &[u8] = b"\0timeline_v1_ready";
const TIMELINE_CURSOR_KEY: &[u8] = b"\0timeline_v1_cursor";
const TIMELINE_LEGACY_DONE_KEY: &[u8] = b"\0timeline_v1_legacy_done";
const TIMELINE_LEGACY_CURSOR_KEY: &[u8] = b"\0timeline_v1_legacy_cursor";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineBackfillStep {
    pub migrated: usize,
    pub done: bool,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct BoundedTimelineEntry {
    uploaded: u64,
    sha256: [u8; 32],
    size: u64,
    mime_type: String,
}

impl Ord for BoundedTimelineEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap on (uploaded, Reverse(sha256)) inside Rust's max-heap BinaryHeap:
        // the oldest (smallest uploaded, or largest sha256 on tie) sits at the top
        // so `pop()` evicts the worst candidate when the heap exceeds `limit`.
        other
            .uploaded
            .cmp(&self.uploaded)
            .then_with(|| self.sha256.cmp(&other.sha256))
    }
}

impl PartialOrd for BoundedTimelineEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub(super) fn pubkey_timeline_key(
    pubkey: &[u8; 32],
    uploaded: u64,
    sha256: &[u8; 32],
) -> [u8; TIMELINE_KEY_LEN] {
    let mut key = [0u8; TIMELINE_KEY_LEN];
    key[..32].copy_from_slice(pubkey);
    key[32..40].copy_from_slice(&(!uploaded).to_be_bytes());
    key[40..72].copy_from_slice(sha256);
    key
}

fn decode_timeline_key(key: &[u8]) -> Option<(u64, [u8; 32])> {
    if key.len() != TIMELINE_KEY_LEN {
        return None;
    }
    let inverted = u64::from_be_bytes(key[32..40].try_into().ok()?);
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&key[40..72]);
    Some((!inverted, sha256))
}

pub(super) fn encode_timeline_value(size: u64, mime_type: &str) -> Vec<u8> {
    let custom_mime = if mime_type.is_empty() || mime_type == DEFAULT_BLOB_MIME_TYPE {
        ""
    } else {
        mime_type
    };
    let mut out = Vec::with_capacity(8 + custom_mime.len());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(custom_mime.as_bytes());
    out
}

fn decode_timeline_value(bytes: &[u8]) -> Option<(u64, String)> {
    if bytes.len() < 8 {
        return None;
    }
    let size = u64::from_le_bytes(bytes[..8].try_into().ok()?);
    let mime_type = if bytes.len() == 8 {
        DEFAULT_BLOB_MIME_TYPE.to_string()
    } else {
        std::str::from_utf8(&bytes[8..])
            .ok()
            .filter(|mime| !mime.is_empty())
            .unwrap_or(DEFAULT_BLOB_MIME_TYPE)
            .to_string()
    };
    Some((size, mime_type))
}

fn matches_time_bounds(uploaded: u64, since: Option<u64>, until: Option<u64>) -> bool {
    if let Some(since) = since {
        if uploaded < since {
            return false;
        }
    }
    if let Some(until) = until {
        if uploaded > until {
            return false;
        }
    }
    true
}

fn push_bounded(
    heap: &mut BinaryHeap<BoundedTimelineEntry>,
    limit: usize,
    entry: BoundedTimelineEntry,
) {
    if heap.len() < limit {
        heap.push(entry);
    } else if let Some(worst) = heap.peek() {
        // Keep `entry` if it ranks ahead of `worst` (higher uploaded, or lower sha256 on tie).
        if entry.uploaded > worst.uploaded
            || (entry.uploaded == worst.uploaded && entry.sha256 < worst.sha256)
        {
            heap.pop();
            heap.push(entry);
        }
    }
}

impl HashtreeStore {
    pub(super) fn put_pubkey_blob_timeline_entry(
        &self,
        wtxn: &mut RwTxn<'_>,
        pubkey: &[u8; 32],
        sha256: &[u8; 32],
        uploaded: u64,
        size: u64,
        mime_type: &str,
    ) -> Result<()> {
        let key = pubkey_timeline_key(pubkey, uploaded, sha256);
        let value = encode_timeline_value(size, mime_type);
        self.pubkey_blob_timeline.put(wtxn, &key[..], &value)?;
        Ok(())
    }

    pub(super) fn delete_pubkey_blob_timeline_entry(
        &self,
        wtxn: &mut RwTxn<'_>,
        pubkey: &[u8; 32],
        sha256: &[u8; 32],
        uploaded: u64,
    ) -> Result<()> {
        let key = pubkey_timeline_key(pubkey, uploaded, sha256);
        self.pubkey_blob_timeline.delete(wtxn, &key[..])?;
        Ok(())
    }

    pub fn is_pubkey_blob_timeline_ready(&self) -> Result<bool> {
        let rtxn = self.env.read_txn()?;
        Ok(self
            .pubkey_blob_timeline
            .get(&rtxn, TIMELINE_READY_KEY)?
            .is_some())
    }

    /// Backfill up to `max_entries` legacy ownership rows into `pubkey_blob_timeline`.
    /// Resumable across commits and restarts; safe under concurrent uploads and deletes.
    pub fn backfill_pubkey_blob_timeline_step(
        &self,
        max_entries: usize,
    ) -> Result<TimelineBackfillStep> {
        let max_entries = max_entries.max(1);
        if self.is_pubkey_blob_timeline_ready()? {
            return Ok(TimelineBackfillStep {
                migrated: 0,
                done: true,
            });
        }

        // Phase 1: legacy `pubkey_blobs` (pubkey -> JSON Vec<BlobMetadata>)
        let legacy_done = {
            let rtxn = self.env.read_txn()?;
            self.pubkey_blob_timeline
                .get(&rtxn, TIMELINE_LEGACY_DONE_KEY)?
                .is_some()
        };
        if !legacy_done {
            return self.backfill_legacy_pubkey_blobs_step(max_entries);
        }

        // Phase 2: `pubkey_blob_index` (pubkey || sha256 -> BlobMetadata JSON)
        let (rows, last_key, reached_end) = {
            let rtxn = self.env.read_txn()?;
            let cursor = self
                .pubkey_blob_timeline
                .get(&rtxn, TIMELINE_CURSOR_KEY)?
                .map(|bytes| bytes.to_vec());

            let iter = match cursor.as_deref() {
                Some(cursor) => self
                    .pubkey_blob_index
                    .range(&rtxn, &(Bound::Excluded(cursor), Bound::Unbounded))?,
                None => self
                    .pubkey_blob_index
                    .range(&rtxn, &(Bound::Unbounded, Bound::Unbounded))?,
            };

            let mut rows = Vec::with_capacity(max_entries.min(10_000));
            let mut last_key: Option<Vec<u8>> = None;
            let mut scanned = 0usize;
            let mut cached_pubkey: Option<[u8; 32]> = None;
            let mut cached_legacy_hashes: HashSet<[u8; 32]> = HashSet::new();

            for item in iter {
                let (key, metadata_bytes) = item?;
                scanned += 1;
                last_key = Some(key.to_vec());

                if key.len() == 64 {
                    let mut pubkey = [0u8; 32];
                    pubkey.copy_from_slice(&key[..32]);
                    let mut sha256 = [0u8; 32];
                    sha256.copy_from_slice(&key[32..64]);

                    if cached_pubkey != Some(pubkey) {
                        cached_pubkey = Some(pubkey);
                        cached_legacy_hashes.clear();
                        if let Some(legacy_bytes) = self.pubkey_blobs.get(&rtxn, &pubkey[..])? {
                            if let Ok(legacy_blobs) =
                                serde_json::from_slice::<Vec<BlobMetadata>>(legacy_bytes)
                            {
                                for blob in legacy_blobs {
                                    if let Ok(hash) = from_hex(&blob.sha256) {
                                        cached_legacy_hashes.insert(hash);
                                    }
                                }
                            }
                        }
                    }

                    if !cached_legacy_hashes.contains(&sha256) {
                        if let Ok(metadata) = serde_json::from_slice::<BlobMetadata>(metadata_bytes)
                        {
                            rows.push((
                                pubkey,
                                sha256,
                                metadata.uploaded,
                                metadata.size,
                                metadata.mime_type,
                            ));
                        }
                    }
                }

                if scanned >= max_entries {
                    break;
                }
            }

            (rows, last_key, scanned < max_entries)
        };

        let mut wtxn = self.env.write_txn()?;
        let mut migrated = 0usize;
        for (pubkey, sha256, uploaded, size, mime_type) in rows {
            let owner_key = Self::blob_owner_key(&sha256, &pubkey);
            if self.blob_owners.get(&wtxn, &owner_key[..])?.is_some() {
                self.put_pubkey_blob_timeline_entry(
                    &mut wtxn, &pubkey, &sha256, uploaded, size, &mime_type,
                )?;
                migrated += 1;
            }
        }

        if reached_end {
            self.pubkey_blob_timeline
                .delete(&mut wtxn, TIMELINE_CURSOR_KEY)?;
            self.pubkey_blob_timeline
                .delete(&mut wtxn, TIMELINE_LEGACY_DONE_KEY)?;
            self.pubkey_blob_timeline
                .delete(&mut wtxn, TIMELINE_LEGACY_CURSOR_KEY)?;
            self.pubkey_blob_timeline
                .put(&mut wtxn, TIMELINE_READY_KEY, &b"1"[..])?;
            wtxn.commit()?;
            return Ok(TimelineBackfillStep {
                migrated,
                done: true,
            });
        }

        if let Some(last_key) = last_key {
            self.pubkey_blob_timeline
                .put(&mut wtxn, TIMELINE_CURSOR_KEY, &last_key)?;
        }
        wtxn.commit()?;

        Ok(TimelineBackfillStep {
            migrated,
            done: false,
        })
    }

    fn backfill_legacy_pubkey_blobs_step(
        &self,
        max_entries: usize,
    ) -> Result<TimelineBackfillStep> {
        let (rows, last_pubkey, reached_end) = {
            let rtxn = self.env.read_txn()?;
            let cursor = self
                .pubkey_blob_timeline
                .get(&rtxn, TIMELINE_LEGACY_CURSOR_KEY)?
                .map(|bytes| bytes.to_vec());
            let iter = match cursor.as_deref() {
                Some(cursor) => self
                    .pubkey_blobs
                    .range(&rtxn, &(Bound::Excluded(cursor), Bound::Unbounded))?,
                None => self
                    .pubkey_blobs
                    .range(&rtxn, &(Bound::Unbounded, Bound::Unbounded))?,
            };

            let mut rows = Vec::new();
            let mut last_pubkey: Option<Vec<u8>> = None;
            let mut hit_limit = false;

            for item in iter {
                let (key, blobs_bytes) = item?;
                last_pubkey = Some(key.to_vec());
                if key.len() == 32 {
                    let mut pubkey = [0u8; 32];
                    pubkey.copy_from_slice(key);
                    if let Ok(blobs) = serde_json::from_slice::<Vec<BlobMetadata>>(blobs_bytes) {
                        for blob in blobs {
                            if let Ok(sha256) = from_hex(&blob.sha256) {
                                rows.push((
                                    pubkey,
                                    sha256,
                                    blob.uploaded,
                                    blob.size,
                                    blob.mime_type,
                                ));
                            }
                        }
                    }
                }
                if rows.len() >= max_entries {
                    hit_limit = true;
                    break;
                }
            }

            (rows, last_pubkey, !hit_limit)
        };

        let mut wtxn = self.env.write_txn()?;
        let mut migrated = 0usize;
        for (pubkey, sha256, uploaded, size, mime_type) in rows {
            let owner_key = Self::blob_owner_key(&sha256, &pubkey);
            if self.blob_owners.get(&wtxn, &owner_key[..])?.is_some() {
                self.put_pubkey_blob_timeline_entry(
                    &mut wtxn, &pubkey, &sha256, uploaded, size, &mime_type,
                )?;
                migrated += 1;
            }
        }

        if reached_end {
            self.pubkey_blob_timeline
                .delete(&mut wtxn, TIMELINE_LEGACY_CURSOR_KEY)?;
            self.pubkey_blob_timeline
                .put(&mut wtxn, TIMELINE_LEGACY_DONE_KEY, &b"1"[..])?;
        } else if let Some(last_pubkey) = last_pubkey {
            self.pubkey_blob_timeline
                .put(&mut wtxn, TIMELINE_LEGACY_CURSOR_KEY, &last_pubkey)?;
        }
        wtxn.commit()?;

        Ok(TimelineBackfillStep {
            migrated,
            done: false,
        })
    }

    /// Run timeline backfill to completion. Intended for tests and maintenance.
    pub fn backfill_pubkey_blob_timeline_all(&self) -> Result<usize> {
        let mut total = 0usize;
        loop {
            let step = self.backfill_pubkey_blob_timeline_step(10_000)?;
            total = total.saturating_add(step.migrated);
            if step.done {
                return Ok(total);
            }
        }
    }

    /// Paginated Blossom `/list/<pubkey>` query ordered by `uploaded` descending.
    /// Uses O(limit) timeline range scans once ready, and a bounded O(limit)-memory
    /// heap scan while an existing store is backfilling.
    pub fn list_blobs_by_pubkey_page(
        &self,
        pubkey: &[u8; 32],
        since: Option<u64>,
        until: Option<u64>,
        limit: usize,
    ) -> Result<Vec<BlobDescriptor>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if let (Some(since), Some(until)) = (since, until) {
            if since > until {
                return Ok(Vec::new());
            }
        }

        let rtxn = self.env.read_txn()?;
        if self
            .pubkey_blob_timeline
            .get(&rtxn, TIMELINE_READY_KEY)?
            .is_some()
        {
            let start = pubkey_timeline_key(pubkey, until.unwrap_or(u64::MAX), &[0u8; 32]);
            let end = pubkey_timeline_key(pubkey, since.unwrap_or(0), &[0xffu8; 32]);
            let mut results = Vec::with_capacity(limit.min(1000));
            for item in self.pubkey_blob_timeline.range(
                &rtxn,
                &(Bound::Included(&start[..]), Bound::Included(&end[..])),
            )? {
                let (key, value) = item?;
                let Some((uploaded, sha256)) = decode_timeline_key(key) else {
                    continue;
                };
                let Some((size, mime_type)) = decode_timeline_value(value) else {
                    continue;
                };
                let sha256_hex = to_hex(&sha256);
                results.push(BlobDescriptor {
                    url: format!("/{sha256_hex}"),
                    sha256: sha256_hex,
                    size,
                    mime_type,
                    uploaded,
                });
                if results.len() >= limit {
                    break;
                }
            }
            return Ok(results);
        }

        // Bounded-memory fallback while an existing store's timeline backfill runs.
        let mut heap: BinaryHeap<BoundedTimelineEntry> = BinaryHeap::with_capacity(limit + 1);
        let mut legacy_seen: HashSet<[u8; 32]> = HashSet::new();

        if let Some(legacy_bytes) = self.pubkey_blobs.get(&rtxn, pubkey)? {
            if let Ok(legacy_blobs) = serde_json::from_slice::<Vec<BlobMetadata>>(legacy_bytes) {
                for blob in legacy_blobs {
                    let Ok(sha256) = from_hex(&blob.sha256) else {
                        continue;
                    };
                    if legacy_seen.insert(sha256)
                        && matches_time_bounds(blob.uploaded, since, until)
                    {
                        push_bounded(
                            &mut heap,
                            limit,
                            BoundedTimelineEntry {
                                uploaded: blob.uploaded,
                                sha256,
                                size: blob.size,
                                mime_type: blob.mime_type,
                            },
                        );
                    }
                }
            }
        }

        for item in self.pubkey_blob_index.prefix_iter(&rtxn, pubkey)? {
            let (key, metadata_bytes) = item?;
            if key.len() != 64 {
                continue;
            }
            let mut sha256 = [0u8; 32];
            sha256.copy_from_slice(&key[32..64]);
            if !legacy_seen.is_empty() && legacy_seen.contains(&sha256) {
                continue;
            }
            let Ok(metadata) = serde_json::from_slice::<BlobMetadata>(metadata_bytes) else {
                continue;
            };
            if matches_time_bounds(metadata.uploaded, since, until) {
                push_bounded(
                    &mut heap,
                    limit,
                    BoundedTimelineEntry {
                        uploaded: metadata.uploaded,
                        sha256,
                        size: metadata.size,
                        mime_type: metadata.mime_type,
                    },
                );
            }
        }

        let mut selected = heap.into_vec();
        selected.sort_by(|a, b| {
            b.uploaded
                .cmp(&a.uploaded)
                .then_with(|| a.sha256.cmp(&b.sha256))
        });

        Ok(selected
            .into_iter()
            .map(|entry| {
                let sha256_hex = to_hex(&entry.sha256);
                BlobDescriptor {
                    url: format!("/{sha256_hex}"),
                    sha256: sha256_hex,
                    size: entry.size,
                    mime_type: entry.mime_type,
                    uploaded: entry.uploaded,
                }
            })
            .collect())
    }

    /// Batch-check which sorted unique hashes are both owned by `pubkey` and present locally.
    pub fn owned_present_hashes_for_pubkey(
        &self,
        pubkey: &[u8; 32],
        sorted_unique_hashes: &[Hash],
    ) -> Result<Vec<bool>> {
        if sorted_unique_hashes.is_empty() {
            return Ok(Vec::new());
        }

        let owned_candidates: Vec<(usize, Hash)> = {
            let rtxn = self.env.read_txn()?;
            let mut owned = Vec::new();
            for (index, hash) in sorted_unique_hashes.iter().enumerate() {
                let owner_key = Self::blob_owner_key(hash, pubkey);
                if self.blob_owners.get(&rtxn, &owner_key[..])?.is_some() {
                    owned.push((index, *hash));
                }
            }
            owned
        };

        let mut result = vec![false; sorted_unique_hashes.len()];
        if owned_candidates.is_empty() {
            return Ok(result);
        }

        let lookup_hashes: Vec<Hash> = owned_candidates.iter().map(|(_, hash)| *hash).collect();
        let present = self
            .router
            .existing_local_hashes_in_sorted_candidates(&lookup_hashes)
            .map_err(|error| anyhow::anyhow!("Failed to verify owned blob presence: {error}"))?;

        for ((index, _), is_present) in owned_candidates.into_iter().zip(present) {
            result[index] = is_present;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_core::sha256;
    use tempfile::TempDir;

    fn seed_legacy_entry(
        store: &HashtreeStore,
        pubkey: &[u8; 32],
        hash: &[u8; 32],
        uploaded: u64,
        size: u64,
        in_legacy_blob_list: bool,
    ) {
        let mut wtxn = store.env.write_txn().unwrap();
        let owner_key = HashtreeStore::blob_owner_key(hash, pubkey);
        store
            .blob_owners
            .put(&mut wtxn, &owner_key[..], &())
            .unwrap();
        let metadata = BlobMetadata {
            sha256: to_hex(hash),
            size,
            mime_type: DEFAULT_BLOB_MIME_TYPE.to_string(),
            uploaded,
        };
        if in_legacy_blob_list {
            let mut list: Vec<BlobMetadata> = store
                .pubkey_blobs
                .get(&wtxn, pubkey)
                .unwrap()
                .and_then(|bytes| serde_json::from_slice(bytes).ok())
                .unwrap_or_default();
            list.push(metadata.clone());
            store
                .pubkey_blobs
                .put(&mut wtxn, pubkey, &serde_json::to_vec(&list).unwrap())
                .unwrap();
        }
        let index_key = HashtreeStore::pubkey_blob_key(pubkey, hash);
        store
            .pubkey_blob_index
            .put(
                &mut wtxn,
                &index_key[..],
                &serde_json::to_vec(&metadata).unwrap(),
            )
            .unwrap();
        wtxn.commit().unwrap();
    }

    #[test]
    fn fresh_store_timeline_paginates_and_tracks_deletes() {
        let dir = TempDir::new().unwrap();
        let store = HashtreeStore::new(dir.path()).unwrap();
        assert!(store.is_pubkey_blob_timeline_ready().unwrap());

        let owner = [0x11u8; 32];
        let other = [0x22u8; 32];
        let blobs: Vec<Vec<u8>> = (0..5)
            .map(|i| format!("timeline-blob-{i}").into_bytes())
            .collect();
        let mut hashes = Vec::new();
        for (idx, body) in blobs.iter().enumerate() {
            let hash = sha256(body);
            hashes.push(hash);
            store.put_cached_blob(body).unwrap();
            let mut wtxn = store.env.write_txn().unwrap();
            let owner_key = HashtreeStore::blob_owner_key(&hash, &owner);
            store
                .blob_owners
                .put(&mut wtxn, &owner_key[..], &())
                .unwrap();
            let uploaded = 1_000 + (idx as u64) * 10;
            let metadata = BlobMetadata {
                sha256: to_hex(&hash),
                size: body.len() as u64,
                mime_type: DEFAULT_BLOB_MIME_TYPE.to_string(),
                uploaded,
            };
            store
                .pubkey_blob_index
                .put(
                    &mut wtxn,
                    &HashtreeStore::pubkey_blob_key(&owner, &hash)[..],
                    &serde_json::to_vec(&metadata).unwrap(),
                )
                .unwrap();
            store
                .put_pubkey_blob_timeline_entry(
                    &mut wtxn,
                    &owner,
                    &hash,
                    uploaded,
                    metadata.size,
                    &metadata.mime_type,
                )
                .unwrap();
            wtxn.commit().unwrap();
        }
        store.put_owned_blob(b"other-owner-blob", &other).unwrap();

        let top_two = store
            .list_blobs_by_pubkey_page(&owner, None, None, 2)
            .unwrap();
        assert_eq!(top_two.len(), 2);
        assert_eq!(top_two[0].uploaded, 1_040);
        assert_eq!(top_two[1].uploaded, 1_030);

        let window = store
            .list_blobs_by_pubkey_page(&owner, Some(1_010), Some(1_030), 10)
            .unwrap();
        let window_ts: Vec<u64> = window.iter().map(|b| b.uploaded).collect();
        assert_eq!(window_ts, vec![1_030, 1_020, 1_010]);

        // Delete middle item and confirm it disappears immediately from timeline.
        assert!(store.delete_blossom_blob(&hashes[2], &owner).unwrap());
        let after_delete = store
            .list_blobs_by_pubkey_page(&owner, Some(1_010), Some(1_030), 10)
            .unwrap();
        let after_ts: Vec<u64> = after_delete.iter().map(|b| b.uploaded).collect();
        assert_eq!(after_ts, vec![1_030, 1_010]);
    }

    #[test]
    fn legacy_backfill_matches_bounded_fallback_and_handles_concurrent_delete() {
        let dir = TempDir::new().unwrap();
        let store = HashtreeStore::new(dir.path()).unwrap();

        // Simulate a pre-upgrade store where timeline is not ready yet.
        {
            let mut wtxn = store.env.write_txn().unwrap();
            store.pubkey_blob_timeline.clear(&mut wtxn).unwrap();
            wtxn.commit().unwrap();
        }
        assert!(!store.is_pubkey_blob_timeline_ready().unwrap());

        let owner = [0x33u8; 32];
        let mut hashes = Vec::new();
        for idx in 0..6u64 {
            let body = format!("legacy-blob-{idx}").into_bytes();
            let hash = sha256(&body);
            store.put_cached_blob(&body).unwrap();
            hashes.push(hash);
            // Put idx 0 & 1 into legacy pubkey_blobs + index; idx 2..5 into index only.
            seed_legacy_entry(
                &store,
                &owner,
                &hash,
                2_000 + idx * 5,
                body.len() as u64,
                idx < 2,
            );
        }

        // Bounded-heap fallback before backfill completes.
        let fallback_page = store
            .list_blobs_by_pubkey_page(&owner, Some(2_005), Some(2_020), 3)
            .unwrap();
        let fallback_ids: Vec<(u64, String)> = fallback_page
            .iter()
            .map(|b| (b.uploaded, b.sha256.clone()))
            .collect();
        assert_eq!(fallback_ids.len(), 3);
        assert_eq!(fallback_ids[0].0, 2_020);
        assert_eq!(fallback_ids[1].0, 2_015);
        assert_eq!(fallback_ids[2].0, 2_010);

        // Remove owner record for idx 3 before backfill reaches it (concurrent delete).
        {
            let mut wtxn = store.env.write_txn().unwrap();
            let key = HashtreeStore::blob_owner_key(&hashes[3], &owner);
            store.blob_owners.delete(&mut wtxn, &key[..]).unwrap();
            wtxn.commit().unwrap();
        }

        // Run chunked backfill with tiny step size to exercise cursor persistence.
        let mut steps = 0usize;
        loop {
            steps += 1;
            let step = store.backfill_pubkey_blob_timeline_step(2).unwrap();
            if step.done {
                break;
            }
            assert!(steps < 20, "chunked backfill should terminate promptly");
        }
        assert!(steps >= 3, "expected multi-step backfill");
        assert!(store.is_pubkey_blob_timeline_ready().unwrap());

        let indexed_page = store
            .list_blobs_by_pubkey_page(&owner, Some(2_005), Some(2_020), 10)
            .unwrap();
        let indexed_ts: Vec<u64> = indexed_page.iter().map(|b| b.uploaded).collect();
        // idx 3 (uploaded 2015) had its owner removed, so only 2020, 2010, 2005 remain.
        assert_eq!(indexed_ts, vec![2_020, 2_010, 2_005]);
    }

    #[test]
    fn owned_present_hashes_requires_both_owner_and_local_bytes() {
        let dir = TempDir::new().unwrap();
        let store = HashtreeStore::new(dir.path()).unwrap();
        let owner = [0x44u8; 32];
        let other = [0x55u8; 32];

        let owned_body = b"owned-by-self";
        let other_body = b"owned-by-other";
        let cached_body = b"cached-unowned";
        let missing_hash = sha256(b"never-stored");

        store.put_owned_blob(owned_body, &owner).unwrap();
        store.put_owned_blob(other_body, &other).unwrap();
        store.put_cached_blob(cached_body).unwrap();

        let owned_hash = sha256(owned_body);
        let other_hash = sha256(other_body);
        let cached_hash = sha256(cached_body);

        let mut query = vec![owned_hash, other_hash, cached_hash, missing_hash];
        query.sort_unstable();
        let flags = store
            .owned_present_hashes_for_pubkey(&owner, &query)
            .unwrap();

        for (hash, present) in query.iter().zip(flags) {
            assert_eq!(present, *hash == owned_hash, "hash {}", to_hex(hash));
        }
    }
}
