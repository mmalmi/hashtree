use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use hashtree_core::sha256;
use serde::{Deserialize, Serialize};

use crate::model::{hex_bytes_32, Claim, Grant, PurchaseRecord, PurchaseState, StorageQuote};
use crate::{BucketError, Result};

const JOURNAL_MAGIC: &str = "HTREE-BUCKETS-WAL-V1";
const JOURNAL_FILE: &str = "journal.log";
const LOCK_FILE: &str = "state.lock";
const COMPACT_MIN_BYTES: u64 = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum JournalEntry {
    GrantUpsert(Grant),
    ClaimAdd {
        grant_id: String,
        #[serde(with = "hex_bytes_32")]
        owner_pubkey: [u8; 32],
        #[serde(with = "hex_bytes_32")]
        hash: [u8; 32],
        size_bytes: u64,
        claimed_at: u64,
    },
    ClaimRemove {
        grant_id: String,
        #[serde(with = "hex_bytes_32")]
        hash: [u8; 32],
    },
    GrantPurgeClaims {
        grant_id: String,
        purged_at: u64,
    },
    PrivateBlobAdd {
        bucket: String,
        #[serde(with = "hex_bytes_32")]
        hash: [u8; 32],
        size_bytes: u64,
    },
    PrivateBlobRemove {
        bucket: String,
        #[serde(with = "hex_bytes_32")]
        hash: [u8; 32],
    },
    QuoteSave(StorageQuote),
    QuoteExpire {
        quote_id: String,
    },
    PurchaseUpdate(PurchaseRecord),
}

/// Complete reconstructed durable state of the bucket & lease engine.
#[derive(Debug, Default, Clone)]
pub struct BucketState {
    pub grants: BTreeMap<String, Grant>,
    /// Keyed by `(grant_id, hash)` for O(1) lookup and idempotent retry.
    pub claims: HashMap<(String, [u8; 32]), Claim>,
    /// Secondary index: `hash -> set of grant_ids` holding active/grace claims.
    pub claims_by_hash: HashMap<[u8; 32], HashSet<String>>,
    /// Secondary index: `(owner_pubkey, hash) -> set of grant_ids`.
    pub claims_by_owner_hash: HashMap<([u8; 32], [u8; 32]), HashSet<String>>,
    /// Secondary index: `grant_id -> set of hashes`.
    pub hashes_by_grant: HashMap<String, HashSet<[u8; 32]>>,
    /// Private/own bucket memberships: `(bucket_name, hash) -> size_bytes`.
    pub private_blobs: HashMap<(String, [u8; 32]), u64>,
    /// Secondary index: `hash -> set of private bucket names`.
    pub private_buckets_by_hash: HashMap<[u8; 32], HashSet<String>>,
    /// Active/persisted storage quotes keyed by `quote_id`.
    pub quotes: BTreeMap<String, StorageQuote>,
    /// Durable purchase records keyed by `purchase_id`.
    pub purchases: BTreeMap<String, PurchaseRecord>,
    /// Secondary index: `token_hash -> purchase_id` for replay prevention.
    pub purchases_by_token: HashMap<[u8; 32], String>,
}

