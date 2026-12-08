//! SQLite state compatibility layer + sharded local filesystem block store
//! matching `sync-social-post-search.ts` (`state.sqlite` + `blocks/<h0..2>/<h2..4>/<h4..64>`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use hashtree_core::{
    decode_tree_node, from_hex, nhash_decode, to_hex, Hash, LinkType, Store, StoreError,
};
use hashtree_fs::FsBlobStore;
use hashtree_index::routed::LeveledRunState;
use rusqlite::{params, Connection, OptionalExtension};

/// Local sharded block store (`blocks/<h[0..2]>/<h[2..4]>/<h[4..64]>`) compatible with
/// `FilesystemBlockStore` from `iris-social`, backed by optimized `FsBlobStore`.
#[derive(Clone)]
pub struct ShardedFsStore {
    inner: Arc<FsBlobStore>,
}

impl ShardedFsStore {
    pub fn new(root: PathBuf) -> Result<Self> {
        let inner = FsBlobStore::new(&root)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    pub fn get_sync(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get_sync(hash)
    }

    pub fn get_many_sync(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.inner.get_many_sync(hashes)
    }

    pub fn prune_unreachable(&self, reachable: &[Hash]) -> usize {
        let keep: HashSet<Hash> = reachable.iter().copied().collect();
        let Ok(all_hashes) = self.inner.list() else {
            return 0;
        };
        let to_delete: Vec<Hash> = all_hashes
            .into_iter()
            .filter(|h| !keep.contains(h))
            .collect();
        if to_delete.is_empty() {
            return 0;
        }
        self.inner.delete_many_sync(&to_delete).unwrap_or(0)
    }
}

#[async_trait]
impl Store for ShardedFsStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.inner.put_sync(hash, &data)
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.inner.put_many_sync(&items)
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get_sync(hash)
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.inner.get_many_sync(hashes)
    }

    async fn get_range(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get_range_sync(hash, start, end_inclusive)
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        self.inner.blob_size_sync(hash)
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        Ok(self.inner.exists(hash))
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        self.inner.has_many_sync(hashes)
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.inner.delete_sync(hash)
    }

    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        self.inner.delete_many_sync(&hashes)
    }
}

#[derive(Debug, Clone)]
pub struct KindCursorRow {
    pub kind: i64,
    pub newest_created_at: Option<u64>,
    pub newest_event_id: Option<String>,
    pub oldest_created_at: Option<u64>,
    pub oldest_event_id: Option<String>,
    pub backfill_done: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct AuthorBackfillRecord {
    pub scanned_at: u64,
    pub events_found: u64,
    pub hit_cap: bool,
}

#[derive(Debug, Clone)]
pub struct BatchMetaRow {
    pub kinds: Vec<u32>,
    pub since: u64,
    pub until: u64,
}

/// Exclusive process lock (`flock`) preventing concurrent writers on `state.sqlite`.
pub struct ExclusiveWorkLock {
    _file: File,
}

impl ExclusiveWorkLock {
    pub fn acquire(db_path: &Path) -> Result<Self> {
        let lock_path = db_path.with_extension("sqlite.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("open lock file {}", lock_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                return Err(anyhow!(
                    "another post-search sync process holds lock {}",
                    lock_path.display()
                ));
            }
        }
        Ok(Self { _file: file })
    }
}

pub struct StateDb {
    conn: Connection,
    seen_set: HashSet<Hash>,
    deleted_set: HashSet<String>,
}

