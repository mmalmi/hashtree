use bytes::Bytes;
use lru::LruCache;
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DEFAULT_BLOB_BODY_CACHE_BYTES: usize = 512 * 1024 * 1024;
const DEFAULT_BLOB_BODY_CACHE_MAX_ITEM_BYTES: usize = 256 * 1024;
const DEFAULT_BLOB_SIZE_CACHE_ENTRIES: usize = 65_536;
const BLOB_CACHE_MAX_SHARDS: usize = 16;
const BLOB_BODY_CACHE_BYTES_ENV: &str = "HTREE_BLOB_BODY_CACHE_BYTES";
const BLOB_BODY_CACHE_MAX_ITEM_BYTES_ENV: &str = "HTREE_BLOB_BODY_CACHE_MAX_ITEM_BYTES";
const BLOB_SIZE_CACHE_ENTRIES_ENV: &str = "HTREE_BLOB_SIZE_CACHE_ENTRIES";
const BLOB_SIZE_CACHE_HIT_TTL: Duration = Duration::from_secs(3600);
const BLOB_SIZE_CACHE_MISS_TTL: Duration = Duration::from_secs(1);

#[derive(Clone)]
struct TimedValue<V> {
    value: V,
    expires_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlobSizeLookup {
    Hit(u64),
    Miss,
}

impl BlobSizeLookup {
    fn from_option(value: Option<u64>) -> Self {
        match value {
            Some(value) => Self::Hit(value),
            None => Self::Miss,
        }
    }

    fn into_option(self) -> Option<u64> {
        match self {
            Self::Hit(value) => Some(value),
            Self::Miss => None,
        }
    }

    fn ttl(self) -> Duration {
        match self {
            Self::Hit(_) => BLOB_SIZE_CACHE_HIT_TTL,
            Self::Miss => BLOB_SIZE_CACHE_MISS_TTL,
        }
    }
}

struct BlobSizeCache {
    cache: LruCache<String, TimedValue<BlobSizeLookup>>,
}

impl BlobSizeCache {
    fn new(capacity: usize) -> Self {
        Self {
            cache: LruCache::new(NonZeroUsize::new(capacity.max(1)).unwrap()),
        }
    }

    fn get(&mut self, key: &str) -> Option<Option<u64>> {
        let now = Instant::now();
        if let Some(entry) = self.cache.get(key) {
            if entry.expires_at > now {
                return Some(entry.value.into_option());
            }
        }
        self.cache.pop(key);
        None
    }

    fn put(&mut self, key: String, value: Option<u64>) {
        let value = BlobSizeLookup::from_option(value);
        self.cache.put(
            key,
            TimedValue {
                value,
                expires_at: Instant::now() + value.ttl(),
            },
        );
    }

    fn remove(&mut self, key: &str) {
        self.cache.pop(key);
    }
}

struct BlobBodyEntry {
    bytes: Bytes,
}

struct BlobBodyCache {
    cache: LruCache<String, BlobBodyEntry>,
    current_bytes: usize,
    max_bytes: usize,
    max_item_bytes: usize,
}

impl BlobBodyCache {
    fn new(max_bytes: usize, max_item_bytes: usize) -> Self {
        Self {
            cache: LruCache::unbounded(),
            current_bytes: 0,
            max_bytes,
            max_item_bytes,
        }
    }

    fn get(&mut self, key: &str) -> Option<Bytes> {
        self.cache.get(key).map(|entry| entry.bytes.clone())
    }

    fn put_bytes(&mut self, key: String, bytes: Bytes) {
        if self.max_bytes == 0 || self.max_item_bytes == 0 || bytes.len() > self.max_item_bytes {
            return;
        }

        if let Some(previous) = self.cache.pop(&key) {
            self.current_bytes = self.current_bytes.saturating_sub(previous.bytes.len());
        }

        let entry = BlobBodyEntry { bytes };
        self.current_bytes = self.current_bytes.saturating_add(entry.bytes.len());
        self.cache.put(key, entry);

        while self.current_bytes > self.max_bytes {
            let Some((_key, entry)) = self.cache.pop_lru() else {
                self.current_bytes = 0;
                break;
            };
            self.current_bytes = self.current_bytes.saturating_sub(entry.bytes.len());
        }
    }

