use crate::paths::{decode_hex_str, encode_hex_stack, replace_metadata_file_atomically};
use hashtree_core::store::StoreError;
use hashtree_core::types::Hash;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;

/// In-memory pin reference counts backed by atomic `pins.json` persistence.
///
/// Keyed by raw 32-byte `Hash` to avoid per-lookup hex allocations, with an
/// `AtomicBool` fast path when no blobs are pinned.
pub(crate) struct PinStore {
    pins_path: PathBuf,
    has_pins: AtomicBool,
    pins: RwLock<HashMap<Hash, u32>>,
}

impl PinStore {
    pub(crate) fn load(base_path: &Path) -> Self {
        let pins_path = base_path.join("pins.json");
        let map = fs::read_to_string(&pins_path)
            .ok()
            .and_then(|contents| serde_json::from_str::<HashMap<String, u32>>(&contents).ok())
            .map(|raw| {
                let mut decoded = HashMap::with_capacity(raw.len());
                for (hex, count) in raw {
                    if count > 0 {
                        if let Some(hash) = decode_hex_str(&hex) {
                            decoded.insert(hash, count);
                        }
                    }
                }
                decoded
            })
            .unwrap_or_default();
        let has_pins = !map.is_empty();
        Self {
            pins_path,
            has_pins: AtomicBool::new(has_pins),
            pins: RwLock::new(map),
        }
    }

    #[inline]
    pub(crate) fn pin_count(&self, hash: &Hash) -> u32 {
        if !self.has_pins.load(Ordering::Acquire) {
            return 0;
        }
        self.pins.read().unwrap().get(hash).copied().unwrap_or(0)
    }

    #[inline]
    pub(crate) fn is_pinned(&self, hash: &Hash) -> bool {
        self.pin_count(hash) > 0
    }

    pub(crate) fn snapshot(&self) -> Option<HashSet<Hash>> {
        if !self.has_pins.load(Ordering::Acquire) {
            return None;
        }
        let guard = self.pins.read().unwrap();
        if guard.is_empty() {
            return None;
        }
        Some(guard.keys().copied().collect())
    }

    pub(crate) fn pin(&self, hash: &Hash) -> Result<(), StoreError> {
        let mut guard = self.pins.write().unwrap();
        let entry = guard.entry(*hash).or_insert(0);
        *entry = entry.saturating_add(1);
        if let Err(err) = self.persist_locked(&guard) {
            if let Some(count) = guard.get_mut(hash) {
                if *count <= 1 {
                    guard.remove(hash);
                } else {
                    *count -= 1;
                }
            }
            self.has_pins.store(!guard.is_empty(), Ordering::Release);
            return Err(err);
        }
        self.has_pins.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) fn unpin(&self, hash: &Hash) -> Result<(), StoreError> {
        if !self.has_pins.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut guard = self.pins.write().unwrap();
        let Some(&prev) = guard.get(hash) else {
            return Ok(());
        };
        if prev <= 1 {
            guard.remove(hash);
        } else {
            guard.insert(*hash, prev - 1);
        }
        if let Err(err) = self.persist_locked(&guard) {
            guard.insert(*hash, prev);
            self.has_pins.store(true, Ordering::Release);
            return Err(err);
        }
        self.has_pins.store(!guard.is_empty(), Ordering::Release);
        Ok(())
    }

    /// Best-effort removal of a single pin entry when deleting a blob.
    /// Avoids taking a write lock or rewriting `pins.json` when unpinned.
    pub(crate) fn remove_if_pinned_best_effort(&self, hash: &Hash) {
        if !self.has_pins.load(Ordering::Acquire) {
            return;
        }
        {
            let guard = self.pins.read().unwrap();
            if !guard.contains_key(hash) {
                return;
            }
        }
        let mut guard = self.pins.write().unwrap();
        if guard.remove(hash).is_some() {
            self.has_pins.store(!guard.is_empty(), Ordering::Release);
            let _ = self.persist_locked(&guard);
        }
    }

    /// Best-effort removal of pin entries for a batch delete.
    /// Rewrites `pins.json` at most once (and zero times if none were pinned).
    pub(crate) fn remove_many_if_pinned_best_effort(&self, hashes: &[Hash]) {
        if hashes.is_empty() || !self.has_pins.load(Ordering::Acquire) {
            return;
        }
        {
            let guard = self.pins.read().unwrap();
            if guard.is_empty() || !hashes.iter().any(|h| guard.contains_key(h)) {
                return;
            }
        }
        let mut guard = self.pins.write().unwrap();
        let mut removed = false;
        for hash in hashes {
            if guard.remove(hash).is_some() {
                removed = true;
            }
        }
        if removed {
            self.has_pins.store(!guard.is_empty(), Ordering::Release);
            let _ = self.persist_locked(&guard);
        }
    }

    fn persist_locked(&self, pins: &HashMap<Hash, u32>) -> Result<(), StoreError> {
        let mut out = String::with_capacity(2 + pins.len().saturating_mul(75));
        out.push('{');
        let mut first = true;
        for (hash, count) in pins {
            if !first {
                out.push(',');
            }
            first = false;
            out.push('"');
            let hex = encode_hex_stack(hash);
            out.push_str(std::str::from_utf8(&hex).expect("ascii hex"));
            out.push_str("\":");
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{count}");
        }
        out.push('}');
        replace_metadata_file_atomically(&self.pins_path, out.as_bytes())
    }
}