impl StateDb {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("open sqlite state {}", path.display()))?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 10000;
            PRAGMA cache_size = -65536;
            PRAGMA temp_store = MEMORY;
            PRAGMA mmap_size = 268435456;
            CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS seen_events (id TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS deleted_events (key TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS author_counts (pubkey TEXT PRIMARY KEY, count INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS author_other_counts (pubkey TEXT PRIMARY KEY, count INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS author_backfill (
                pubkey TEXT PRIMARY KEY,
                scanned_at INTEGER NOT NULL,
                events_found INTEGER NOT NULL,
                hit_cap INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS kind_cursors (
                kind INTEGER PRIMARY KEY,
                newest_created_at INTEGER,
                newest_event_id TEXT,
                oldest_created_at INTEGER,
                oldest_event_id TEXT,
                backfill_done INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS uploaded_blocks (hash TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS block_children (hash TEXT PRIMARY KEY, children TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS batch_meta (
                batch INTEGER PRIMARY KEY,
                kinds TEXT NOT NULL,
                since INTEGER NOT NULL,
                until INTEGER NOT NULL
            );
            "#,
        )?;
        let mut seen_set = HashSet::new();
        {
            let mut stmt = conn.prepare("SELECT id FROM seen_events")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let id: String = r.get(0)?;
                if let Ok(h) = from_hex(&id) {
                    seen_set.insert(h);
                }
            }
        }
        let mut deleted_set = HashSet::new();
        {
            let mut stmt = conn.prepare("SELECT key FROM deleted_events")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let key: String = r.get(0)?;
                deleted_set.insert(key);
            }
        }
        Ok(Self {
            conn,
            seen_set,
            deleted_set,
        })
    }

    pub fn seen_set(&self) -> &HashSet<Hash> {
        &self.seen_set
    }

    pub fn get_meta_json<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let raw: Option<String> = self
            .conn
            .query_row("SELECT v FROM meta WHERE k = ?1", [key], |row| row.get(0))
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn set_meta_json<T: serde::Serialize>(&self, key: &str, value: &T) -> Result<()> {
        let encoded = serde_json::to_string(value)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)",
            params![key, encoded],
        )?;
        Ok(())
    }

    pub fn get_kind_cursor(&self, kind: i64) -> Result<KindCursorRow> {
        let row = self
            .conn
            .query_row(
                "SELECT kind, newest_created_at, newest_event_id, oldest_created_at, oldest_event_id, backfill_done FROM kind_cursors WHERE kind = ?1",
                [kind],
                |r| {
                    Ok(KindCursorRow {
                        kind: r.get(0)?,
                        newest_created_at: r.get::<_, Option<i64>>(1)?.map(|v| v as u64),
                        newest_event_id: r.get(2)?,
                        oldest_created_at: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
                        oldest_event_id: r.get(4)?,
                        backfill_done: r.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or(KindCursorRow {
            kind,
            newest_created_at: None,
            newest_event_id: None,
            oldest_created_at: None,
            oldest_event_id: None,
            backfill_done: 0,
        }))
    }

    pub fn save_kind_cursor(&self, row: &KindCursorRow) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO kind_cursors (kind, newest_created_at, newest_event_id, oldest_created_at, oldest_event_id, backfill_done) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                row.kind,
                row.newest_created_at.map(|v| v as i64),
                row.newest_event_id,
                row.oldest_created_at.map(|v| v as i64),
                row.oldest_event_id,
                row.backfill_done,
            ],
        )?;
        Ok(())
    }

    pub fn is_seen(&self, id: &str) -> Result<bool> {
        Ok(from_hex(id).is_ok_and(|h| self.seen_set.contains(&h)))
    }

    pub fn is_deleted(&self, key: &str) -> Result<bool> {
        Ok(self.deleted_set.contains(key))
    }

    pub fn author_counts(&self, pubkey: &str) -> Result<(u64, u64)> {
        let total: u64 = self
            .conn
            .prepare_cached("SELECT count FROM author_counts WHERE pubkey = ?1")?
            .query_row([pubkey], |r| r.get::<_, i64>(0))
            .optional()?
            .unwrap_or(0) as u64;
        let other: u64 = self
            .conn
            .prepare_cached("SELECT count FROM author_other_counts WHERE pubkey = ?1")?
            .query_row([pubkey], |r| r.get::<_, i64>(0))
            .optional()?
            .unwrap_or(0) as u64;
        Ok((total, other))
    }

    pub fn load_author_backfill_map(&self) -> Result<HashMap<String, AuthorBackfillRecord>> {
        let mut stmt = self
            .conn
            .prepare("SELECT pubkey, scanned_at, events_found, hit_cap FROM author_backfill")?;
        let mut rows = stmt.query([])?;
        let mut map = HashMap::new();
        while let Some(row) = rows.next()? {
            let pubkey: String = row.get(0)?;
            let scanned_at = row.get::<_, i64>(1)?.max(0) as u64;
            let events_found = row.get::<_, i64>(2)?.max(0) as u64;
            let hit_cap = row.get::<_, i64>(3)? != 0;
            map.insert(
                pubkey,
                AuthorBackfillRecord {
                    scanned_at,
                    events_found,
                    hit_cap,
                },
            );
        }
        Ok(map)
    }

    pub fn save_author_backfill_batch(
        &mut self,
        rows: &[(String, AuthorBackfillRecord)],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO author_backfill (pubkey, scanned_at, events_found, hit_cap) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (pubkey, rec) in rows {
                stmt.execute(params![
                    pubkey,
                    rec.scanned_at as i64,
                    rec.events_found as i64,
                    i64::from(rec.hit_cap),
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn insert_deletion_keys(&mut self, keys: &[String]) -> Result<usize> {
        if keys.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut added = 0usize;
        {
            let mut stmt =
                tx.prepare_cached("INSERT OR IGNORE INTO deleted_events (key) VALUES (?1)")?;
            for k in keys {
                added += stmt.execute([k])?;
            }
        }
        tx.commit()?;
        for k in keys {
            self.deleted_set.insert(k.clone());
        }
        Ok(added)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn commit_batch(
        &mut self,
        events: &[hashtree_nostr::StoredNostrEvent],
        batch_index: u64,
        kinds: &[u32],
        since: u64,
        until: u64,
        run_state: &LeveledRunState,
        cursor: Option<&KindCursorRow>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut mark_seen =
                tx.prepare_cached("INSERT OR IGNORE INTO seen_events (id) VALUES (?1)")?;
            let mut bump_author = tx.prepare_cached(
                "INSERT INTO author_counts (pubkey, count) VALUES (?1, 1) ON CONFLICT(pubkey) DO UPDATE SET count = count + 1",
            )?;
            let mut bump_other = tx.prepare_cached(
                "INSERT INTO author_other_counts (pubkey, count) VALUES (?1, 1) ON CONFLICT(pubkey) DO UPDATE SET count = count + 1",
            )?;
            for ev in events {
                let id = ev.id.to_lowercase();
                let pk = ev.pubkey.to_lowercase();
                mark_seen.execute([&id])?;
                bump_author.execute([&pk])?;
                if ev.kind != 1 {
                    bump_other.execute([&pk])?;
                }
            }
            let kinds_json = serde_json::to_string(kinds)?;
            tx.execute(
                "INSERT OR REPLACE INTO batch_meta (batch, kinds, since, until) VALUES (?1, ?2, ?3, ?4)",
                params![batch_index as i64, kinds_json, since as i64, until as i64],
            )?;
            let state_json = serde_json::to_string(run_state)?;
            tx.execute(
                "INSERT OR REPLACE INTO meta (k, v) VALUES ('leveled_runs', ?1)",
                [state_json],
            )?;
            if let Some(c) = cursor {
                tx.execute(
                    "INSERT OR REPLACE INTO kind_cursors (kind, newest_created_at, newest_event_id, oldest_created_at, oldest_event_id, backfill_done) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        c.kind,
                        c.newest_created_at.map(|v| v as i64),
                        c.newest_event_id,
                        c.oldest_created_at.map(|v| v as i64),
                        c.oldest_event_id,
                        c.backfill_done,
                    ],
                )?;
            }
        }
        tx.commit()?;
        for ev in events {
            if let Ok(h) = from_hex(&ev.id) {
                self.seen_set.insert(h);
            }
        }
        Ok(())
    }

    pub fn list_tracked_authors(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT pubkey FROM author_counts UNION SELECT pubkey FROM author_other_counts UNION SELECT pubkey FROM author_backfill",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(row.get::<_, String>(0)?);
        }
        Ok(out)
    }

    pub fn commit_prune(
        &mut self,
        dropped_event_ids: &[String],
        dropped_authors: &[String],
        run_state: &LeveledRunState,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut del_seen = tx.prepare_cached("DELETE FROM seen_events WHERE id = ?1")?;
            for id in dropped_event_ids {
                del_seen.execute([id])?;
            }
            let mut del_author =
                tx.prepare_cached("DELETE FROM author_counts WHERE pubkey = ?1")?;
            let mut del_other =
                tx.prepare_cached("DELETE FROM author_other_counts WHERE pubkey = ?1")?;
            let mut del_backfill =
                tx.prepare_cached("DELETE FROM author_backfill WHERE pubkey = ?1")?;
            for pk in dropped_authors {
                del_author.execute([pk])?;
                del_other.execute([pk])?;
                del_backfill.execute([pk])?;
            }
            let state_json = serde_json::to_string(run_state)?;
            tx.execute(
                "INSERT OR REPLACE INTO meta (k, v) VALUES ('leveled_runs', ?1)",
                [state_json],
            )?;
        }
        tx.commit()?;
        for id in dropped_event_ids {
            if let Ok(h) = from_hex(id) {
                self.seen_set.remove(&h);
            }
        }
        Ok(())
    }

    pub fn batch_meta_range(
        &self,
        oldest: u64,
        newest_exclusive: u64,
    ) -> Result<Vec<BatchMetaRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT kinds, since, until FROM batch_meta WHERE batch >= ?1 AND batch < ?2",
        )?;
        let mut rows = stmt.query(params![oldest as i64, newest_exclusive as i64])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let kinds_str: String = r.get(0)?;
            let kinds: Vec<u32> = serde_json::from_str(&kinds_str)?;
            let since = r.get::<_, i64>(1)?.max(0) as u64;
            let until = r.get::<_, i64>(2)?.max(0) as u64;
            out.push(BatchMetaRow {
                kinds,
                since,
                until,
            });
        }
        Ok(out)
    }

    pub fn filter_unuploaded(&self, hashes: &[Hash]) -> Result<Vec<Hash>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        // Group all lookups under one read transaction so SQLite does not
        // acquire/release a shared lock per hash.
        let tx = self.conn.unchecked_transaction()?;
        let pending = {
            let mut stmt = tx.prepare_cached("SELECT 1 FROM uploaded_blocks WHERE hash = ?1")?;
            let mut pending = Vec::new();
            for hash in hashes {
                let hex = to_hex(hash);
                let found: Option<i64> = stmt.query_row([&hex], |r| r.get(0)).optional()?;
                if found.is_none() {
                    pending.push(*hash);
                }
            }
            pending
        };
        tx.commit()?;
        Ok(pending)
    }

    pub fn mark_uploaded(&mut self, hashes: &[Hash]) -> Result<()> {
        if hashes.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("INSERT OR IGNORE INTO uploaded_blocks (hash) VALUES (?1)")?;
            for hash in hashes {
                stmt.execute([to_hex(hash)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Walk all reachable block hashes under `root`, caching immutable directory child lists in SQLite.
    pub fn collect_reachable_hashes(
        &mut self,
        local_store: &ShardedFsStore,
        root: Hash,
    ) -> Result<Vec<Hash>> {
        let mut seen: HashSet<Hash> = HashSet::new();
        let mut hashes = Vec::new();
        let mut stack = vec![root];
        let mut new_children: Vec<(String, String)> = Vec::new();

        {
            let tx = self.conn.unchecked_transaction()?;
            {
                let mut get_children =
                    tx.prepare_cached("SELECT children FROM block_children WHERE hash = ?1")?;
                let mut disk_misses: Vec<(Hash, String)> = Vec::new();
                while !stack.is_empty() {
                    disk_misses.clear();
                    while let Some(hash) = stack.pop() {
                        if !seen.insert(hash) {
                            continue;
                        }
                        hashes.push(hash);
                        let hex = to_hex(&hash);
                        if let Some(cached) = get_children
                            .query_row([&hex], |r| r.get::<_, String>(0))
                            .optional()?
                        {
                            if !cached.is_empty() {
                                for child_hex in cached.split(',') {
                                    if child_hex.len() == 64 {
                                        if let Ok(child_hash) = from_hex(child_hex) {
                                            if !seen.contains(&child_hash) {
                                                stack.push(child_hash);
                                            }
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                        disk_misses.push((hash, hex));
                        if disk_misses.len() >= 128 {
                            break;
                        }
                    }
                    if !disk_misses.is_empty() {
                        let miss_hashes: Vec<Hash> = disk_misses.iter().map(|(h, _)| *h).collect();
                        let blobs = local_store.get_many_sync(&miss_hashes)?;
                        for ((_, hex), blob_opt) in disk_misses.drain(..).zip(blobs) {
                            let bytes = blob_opt
                                .ok_or_else(|| anyhow!("missing local catalog block {hex}"))?;
                            let mut child_hexes = Vec::new();
                            if let Ok(node) = decode_tree_node(&bytes) {
                                if node.node_type == LinkType::Dir {
                                    for link in &node.links {
                                        child_hexes.push(to_hex(&link.hash));
                                        if !seen.contains(&link.hash) {
                                            stack.push(link.hash);
                                        }
                                    }
                                }
                            }
                            new_children.push((hex, child_hexes.join(",")));
                        }
                    }
                }
            }
            tx.commit()?;
        }

        if !new_children.is_empty() {
            let tx = self.conn.transaction()?;
            {
                let mut set_children = tx.prepare_cached(
                    "INSERT OR IGNORE INTO block_children (hash, children) VALUES (?1, ?2)",
                )?;
                for (hex, children) in &new_children {
                    set_children.execute(params![hex, children])?;
                }
            }
            tx.commit()?;
        }
        Ok(hashes)
    }
}

pub fn load_profiles(path: Option<&Path>) -> HashMap<String, Vec<String>> {
    let mut map = HashMap::new();
    let Some(path) = path else { return map };
    let Ok(raw) = fs::read_to_string(path) else {
        return map;
    };
    let Ok(serde_json::Value::Array(rows)) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return map;
    };
    for row in rows {
        let Some(arr) = row.as_array() else { continue };
        let Some(pk) = arr.first().and_then(|v| v.as_str()) else {
            continue;
        };
        let pubkey = pk.to_lowercase();
        if pubkey.len() != 64 || !pubkey.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let mut names = Vec::new();
        for idx in [1usize, 2usize] {
            if let Some(s) = arr.get(idx).and_then(|v| v.as_str()) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    let truncated: String = trimmed.chars().take(80).collect();
                    names.push(truncated);
                }
            }
        }
        if !names.is_empty() {
            map.insert(pubkey, names);
        }
    }
    map
}

pub fn load_graph_distances(path: Option<&Path>) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    let Some(path) = path else { return map };
    let Ok(text) = fs::read_to_string(path) else {
        return map;
    };
    for line in text.lines() {
        let Some((pk, dist_str)) = line.split_once('\t') else {
            continue;
        };
        if pk.len() != 64 || !pk.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if let Ok(dist) = dist_str.trim().parse::<u32>() {
            map.insert(pk.to_lowercase(), dist);
        }
    }
    map
}

pub fn ordered_graph_authors(graph: &HashMap<String, u32>) -> Vec<(String, u32)> {
    let mut authors: Vec<(String, u32)> = graph.iter().map(|(k, &v)| (k.clone(), v)).collect();
    authors.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    authors
}

pub fn read_snapshot_root(checkpoint_file: &Path) -> Result<String> {
    let raw = fs::read_to_string(checkpoint_file)
        .with_context(|| format!("read checkpoint file {}", checkpoint_file.display()))?;
    let val: serde_json::Value = serde_json::from_str(&raw)?;
    let root = val
        .pointer("/candidate/state/root")
        .and_then(|v| v.as_str())
        .or_else(|| val.get("root").and_then(|v| v.as_str()))
        .ok_or_else(|| {
            anyhow!(
                "could not extract archive root nhash from {}",
                checkpoint_file.display()
            )
        })?;
    nhash_decode(root)
        .with_context(|| format!("invalid nhash in {}", checkpoint_file.display()))?;
    Ok(root.to_owned())
}

pub fn write_json_atomic<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}