    fn remove(&mut self, key: &str) {
        if let Some(entry) = self.cache.pop(key) {
            self.current_bytes = self.current_bytes.saturating_sub(entry.bytes.len());
        }
    }
}

pub(crate) struct BlobCache {
    bodies: Vec<Mutex<BlobBodyCache>>,
    sizes: Vec<Mutex<BlobSizeCache>>,
}

fn shard_index(hash_hex: &str, shard_count: usize) -> usize {
    if shard_count <= 1 {
        return 0;
    }
    let bytes = hash_hex.as_bytes();
    if let Some(&first) = bytes.first() {
        let nibble = match first {
            b'0'..=b'9' => Some((first - b'0') as usize),
            b'a'..=b'f' => Some((first - b'a' + 10) as usize),
            b'A'..=b'F' => Some((first - b'A' + 10) as usize),
            _ => None,
        };
        if let Some(nibble) = nibble {
            if bytes.len() >= 2 {
                let second = match bytes[1] {
                    b'0'..=b'9' => Some((bytes[1] - b'0') as usize),
                    b'a'..=b'f' => Some((bytes[1] - b'a' + 10) as usize),
                    b'A'..=b'F' => Some((bytes[1] - b'A' + 10) as usize),
                    _ => None,
                };
                if let Some(second) = second {
                    return ((nibble << 4) | second) % shard_count;
                }
            }
            return nibble % shard_count;
        }
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash as usize) % shard_count
}

impl BlobCache {
    pub(crate) fn from_env() -> Self {
        Self::new(
            env_usize(BLOB_BODY_CACHE_BYTES_ENV, DEFAULT_BLOB_BODY_CACHE_BYTES),
            env_usize(
                BLOB_BODY_CACHE_MAX_ITEM_BYTES_ENV,
                DEFAULT_BLOB_BODY_CACHE_MAX_ITEM_BYTES,
            ),
            env_usize(BLOB_SIZE_CACHE_ENTRIES_ENV, DEFAULT_BLOB_SIZE_CACHE_ENTRIES),
        )
    }

    #[cfg(test)]
    pub(super) fn for_tests() -> Self {
        Self::new(
            DEFAULT_BLOB_BODY_CACHE_BYTES,
            DEFAULT_BLOB_BODY_CACHE_MAX_ITEM_BYTES,
            DEFAULT_BLOB_SIZE_CACHE_ENTRIES,
        )
    }

    fn new(body_max_bytes: usize, body_max_item_bytes: usize, size_entries: usize) -> Self {
        let body_shards = if body_max_bytes == 0 || body_max_item_bytes == 0 {
            1
        } else {
            BLOB_CACHE_MAX_SHARDS.min((body_max_bytes / body_max_item_bytes).max(1))
        };
        let body_base = body_max_bytes / body_shards;
        let body_rem = body_max_bytes % body_shards;
        let bodies = (0..body_shards)
            .map(|idx| {
                let cap = body_base + usize::from(idx < body_rem);
                Mutex::new(BlobBodyCache::new(cap, body_max_item_bytes))
            })
            .collect();

        let size_shards = BLOB_CACHE_MAX_SHARDS.min(size_entries.max(1));
        let size_base = size_entries / size_shards;
        let size_rem = size_entries % size_shards;
        let sizes = (0..size_shards)
            .map(|idx| {
                let cap = size_base + usize::from(idx < size_rem);
                Mutex::new(BlobSizeCache::new(cap))
            })
            .collect();

        Self { bodies, sizes }
    }

    fn body_shard(&self, hash_hex: &str) -> &Mutex<BlobBodyCache> {
        &self.bodies[shard_index(hash_hex, self.bodies.len())]
    }

    fn size_shard(&self, hash_hex: &str) -> &Mutex<BlobSizeCache> {
        &self.sizes[shard_index(hash_hex, self.sizes.len())]
    }

    pub(crate) fn get_body(&self, hash_hex: &str) -> Option<Bytes> {
        self.body_shard(hash_hex)
            .lock()
            .ok()
            .and_then(|mut cache| cache.get(hash_hex))
    }