impl BucketState {
    pub fn apply(&mut self, entry: JournalEntry) {
        match entry {
            JournalEntry::GrantUpsert(mut grant) => {
                let (used_bytes, claim_count) = self
                    .hashes_by_grant
                    .get(&grant.grant_id)
                    .map(|hashes| {
                        let sum = hashes.iter().fold(0u64, |acc, hash| {
                            self.claims
                                .get(&(grant.grant_id.clone(), *hash))
                                .map_or(acc, |c| acc.saturating_add(c.size_bytes))
                        });
                        (sum, hashes.len() as u64)
                    })
                    .unwrap_or((0, 0));
                grant.used_bytes = used_bytes;
                grant.claim_count = claim_count;
                self.grants.insert(grant.grant_id.clone(), grant);
            }
            JournalEntry::ClaimAdd {
                grant_id,
                owner_pubkey,
                hash,
                size_bytes,
                claimed_at,
            } => {
                let key = (grant_id.clone(), hash);
                if self.claims.contains_key(&key) {
                    return;
                }
                self.claims.insert(
                    key,
                    Claim {
                        grant_id: grant_id.clone(),
                        owner_pubkey,
                        hash,
                        size_bytes,
                        claimed_at,
                    },
                );
                self.claims_by_hash
                    .entry(hash)
                    .or_default()
                    .insert(grant_id.clone());
                self.claims_by_owner_hash
                    .entry((owner_pubkey, hash))
                    .or_default()
                    .insert(grant_id.clone());
                self.hashes_by_grant
                    .entry(grant_id.clone())
                    .or_default()
                    .insert(hash);
                if let Some(grant) = self.grants.get_mut(&grant_id) {
                    grant.used_bytes = grant.used_bytes.saturating_add(size_bytes);
                    grant.claim_count = grant.claim_count.saturating_add(1);
                }
            }
            JournalEntry::ClaimRemove { grant_id, hash } => {
                let Some(removed) = self.claims.remove(&(grant_id.clone(), hash)) else {
                    return;
                };
                if let Some(set) = self.claims_by_hash.get_mut(&hash) {
                    set.remove(&grant_id);
                    if set.is_empty() {
                        self.claims_by_hash.remove(&hash);
                    }
                }
                if let Some(set) = self
                    .claims_by_owner_hash
                    .get_mut(&(removed.owner_pubkey, hash))
                {
                    set.remove(&grant_id);
                    if set.is_empty() {
                        self.claims_by_owner_hash
                            .remove(&(removed.owner_pubkey, hash));
                    }
                }
                if let Some(set) = self.hashes_by_grant.get_mut(&grant_id) {
                    set.remove(&hash);
                    if set.is_empty() {
                        self.hashes_by_grant.remove(&grant_id);
                    }
                }
                if let Some(grant) = self.grants.get_mut(&grant_id) {
                    grant.used_bytes = grant.used_bytes.saturating_sub(removed.size_bytes);
                    grant.claim_count = grant.claim_count.saturating_sub(1);
                }
            }
            JournalEntry::GrantPurgeClaims {
                grant_id,
                purged_at,
            } => {
                if let Some(hashes) = self.hashes_by_grant.remove(&grant_id) {
                    for hash in hashes {
                        if let Some(removed) = self.claims.remove(&(grant_id.clone(), hash)) {
                            if let Some(set) = self.claims_by_hash.get_mut(&hash) {
                                set.remove(&grant_id);
                                if set.is_empty() {
                                    self.claims_by_hash.remove(&hash);
                                }
                            }
                            if let Some(set) = self
                                .claims_by_owner_hash
                                .get_mut(&(removed.owner_pubkey, hash))
                            {
                                set.remove(&grant_id);
                                if set.is_empty() {
                                    self.claims_by_owner_hash
                                        .remove(&(removed.owner_pubkey, hash));
                                }
                            }
                        }
                    }
                }
                if let Some(grant) = self.grants.get_mut(&grant_id) {
                    grant.purged_at = Some(purged_at);
                    grant.used_bytes = 0;
                    grant.claim_count = 0;
                }
            }
            JournalEntry::PrivateBlobAdd {
                bucket,
                hash,
                size_bytes,
            } => {
                self.private_blobs
                    .insert((bucket.clone(), hash), size_bytes);
                self.private_buckets_by_hash
                    .entry(hash)
                    .or_default()
                    .insert(bucket);
            }
            JournalEntry::PrivateBlobRemove { bucket, hash } => {
                self.private_blobs.remove(&(bucket.clone(), hash));
                if let Some(set) = self.private_buckets_by_hash.get_mut(&hash) {
                    set.remove(&bucket);
                    if set.is_empty() {
                        self.private_buckets_by_hash.remove(&hash);
                    }
                }
            }
            JournalEntry::QuoteSave(quote) => {
                self.quotes.insert(quote.quote_id.clone(), quote);
            }
            JournalEntry::QuoteExpire { quote_id } => {
                self.quotes.remove(&quote_id);
            }
            JournalEntry::PurchaseUpdate(record) => {
                let token_hash = match &record.status {
                    PurchaseState::PendingSettlement { token_hash, .. }
                    | PurchaseState::Redeemed { token_hash, .. }
                    | PurchaseState::Activated { token_hash, .. } => Some(*token_hash),
                    PurchaseState::Failed { .. } => None,
                };
                if let Some(token_hash) = token_hash {
                    self.purchases_by_token
                        .insert(token_hash, record.purchase_id.clone());
                }
                if matches!(record.status, PurchaseState::Activated { .. }) {
                    self.quotes.remove(&record.quote_id);
                }
                self.purchases.insert(record.purchase_id.clone(), record);
            }
        }
    }

