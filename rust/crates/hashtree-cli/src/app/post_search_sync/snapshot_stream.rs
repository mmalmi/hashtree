//! Fast concurrent archive snapshot reader over `by-time`, `by-kind-time`, and
//! `by-author-kind-time` B-trees with key-level seen/noise skipping.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use futures::{stream, StreamExt};
use hashtree_core::{from_hex, Cid, Hash, HashTree, HashTreeConfig};
use hashtree_index::{BTree, BTreeOptions};
use hashtree_nostr::search::is_protocol_noise_kind;
use hashtree_nostr::{
    decode_stored_event_msgpack, NostrEventManifest, NostrEventStore, StoredNostrEvent,
};

use super::http_store::HttpDaemonStore;

pub struct SnapshotReader {
    store: Arc<HttpDaemonStore>,
    tree: Arc<HashTree<HttpDaemonStore>>,
    btree: BTree<HttpDaemonStore>,
    read_concurrency: usize,
}

impl SnapshotReader {
    pub fn new(store: Arc<HttpDaemonStore>, read_concurrency: usize) -> Self {
        let tree = Arc::new(HashTree::new(HashTreeConfig::new(Arc::clone(&store))));
        let btree = BTree::new(Arc::clone(&store), BTreeOptions::default());
        Self {
            store,
            tree,
            btree,
            read_concurrency: read_concurrency.clamp(1, 128),
        }
    }

    pub async fn load_manifest(&self, root: &Cid) -> Result<NostrEventManifest> {
        let events = NostrEventStore::new(Arc::clone(&self.store));
        let manifest = events
            .get_manifest(Some(root))
            .await
            .map_err(|e| anyhow!("load archive manifest failed: {e}"))?;
        if manifest.by_id.is_none()
            || manifest.by_kind_time.is_none()
            || (manifest.by_time.is_none() && manifest.by_author_kind_time.is_none())
        {
            return Err(anyhow!(
                "archive snapshot is missing required Nostr event indexes"
            ));
        }
        Ok(manifest)
    }

    /// Fetch up to `max_scan` newest events from `by-time`, skipping IDs where `should_skip(id)` is true.
    pub async fn fetch_recent_by_time<F>(
        &self,
        manifest: &NostrEventManifest,
        max_scan: usize,
        stop_before: Option<(u64, &str)>,
        mut should_skip: F,
    ) -> Result<(Vec<StoredNostrEvent>, usize, Option<(u64, String)>)>
    where
        F: FnMut(&str) -> bool,
    {
        let Some(by_time) = manifest.by_time.as_ref() else {
            return Ok((Vec::new(), 0, None));
        };
        let mut scanned = 0usize;
        let mut after: Option<String> = None;
        let mut first_seen: Option<(u64, String)> = None;
        let mut to_fetch: Vec<Cid> = Vec::new();
        let page_size = 512usize;

        'outer: while scanned < max_scan {
            let want = (max_scan - scanned).min(page_size);
            let links = self
                .btree
                .range_links_limited_after(by_time, after.as_deref(), None, want)
                .await
                .map_err(|e| anyhow!("by-time range scan failed: {e}"))?;
            if links.is_empty() {
                break;
            }
            for (key, cid) in &links {
                after = Some(key.clone());
                let Some((created_at, event_id)) = parse_time_key(key) else {
                    continue;
                };
                if first_seen.is_none() {
                    first_seen = Some((created_at, event_id.to_owned()));
                }
                if let Some((stop_ts, stop_id)) = stop_before {
                    if created_at < stop_ts || (created_at == stop_ts && event_id >= stop_id) {
                        break 'outer;
                    }
                }
                scanned += 1;
                if !should_skip(event_id) {
                    to_fetch.push(cid.clone());
                }
                if scanned >= max_scan {
                    break 'outer;
                }
            }
            if links.len() < want {
                break;
            }
        }

