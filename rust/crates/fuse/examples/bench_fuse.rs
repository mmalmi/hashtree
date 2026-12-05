use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use futures::executor::block_on;
use hashtree_core::{
    DirEntry as TreeDirEntry, Hash, HashTree, HashTreeConfig, LinkType, MemoryStore, Store,
    StoreError,
};
use hashtree_fuse::{FsError, HashtreeFuse, RootPublisher, ROOT_INODE};

#[derive(Default)]
struct StoreCounters {
    gets: AtomicU64,
    get_bytes: AtomicU64,
    get_ranges: AtomicU64,
    get_range_bytes: AtomicU64,
    puts: AtomicU64,
    put_bytes: AtomicU64,
    put_tx: AtomicU64,
}

#[derive(Clone, Copy, Debug)]
struct StoreSnapshot {
    gets: u64,
    get_bytes: u64,
    get_ranges: u64,
    get_range_bytes: u64,
    puts: u64,
    put_bytes: u64,
    put_tx: u64,
}

struct CountingStore {
    inner: MemoryStore,
    counters: StoreCounters,
}

impl CountingStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            counters: StoreCounters::default(),
        }
    }

    fn reset(&self) {
        self.counters.gets.store(0, Ordering::Relaxed);
        self.counters.get_bytes.store(0, Ordering::Relaxed);
        self.counters.get_ranges.store(0, Ordering::Relaxed);
        self.counters.get_range_bytes.store(0, Ordering::Relaxed);
        self.counters.puts.store(0, Ordering::Relaxed);
        self.counters.put_bytes.store(0, Ordering::Relaxed);
        self.counters.put_tx.store(0, Ordering::Relaxed);
    }

    fn snapshot(&self) -> StoreSnapshot {
        StoreSnapshot {
            gets: self.counters.gets.load(Ordering::Relaxed),
            get_bytes: self.counters.get_bytes.load(Ordering::Relaxed),
            get_ranges: self.counters.get_ranges.load(Ordering::Relaxed),
            get_range_bytes: self.counters.get_range_bytes.load(Ordering::Relaxed),
            puts: self.counters.puts.load(Ordering::Relaxed),
            put_bytes: self.counters.put_bytes.load(Ordering::Relaxed),
            put_tx: self.counters.put_tx.load(Ordering::Relaxed),
        }
    }
}

impl Store for CountingStore {
    fn put<'life0, 'async_trait>(
        &'life0 self,
        hash: Hash,
        data: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<bool, StoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.counters.put_tx.fetch_add(1, Ordering::Relaxed);
        self.counters.puts.fetch_add(1, Ordering::Relaxed);
        self.counters
            .put_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.inner.put(hash, data)
    }

    fn put_many<'life0, 'async_trait>(
        &'life0 self,
        items: Vec<(Hash, Vec<u8>)>,
    ) -> Pin<Box<dyn Future<Output = Result<usize, StoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.counters.put_tx.fetch_add(1, Ordering::Relaxed);
        self.counters
            .puts
            .fetch_add(items.len() as u64, Ordering::Relaxed);
        let total: u64 = items.iter().map(|(_, d)| d.len() as u64).sum();
        self.counters.put_bytes.fetch_add(total, Ordering::Relaxed);
        self.inner.put_many(items)
    }

    fn get<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hash: &'life1 Hash,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let fut = self.inner.get(hash);
        Box::pin(async move {
            let res = fut.await?;
            self.counters.gets.fetch_add(1, Ordering::Relaxed);
            if let Some(ref data) = res {
                self.counters
                    .get_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            Ok(res)
        })
    }

    fn get_range<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hash: &'life1 Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let fut = self.inner.get_range(hash, start, end_inclusive);
        Box::pin(async move {
            let res = fut.await?;
            self.counters.get_ranges.fetch_add(1, Ordering::Relaxed);
            if let Some(ref data) = res {
                self.counters
                    .get_range_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            Ok(res)
        })
    }

    fn has<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hash: &'life1 Hash,
    ) -> Pin<Box<dyn Future<Output = Result<bool, StoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.has(hash)
    }

    fn delete<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hash: &'life1 Hash,
    ) -> Pin<Box<dyn Future<Output = Result<bool, StoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.delete(hash)
    }
}