    /// Minimal ordered sequence of entries that restores this exact state.
    pub fn snapshot_entries(&self) -> Vec<JournalEntry> {
        let mut entries = Vec::with_capacity(
            self.grants.len()
                + self.claims.len()
                + self.private_blobs.len()
                + self.quotes.len()
                + self.purchases.len(),
        );
        for grant in self.grants.values() {
            let mut clean = grant.clone();
            clean.used_bytes = 0;
            clean.claim_count = 0;
            entries.push(JournalEntry::GrantUpsert(clean));
        }
        for claim in self.claims.values() {
            entries.push(JournalEntry::ClaimAdd {
                grant_id: claim.grant_id.clone(),
                owner_pubkey: claim.owner_pubkey,
                hash: claim.hash,
                size_bytes: claim.size_bytes,
                claimed_at: claim.claimed_at,
            });
        }
        for ((bucket, hash), size_bytes) in &self.private_blobs {
            entries.push(JournalEntry::PrivateBlobAdd {
                bucket: bucket.clone(),
                hash: *hash,
                size_bytes: *size_bytes,
            });
        }
        for quote in self.quotes.values() {
            entries.push(JournalEntry::QuoteSave(quote.clone()));
        }
        for purchase in self.purchases.values() {
            entries.push(JournalEntry::PurchaseUpdate(purchase.clone()));
        }
        entries
    }
}

/// Durable checksummed append-only journal with exclusive process lock and
/// atomic snapshot compaction.
pub struct FileBucketJournal {
    dir: PathBuf,
    path: PathBuf,
    file: File,
    _lock: File,
    written_bytes: u64,
    appended_records: usize,
}

impl FileBucketJournal {
    pub fn open(dir: impl AsRef<Path>) -> Result<(Self, BucketState)> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        set_private_dir_permissions(&dir)?;
        let lock_file = acquire_exclusive_lock(&dir.join(LOCK_FILE))?;
        let path = dir.join(JOURNAL_FILE);

        let mut state = BucketState::default();
        let written_bytes = if path.exists() {
            load_and_recover_journal(&path, &mut state)?
        } else {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)?;
            writeln!(file, "{JOURNAL_MAGIC}")?;
            file.sync_all()?;
            sync_dir(&dir)?;
            (JOURNAL_MAGIC.len() + 1) as u64
        };

        let mut file = OpenOptions::new().read(true).append(true).open(&path)?;
        file.seek(SeekFrom::End(0))?;

        Ok((
            Self {
                dir,
                path,
                file,
                _lock: lock_file,
                written_bytes,
                appended_records: 0,
            },
            state,
        ))
    }

    pub fn append(&mut self, entries: &[JournalEntry], state: &BucketState) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::new();
        for entry in entries {
            encode_line(entry, &mut buf)?;
        }
        self.file.write_all(&buf)?;
        self.file.sync_data()?;
        self.written_bytes = self.written_bytes.saturating_add(buf.len() as u64);
        self.appended_records = self.appended_records.saturating_add(entries.len());

        let live_records = state.grants.len()
            + state.claims.len()
            + state.private_blobs.len()
            + state.quotes.len()
            + state.purchases.len();
        if self.written_bytes >= COMPACT_MIN_BYTES
            && self.appended_records > live_records.saturating_mul(2).max(256)
        {
            self.compact(state)?;
        }
        Ok(())
    }

    pub fn compact(&mut self, state: &BucketState) -> Result<()> {
        let tmp_path = self.dir.join("journal.log.tmp");
        let mut buf = Vec::new();
        writeln!(buf, "{JOURNAL_MAGIC}")
            .map_err(|e| BucketError::Journal(format!("format magic: {e}")))?;
        for entry in state.snapshot_entries() {
            encode_line(&entry, &mut buf)?;
        }
        {
            let mut tmp = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp_path)?;
            tmp.write_all(&buf)?;
            tmp.sync_all()?;
        }
        fs::rename(&tmp_path, &self.path)?;
        sync_dir(&self.dir)?;
        let mut reopened = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&self.path)?;
        reopened.seek(SeekFrom::End(0))?;
        self.file = reopened;
        self.written_bytes = buf.len() as u64;
        self.appended_records = 0;
        Ok(())
    }
}