    pub(crate) fn get_body_size(&self, hash_hex: &str) -> Option<u64> {
        self.body_shard(hash_hex)
            .lock()
            .ok()?
            .cache
            .get(hash_hex)
            .map(|entry| entry.bytes.len() as u64)
    }

    pub(crate) fn put_body(&self, hash_hex: String, bytes: &[u8]) {
        if let Ok(mut cache) = self.body_shard(&hash_hex).lock() {
            if cache.max_bytes == 0
                || cache.max_item_bytes == 0
                || bytes.len() > cache.max_item_bytes
            {
                return;
            }
            cache.put_bytes(hash_hex, Bytes::copy_from_slice(bytes));
        }
    }

    pub(crate) fn put_body_bytes(&self, hash_hex: String, bytes: Bytes) {
        if let Ok(mut cache) = self.body_shard(&hash_hex).lock() {
            cache.put_bytes(hash_hex, bytes);
        }
    }

    pub(crate) fn get_size(&self, hash_hex: &str) -> Option<Option<u64>> {
        self.size_shard(hash_hex)
            .lock()
            .ok()
            .and_then(|mut cache| cache.get(hash_hex))
    }

    pub(crate) fn put_size(&self, hash_hex: String, size: Option<u64>) {
        if let Ok(mut cache) = self.size_shard(&hash_hex).lock() {
            cache.put(hash_hex, size);
        }
    }

    pub(crate) fn remove(&self, hash_hex: &str) {
        if let Ok(mut cache) = self.body_shard(hash_hex).lock() {
            cache.remove(hash_hex);
        }
        if let Ok(mut cache) = self.size_shard(hash_hex).lock() {
            cache.remove(hash_hex);
        }
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_cache_respects_byte_limit() {
        let cache = BlobCache::new(5, 4, 8);

        cache.put_body("a".to_string(), b"1234");
        cache.put_body("b".to_string(), b"56");

        assert!(cache.get_body("a").is_none());
        assert_eq!(cache.get_body("b"), Some(Bytes::from_static(b"56")));
    }

    #[test]
    fn body_cache_skips_large_items() {
        let cache = BlobCache::new(16, 4, 8);

        cache.put_body("large".to_string(), b"12345");

        assert!(cache.get_body("large").is_none());
    }

    #[test]
    fn size_cache_keeps_hits_and_misses() {
        let cache = BlobCache::new(0, 0, 8);

        cache.put_size("hit".to_string(), Some(42));
        cache.put_size("miss".to_string(), None);

        assert_eq!(cache.get_size("hit"), Some(Some(42)));
        assert_eq!(cache.get_size("miss"), Some(None));
        assert_eq!(cache.get_size("unknown"), None);
    }

    #[test]
    fn sharded_body_cache_distributes_hex_keys_and_preserves_total_budget() {
        let cache = BlobCache::new(16 * 1024, 512, 256);
        assert_eq!(cache.bodies.len(), BLOB_CACHE_MAX_SHARDS);
        assert_eq!(cache.sizes.len(), BLOB_CACHE_MAX_SHARDS);

        let total_budget: usize = cache
            .bodies
            .iter()
            .map(|shard| shard.lock().unwrap().max_bytes)
            .sum();
        assert_eq!(total_budget, 16 * 1024);

        for nibble in 0u8..16 {
            let key = format!("{:02x}{}", nibble, "0".repeat(62));
            cache.put_body(key.clone(), &[nibble; 64]);
            assert_eq!(cache.get_body(&key), Some(Bytes::from(vec![nibble; 64])));
            assert_eq!(cache.get_body_size(&key), Some(64));
        }

        let non_empty_shards = cache
            .bodies
            .iter()
            .filter(|shard| shard.lock().unwrap().current_bytes > 0)
            .count();
        assert_eq!(non_empty_shards, BLOB_CACHE_MAX_SHARDS);

        let key = format!("00{}", "0".repeat(62));
        cache.remove(&key);
        assert!(cache.get_body(&key).is_none());
    }
}