        let events = self.fetch_event_blobs(to_fetch).await?;
        Ok((events, scanned, first_seen))
    }

    /// Fetch up to `max_scan` newest events of `kind` from `by-kind-time`.
    pub async fn fetch_recent_by_kind(
        &self,
        manifest: &NostrEventManifest,
        kind: u32,
        max_scan: usize,
        stop_before: Option<(u64, &str)>,
    ) -> Result<(Vec<StoredNostrEvent>, Option<(u64, String)>)> {
        let Some(by_kind) = manifest.by_kind_time.as_ref() else {
            return Ok((Vec::new(), None));
        };
        let prefix = format!("{kind:08x}:");
        let end = increment_prefix(&prefix);
        let mut scanned = 0usize;
        let mut after: Option<String> = None;
        let mut first_seen: Option<(u64, String)> = None;
        let mut to_fetch: Vec<Cid> = Vec::new();

        'outer: while scanned < max_scan {
            let want = (max_scan - scanned).min(512);
            let links = if let Some(ref a) = after {
                self.btree
                    .range_links_limited_after(by_kind, Some(a.as_str()), end.as_deref(), want)
                    .await
            } else {
                self.btree
                    .range_links_limited(by_kind, Some(prefix.as_str()), end.as_deref(), want)
                    .await
            }
            .map_err(|e| anyhow!("by-kind-time scan failed: {e}"))?;
            if links.is_empty() {
                break;
            }
            for (key, cid) in &links {
                after = Some(key.clone());
                let Some((created_at, event_id)) = parse_time_key(key) else {
                    continue;
                };
                if first_seen.is_none() {
                    first_seen = Some((created_at, event_id.to_owned()));
                }
                if let Some((stop_ts, stop_id)) = stop_before {
                    if created_at < stop_ts || (created_at == stop_ts && event_id >= stop_id) {
                        break 'outer;
                    }
                }
                scanned += 1;
                to_fetch.push(cid.clone());
                if scanned >= max_scan {
                    break 'outer;
                }
            }
            if links.len() < want {
                break;
            }
        }

        let events = self.fetch_event_blobs(to_fetch).await?;
        Ok((events, first_seen))
    }

    /// Fetch candidate events for one author and single `kind` via `by-author-kind-time`,
    /// optionally resuming after `(created_at, event_id)`.
    pub async fn fetch_author_kind<F>(
        &self,
        manifest: &NostrEventManifest,
        pubkey: &str,
        kind: u32,
        after_cursor: Option<(u64, &str)>,
        max_scan: usize,
        mut should_skip: F,
    ) -> Result<(Vec<StoredNostrEvent>, usize, Option<(u64, String)>)>
    where
        F: FnMut(&str) -> bool,
    {
        let Some(by_akt) = manifest.by_author_kind_time.as_ref() else {
            return Ok((Vec::new(), 0, None));
        };
        let prefix = format!("{pubkey}:{kind:08x}:");
        let end = increment_prefix(&prefix);
        let start_after =
            after_cursor.map(|(ts, id)| format!("{pubkey}:{kind:08x}:{:016x}:{id}", u64::MAX - ts));
        let mut scanned = 0usize;
        let mut after: Option<String> = start_after;
        let mut last_cursor: Option<(u64, String)> = None;
        let mut to_fetch: Vec<Cid> = Vec::new();

        'outer: while scanned < max_scan {
            let want = (max_scan - scanned).min(512);
            let links = if let Some(ref a) = after {
                self.btree
                    .range_links_limited_after(by_akt, Some(a.as_str()), end.as_deref(), want)
                    .await
            } else {
                self.btree
                    .range_links_limited(by_akt, Some(prefix.as_str()), end.as_deref(), want)
                    .await
            }
            .map_err(|e| anyhow!("by-author-kind-time scan failed: {e}"))?;
            if links.is_empty() {
                break;
            }
            for (key, cid) in &links {
                after = Some(key.clone());
                let Some((created_at, event_id)) = parse_time_key(key) else {
                    continue;
                };
                last_cursor = Some((created_at, event_id.to_owned()));
                scanned += 1;
                if !should_skip(event_id) {
                    to_fetch.push(cid.clone());
                }
                if scanned >= max_scan {
                    break 'outer;
                }
            }
            if links.len() < want {
                break;
            }
        }

        let events = self.fetch_event_blobs(to_fetch).await?;
        Ok((events, scanned, last_cursor))
    }

    /// Fetch one page (up to `max_scan` keys) of non-kind-1, non-protocol-noise events for one author
    /// via `by-author-kind-time`, jumping directly over excluded kind ranges in O(log N) B-tree seeks!
    /// Returns `(events, scanned, next_after_key, exhausted)`.
    pub async fn fetch_author_other_kinds_page<F>(
        &self,
        manifest: &NostrEventManifest,
        pubkey: &str,
        after_key: Option<&str>,
        max_scan: usize,
        mut should_skip: F,
    ) -> Result<(Vec<StoredNostrEvent>, usize, Option<String>, bool)>
    where
        F: FnMut(&str) -> bool,
    {
        let Some(by_akt) = manifest.by_author_kind_time.as_ref() else {
            return Ok((Vec::new(), 0, None, true));
        };
        let prefix = format!("{pubkey}:");
        let end = increment_prefix(&prefix);
        let mut scanned = 0usize;
        let mut cursor_start: Option<String> = match after_key {
            Some(k) => Some(k.to_owned()),
            None => Some(prefix),
        };
        let mut use_after = after_key.is_some();
        let mut exhausted = false;
        let mut to_fetch: Vec<Cid> = Vec::new();

        'outer: while scanned < max_scan {
            let want = (max_scan - scanned).min(256);
            let links = if use_after {
                self.btree
                    .range_links_limited_after(
                        by_akt,
                        cursor_start.as_deref(),
                        end.as_deref(),
                        want,
                    )
                    .await
            } else {
                self.btree
                    .range_links_limited(by_akt, cursor_start.as_deref(), end.as_deref(), want)
                    .await
            }
            .map_err(|e| anyhow!("by-author-kind-time other-kinds scan failed: {e}"))?;
            if links.is_empty() {
                exhausted = true;
                break;
            }
            let mut jumped = false;
            for (key, cid) in &links {
                if let Some(kind) = parse_author_kind_from_key(key) {
                    if kind == 1 || is_protocol_noise_kind(kind) {
                        // Jump past the entire excluded kind range in one B-tree seek!
                        cursor_start = Some(format!("{pubkey}:{:08x}:", kind.saturating_add(1)));
                        use_after = false;
                        jumped = true;
                        break;
                    }
                }
                cursor_start = Some(key.clone());
                use_after = true;
                let Some((_, event_id)) = parse_time_key(key) else {
                    continue;
                };
                scanned += 1;
                if !should_skip(event_id) {
                    to_fetch.push(cid.clone());
                }
                if scanned >= max_scan {
                    break 'outer;
                }
            }
            if !jumped && links.len() < want {
                exhausted = true;
                break;
            }
        }

        let events = self.fetch_event_blobs(to_fetch).await?;
        let next_cursor = if use_after { cursor_start } else { None };
        Ok((events, scanned, next_cursor, exhausted))
    }

    /// Concurrently warm the local LRU cache with the first `by-author-kind-time` B-tree pages
    /// and unseen event blobs for a window of upcoming authors (raising daemon/disk queue depth
    /// from 1 to `concurrency` while keeping admission strictly deterministic in WoT order).
    pub async fn prefetch_author_window(
        &self,
        manifest: &NostrEventManifest,
        pubkeys: &[String],
        seen_set: &HashSet<Hash>,
        concurrency: usize,
    ) {
        let Some(by_akt) = manifest.by_author_kind_time.as_ref() else {
            return;
        };
        if pubkeys.is_empty() {
            return;
        }
        let blob_batches: Vec<Vec<Hash>> = stream::iter(pubkeys.iter().cloned())
            .map(|pubkey| {
                let by_akt = by_akt.clone();
                async move {
                    let k1_prefix = format!("{pubkey}:{:08x}:", 1u32);
                    let k1_end = increment_prefix(&k1_prefix);
                    let other_prefix = format!("{pubkey}:");
                    let other_end = increment_prefix(&other_prefix);

                    let (k1_res, other_res) = tokio::join!(
                        self.btree.range_links_limited(
                            &by_akt,
                            Some(k1_prefix.as_str()),
                            k1_end.as_deref(),
                            256,
                        ),
                        self.btree.range_links_limited(
                            &by_akt,
                            Some(other_prefix.as_str()),
                            other_end.as_deref(),
                            64,
                        ),
                    );
                    let mut hashes = Vec::new();
                    if let Ok(links) = k1_res {
                        for (key, cid) in links {
                            if let Some((_, id)) = parse_time_key(&key) {
                                if from_hex(id).is_ok_and(|h| !seen_set.contains(&h)) {
                                    hashes.push(cid.hash);
                                }
                            }
                        }
                    }
                    if let Ok(links) = other_res {
                        for (key, cid) in links {
                            if let Some(kind) = parse_author_kind_from_key(&key) {
                                if kind == 1 || is_protocol_noise_kind(kind) {
                                    continue;
                                }
                            }
                            if let Some((_, id)) = parse_time_key(&key) {
                                if from_hex(id).is_ok_and(|h| !seen_set.contains(&h)) {
                                    hashes.push(cid.hash);
                                }
                            }
                        }
                    }
                    hashes
                }
            })
            .buffer_unordered(concurrency.clamp(1, 32))
            .collect()
            .await;

        let all_hashes: Vec<Hash> = blob_batches.into_iter().flatten().collect();
        if !all_hashes.is_empty() {
            self.store.prefetch_many(&all_hashes).await;
        }
    }

    async fn fetch_event_blobs(&self, cids: Vec<Cid>) -> Result<Vec<StoredNostrEvent>> {
        if cids.is_empty() {
            return Ok(Vec::new());
        }
        let hashes: Vec<Hash> = cids.iter().map(|c| c.hash).collect();
        self.store.prefetch_many(&hashes).await;
        let tree = Arc::clone(&self.tree);
        let results: Vec<Result<StoredNostrEvent>> = stream::iter(cids)
            .map(|cid| {
                let tree = Arc::clone(&tree);
                async move {
                    let bytes = tree
                        .get(&cid, None)
                        .await
                        .map_err(|e| anyhow!("fetch event blob failed: {e}"))?
                        .ok_or_else(|| anyhow!("stored Nostr event blob missing"))?;
                    decode_stored_event_msgpack(&bytes)
                        .map_err(|e| anyhow!("decode stored event msgpack failed: {e}"))
                }
            })
            .buffered(self.read_concurrency)
            .collect()
            .await;

        let mut events = Vec::with_capacity(results.len());
        for res in results {
            events.push(res?);
        }
        Ok(events)
    }
}