fn encode_line(entry: &JournalEntry, out: &mut Vec<u8>) -> Result<()> {
    let payload = serde_json::to_string(entry)
        .map_err(|e| BucketError::Journal(format!("encode journal entry: {e}")))?;
    let checksum = record_checksum(payload.as_bytes());
    out.extend_from_slice(checksum.as_bytes());
    out.push(b' ');
    out.extend_from_slice(payload.as_bytes());
    out.push(b'\n');
    Ok(())
}

fn record_checksum(payload: &[u8]) -> String {
    let digest = sha256(payload);
    hex::encode(&digest[..8])
}

fn load_and_recover_journal(path: &Path, state: &mut BucketState) -> Result<u64> {
    let file = File::open(path)?;
    let total_len = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut magic = String::new();
    let magic_bytes = reader.read_line(&mut magic)?;
    if magic_bytes == 0 || magic.trim_end_matches(['\r', '\n']) != JOURNAL_MAGIC {
        return Err(BucketError::Journal(format!(
            "corrupt bucket journal header at {}",
            path.display()
        )));
    }
    let mut valid_offset = magic_bytes as u64;
    let mut line = String::new();
    let mut line_no = 1usize;

    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        line_no += 1;
        let next_offset = valid_offset + read as u64;
        let is_last_line = next_offset == total_len;
        let terminated = line.ends_with('\n');
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            valid_offset = next_offset;
            continue;
        }
        match parse_verified_line(trimmed) {
            Ok(entry) if terminated => {
                state.apply(entry);
                valid_offset = next_offset;
            }
            Ok(_) | Err(_) if is_last_line => {
                // Tail record cut short by a crash: truncate safely back to last valid newline.
                let trunc = OpenOptions::new().write(true).open(path)?;
                trunc.set_len(valid_offset)?;
                trunc.sync_all()?;
                break;
            }
            Err(reason) => {
                return Err(BucketError::Journal(format!(
                    "corrupt bucket journal line {line_no} at {}: {reason}",
                    path.display()
                )));
            }
            Ok(_) => {
                return Err(BucketError::Journal(format!(
                    "unterminated non-tail record at line {line_no}"
                )));
            }
        }
    }
    Ok(valid_offset)
}

fn parse_verified_line(line: &str) -> std::result::Result<JournalEntry, String> {
    let (checksum, payload) = line
        .split_once(' ')
        .ok_or_else(|| "missing checksum separator".to_string())?;
    let expected = record_checksum(payload.as_bytes());
    if checksum != expected {
        return Err(format!(
            "checksum mismatch (expected {expected}, got {checksum})"
        ));
    }
    serde_json::from_str::<JournalEntry>(payload).map_err(|e| format!("invalid json: {e}"))
}

fn acquire_exclusive_lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    #[cfg(not(target_os = "android"))]
    {
        file.try_lock().map_err(|err| match err {
            fs::TryLockError::WouldBlock => BucketError::Journal(format!(
                "bucket journal at {} is already open by another process",
                path.display()
            )),
            fs::TryLockError::Error(io_err) => BucketError::Io(io_err),
        })?;
    }
    #[cfg(target_os = "android")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: file owns the descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock {
                return Err(BucketError::Journal(format!(
                    "bucket journal at {} is already open by another process",
                    path.display()
                )));
            }
            return Err(BucketError::Io(err));
        }
    }
    Ok(file)
}

fn set_private_dir_permissions(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let handle = File::open(dir)?;
        handle.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