struct CountingPublisher {
    count: AtomicU64,
}

impl CountingPublisher {
    fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.count.store(0, Ordering::Relaxed);
    }

    fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }
}

impl RootPublisher for CountingPublisher {
    fn publish(&self, _cid: &hashtree_core::Cid) -> Result<(), FsError> {
        self.count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x: u32 = 0x1234_5678 ^ (seed as u32);
    for chunk in out.chunks_mut(4) {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let bytes = x.to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&bytes[..n]);
    }
    out
}

fn format_mib(bytes: u64) -> String {
    format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn report(name: &str, elapsed_ms: f64, snap: StoreSnapshot, publishes: u64, extra: &str) {
    println!(
        "{name:<36} | {:8.2} ms | gets={:<6} ({:>10}) | rng={:<5} ({:>10}) | puts={:<5} (tx={:<4} {:>10}) | pub={:<4} | {extra}",
        elapsed_ms,
        snap.gets,
        format_mib(snap.get_bytes),
        snap.get_ranges,
        format_mib(snap.get_range_bytes),
        snap.puts,
        snap.put_tx,
        format_mib(snap.put_bytes),
        publishes,
    );
}

fn bench_seq_read(encrypted: bool) {
    let label = if encrypted {
        "seq_read_encrypted_16mib"
    } else {
        "seq_read_public_16mib"
    };
    let store = Arc::new(CountingStore::new());
    let mut cfg = HashTreeConfig::new(store.clone());
    if !encrypted {
        cfg = cfg.public();
    }
    let tree = HashTree::new(cfg);
    let payload = deterministic_bytes(16 * 1024 * 1024, 1);
    let (file_cid, size) = block_on(tree.put(&payload)).unwrap();
    let root = block_on(tree.put_directory(vec![TreeDirEntry::from_cid(
        "video.bin",
        &file_cid,
    )
    .with_size(size)
    .with_link_type(LinkType::File)]))
    .unwrap();

    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let attr = fs.lookup_child(ROOT_INODE, "video.bin").unwrap();
    assert_eq!(attr.size, payload.len() as u64);

    store.reset();
    let start = Instant::now();
    let mut offset = 0u64;
    let chunk_len = 128 * 1024u32;
    let mut total_read = 0usize;
    while offset < attr.size {
        let data = fs.read_file(attr.inode, offset, chunk_len).unwrap();
        assert!(!data.is_empty());
        assert_eq!(data[0], payload[offset as usize]);
        total_read += data.len();
        offset += data.len() as u64;
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(total_read, payload.len());
    let mib_s = (total_read as f64 / (1024.0 * 1024.0)) / (elapsed_ms / 1000.0);
    report(
        label,
        elapsed_ms,
        store.snapshot(),
        0,
        &format!("{mib_s:.1} MiB/s"),
    );
}

fn bench_random_read_encrypted() {
    let store = Arc::new(CountingStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let payload = deterministic_bytes(16 * 1024 * 1024, 2);
    let (file_cid, size) = block_on(tree.put(&payload)).unwrap();
    let root = block_on(tree.put_directory(vec![TreeDirEntry::from_cid(
        "data.bin",
        &file_cid,
    )
    .with_size(size)
    .with_link_type(LinkType::File)]))
    .unwrap();

    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let attr = fs.lookup_child(ROOT_INODE, "data.bin").unwrap();

    store.reset();
    let start = Instant::now();
    let mut pos = 0u64;
    for i in 0..64u64 {
        pos = (pos + 257_123 + i * 4096) % (attr.size - 4096);
        let data = fs.read_file(attr.inode, pos, 4096).unwrap();
        assert_eq!(data.len(), 4096);
        assert_eq!(data[0], payload[pos as usize]);
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    report(
        "random_read_encrypted_64x4k",
        elapsed_ms,
        store.snapshot(),
        0,
        "64 random 4 KiB reads",
    );
}

fn bench_direct_write_chunks() {
    let store = Arc::new(CountingStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let root = block_on(tree.put_directory(Vec::new())).unwrap();
    let publisher = Arc::new(CountingPublisher::new());
    let fs =
        HashtreeFuse::new_with_publisher(store.clone(), root, Some(publisher.clone())).unwrap();

    let payload = deterministic_bytes(4 * 1024 * 1024, 3);
    let file = fs.create_file(ROOT_INODE, "upload.bin").unwrap();

    store.reset();
    publisher.reset();
    let start = Instant::now();
    let chunk = 128 * 1024usize;
    for (i, slice) in payload.chunks(chunk).enumerate() {
        let written = fs
            .write_file(file.inode, (i * chunk) as u64, slice)
            .unwrap();
        assert_eq!(written as usize, slice.len());
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(fs.get_attr(file.inode).unwrap().size, payload.len() as u64);
    let mib_s = (payload.len() as f64 / (1024.0 * 1024.0)) / (elapsed_ms / 1000.0);
    report(
        "direct_write_enc_4mib_32x128k",
        elapsed_ms,
        store.snapshot(),
        publisher.count(),
        &format!("{mib_s:.1} MiB/s"),
    );
}

fn bench_truncate_large() {
    let store = Arc::new(CountingStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let payload = deterministic_bytes(16 * 1024 * 1024, 4);
    let (file_cid, size) = block_on(tree.put(&payload)).unwrap();
    let root = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("zero.bin", &file_cid)
            .with_size(size)
            .with_link_type(LinkType::File),
        TreeDirEntry::from_cid("half.bin", &file_cid)
            .with_size(size)
            .with_link_type(LinkType::File),
    ]))
    .unwrap();

    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let zero_attr = fs.lookup_child(ROOT_INODE, "zero.bin").unwrap();
    let half_attr = fs.lookup_child(ROOT_INODE, "half.bin").unwrap();

    store.reset();
    let start = Instant::now();
    fs.truncate_file(zero_attr.inode, 0).unwrap();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    report(
        "truncate_to_zero_16mib",
        elapsed_ms,
        store.snapshot(),
        0,
        "16 MiB -> 0",
    );

    store.reset();
    let start = Instant::now();
    fs.truncate_file(half_attr.inode, 8 * 1024 * 1024).unwrap();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(fs.get_attr(half_attr.inode).unwrap().size, 8 * 1024 * 1024);
    report(
        "truncate_shrink_16mib_to_8mib",
        elapsed_ms,
        store.snapshot(),
        0,
        "16 MiB -> 8 MiB",
    );
}

fn bench_ls_stat_nested(file_count: usize, max_links: Option<usize>, label: &str) {
    let store = Arc::new(CountingStore::new());
    let mut cfg = HashTreeConfig::new(store.clone());
    if let Some(m) = max_links {
        cfg = cfg.with_max_links(m);
    }
    let tree = HashTree::new(cfg);

    let mut leaf_entries = Vec::with_capacity(file_count);
    for i in 0..file_count {
        let body = format!("content-{i:04}");
        let (cid, size) = block_on(tree.put(body.as_bytes())).unwrap();
        leaf_entries.push(
            TreeDirEntry::from_cid(format!("file-{i:04}.txt"), &cid)
                .with_size(size)
                .with_link_type(LinkType::Blob),
        );
    }
    let c_cid = block_on(tree.put_directory(leaf_entries)).unwrap();
    let b_cid = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("c", &c_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();
    let a_cid = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("b", &b_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();
    let root = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("a", &a_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();

    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let a = fs.lookup_child(ROOT_INODE, "a").unwrap();
    let b = fs.lookup_child(a.inode, "b").unwrap();
    let c = fs.lookup_child(b.inode, "c").unwrap();

    store.reset();
    let start = Instant::now();
    let entries = fs.read_dir(c.inode).unwrap();
    assert_eq!(entries.len(), file_count);
    for entry in &entries {
        let looked = fs.lookup_child(c.inode, &entry.name).unwrap();
        let attr = fs.get_attr(looked.inode).unwrap();
        assert!(attr.size > 0);
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    report(
        label,
        elapsed_ms,
        store.snapshot(),
        0,
        &format!("{file_count} files (readdir+lookup+stat)"),
    );
}

fn bench_negative_lookups() {
    let store = Arc::new(CountingStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let mut entries = Vec::with_capacity(500);
    for i in 0..500 {
        let body = format!("v-{i}");
        let (cid, size) = block_on(tree.put(body.as_bytes())).unwrap();
        entries.push(
            TreeDirEntry::from_cid(format!("item-{i:04}.txt"), &cid)
                .with_size(size)
                .with_link_type(LinkType::Blob),
        );
    }
    let root = block_on(tree.put_directory(entries)).unwrap();
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let _ = fs.read_dir(ROOT_INODE).unwrap();

    store.reset();
    let start = Instant::now();
    for i in 0..500 {
        let name = format!("._item-{i:04}.txt");
        assert!(matches!(
            fs.lookup_child(ROOT_INODE, &name),
            Err(FsError::NotFound)
        ));
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    report(
        "negative_lookups_500_in_500dir",
        elapsed_ms,
        store.snapshot(),
        0,
        "500 ENOENT lookups",
    );
}

fn bench_stat_empty_files() {
    let store = Arc::new(CountingStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let (empty_cid, _) = block_on(tree.put(&[])).unwrap();
    let mut entries = Vec::with_capacity(200);
    for i in 0..200 {
        entries.push(
            TreeDirEntry::from_cid(format!("empty-{i:03}.txt"), &empty_cid)
                .with_size(0)
                .with_link_type(LinkType::Blob),
        );
    }
    let root = block_on(tree.put_directory(entries)).unwrap();
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let dir = fs.read_dir(ROOT_INODE).unwrap();

    store.reset();
    let start = Instant::now();
    for _ in 0..5 {
        for entry in &dir {
            let attr = fs.get_attr(entry.inode).unwrap();
            assert_eq!(attr.size, 0);
        }
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    report(
        "stat_empty_files_5x200",
        elapsed_ms,
        store.snapshot(),
        0,
        "1000 get_attr on 0-byte files",
    );
}

fn bench_hot_small_file_reads() {
    let store = Arc::new(CountingStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let payload = deterministic_bytes(4096, 7);
    let (file_cid, size) = block_on(tree.put(&payload)).unwrap();
    let c_cid = block_on(tree.put_directory(vec![TreeDirEntry::from_cid(
        "hot.txt", &file_cid,
    )
    .with_size(size)
    .with_link_type(LinkType::Blob)]))
    .unwrap();
    let b_cid = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("c", &c_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();
    let a_cid = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("b", &b_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();
    let root = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("a", &a_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();

    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let a = fs.lookup_child(ROOT_INODE, "a").unwrap();
    let b = fs.lookup_child(a.inode, "b").unwrap();
    let c = fs.lookup_child(b.inode, "c").unwrap();
    let hot = fs.lookup_child(c.inode, "hot.txt").unwrap();

    store.reset();
    let start = Instant::now();
    for _ in 0..500 {
        let attr = fs.get_attr(hot.inode).unwrap();
        let data = fs.read_file(hot.inode, 0, attr.size as u32).unwrap();
        assert_eq!(data.len(), 4096);
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    report(
        "hot_small_file_reads_500x4k",
        elapsed_ms,
        store.snapshot(),
        0,
        "500 stat+read at depth 3",
    );
}

fn bench_replace_root_1000_inodes() {
    let store = Arc::new(CountingStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));

    let mut top_entries = Vec::new();
    for d in 0..20 {
        let mut sub = Vec::new();
        for f in 0..50 {
            let body = format!("d{d}-f{f}");
            let (cid, size) = block_on(tree.put(body.as_bytes())).unwrap();
            sub.push(
                TreeDirEntry::from_cid(format!("f-{f:03}.txt"), &cid)
                    .with_size(size)
                    .with_link_type(LinkType::Blob),
            );
        }
        let d_cid = block_on(tree.put_directory(sub)).unwrap();
        top_entries.push(
            TreeDirEntry::from_cid(format!("dir-{d:02}"), &d_cid).with_link_type(LinkType::Dir),
        );
    }
    let root = block_on(tree.put_directory(top_entries)).unwrap();
    let fs = HashtreeFuse::new(store.clone(), root.clone()).unwrap();

    // Populate all 1,020 known inodes by traversing everything.
    for dir in fs.read_dir(ROOT_INODE).unwrap() {
        let _ = fs.read_dir(dir.inode).unwrap();
    }

    // Remote update modifies just ONE file in dir-07.
    let (new_blob, new_size) = block_on(tree.put(b"remote-change")).unwrap();
    let new_root = block_on(tree.set_entry(
        &root,
        &["dir-07"],
        "f-025.txt",
        &new_blob,
        new_size,
        LinkType::Blob,
    ))
    .unwrap();

    store.reset();
    let start = Instant::now();
    fs.replace_root(new_root).unwrap();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    report(
        "replace_root_1000inodes_1change",
        elapsed_ms,
        store.snapshot(),
        0,
        "20 dirs x 50 files, 1 modified",
    );
}

fn bench_same_dir_rename() {
    let store = Arc::new(CountingStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let mut entries = Vec::new();
    for i in 0..100 {
        let (cid, size) = block_on(tree.put(format!("r-{i}").as_bytes())).unwrap();
        entries.push(
            TreeDirEntry::from_cid(format!("f-{i:03}.txt"), &cid)
                .with_size(size)
                .with_link_type(LinkType::Blob),
        );
    }
    let c_cid = block_on(tree.put_directory(entries)).unwrap();
    let b_cid = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("c", &c_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();
    let a_cid = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("b", &b_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();
    let root = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("a", &a_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();

    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let a = fs.lookup_child(ROOT_INODE, "a").unwrap();
    let b = fs.lookup_child(a.inode, "b").unwrap();
    let c = fs.lookup_child(b.inode, "c").unwrap();
    let _ = fs.read_dir(c.inode).unwrap();

    store.reset();
    let start = Instant::now();
    for i in 0..100 {
        let old = format!("f-{i:03}.txt");
        let new = format!("g-{i:03}.txt");
        fs.rename(c.inode, &old, c.inode, &new).unwrap();
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    report(
        "same_dir_rename_100_depth3",
        elapsed_ms,
        store.snapshot(),
        0,
        "100 renames in 100-file dir",
    );
}

fn bench_create_write_small() {
    let store = Arc::new(CountingStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let c_cid = block_on(tree.put_directory(Vec::new())).unwrap();
    let b_cid = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("c", &c_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();
    let a_cid = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("b", &b_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();
    let root = block_on(tree.put_directory(vec![
        TreeDirEntry::from_cid("a", &a_cid).with_link_type(LinkType::Dir),
    ]))
    .unwrap();

    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let a = fs.lookup_child(ROOT_INODE, "a").unwrap();
    let b = fs.lookup_child(a.inode, "b").unwrap();
    let c = fs.lookup_child(b.inode, "c").unwrap();
    let payload = deterministic_bytes(4096, 9);

    store.reset();
    let start = Instant::now();
    for i in 0..100 {
        let file = fs.create_file(c.inode, &format!("s-{i:03}.bin")).unwrap();
        fs.write_file(file.inode, 0, &payload).unwrap();
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    report(
        "create_write_small_100x4k_depth3",
        elapsed_ms,
        store.snapshot(),
        0,
        "100 create+write 4 KiB",
    );
}

fn main() {
    println!("=== hashtree-fuse benchmark suite ===");
    bench_seq_read(true);
    bench_seq_read(false);
    bench_random_read_encrypted();
    bench_direct_write_chunks();
    bench_truncate_large();
    bench_ls_stat_nested(500, None, "ls_stat_nested_500_flat");
    bench_ls_stat_nested(500, Some(16), "ls_stat_nested_500_fanout");
    bench_negative_lookups();
    bench_stat_empty_files();
    bench_hot_small_file_reads();
    bench_replace_root_1000_inodes();
    bench_same_dir_rename();
    bench_create_write_small();
}