fn parse_time_key(key: &str) -> Option<(u64, &str)> {
    let last_colon = key.rfind(':')?;
    let event_id = &key[last_colon + 1..];
    if event_id.len() != 64 || !event_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let before = &key[..last_colon];
    let ts_hex = match before.rfind(':') {
        Some(pos) => &before[pos + 1..],
        None => before,
    };
    if ts_hex.len() != 16 {
        return None;
    }
    let inverted = u64::from_str_radix(ts_hex, 16).ok()?;
    Some((u64::MAX - inverted, event_id))
}

fn parse_author_kind_from_key(key: &str) -> Option<u32> {
    // Format: `{64-hex pubkey}:{8-hex kind}:{16-hex inverted_ts}:{64-hex id}`
    if key.len() < 74 || key.as_bytes()[64] != b':' || key.as_bytes()[73] != b':' {
        return None;
    }
    u32::from_str_radix(&key[65..73], 16).ok()
}

fn increment_prefix(prefix: &str) -> Option<String> {
    let mut bytes = prefix.as_bytes().to_vec();
    while let Some(last) = bytes.pop() {
        if last < 0xFF {
            bytes.push(last + 1);
            if let Ok(s) = String::from_utf8(bytes.clone()) {
                return Some(s);
            }
        }
    }
    None
}
