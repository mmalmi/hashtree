use super::*;
use hashtree_core::store::MemoryStore;
use std::{fs, io, path::PathBuf, thread};

struct Mounted {
    unmounter: fuser::SessionUnmounter,
    worker: Option<thread::JoinHandle<io::Result<()>>>,
    filesystem: HashtreeFuse<MemoryStore>,
}

impl Mounted {
    fn new(filesystem: HashtreeFuse<MemoryStore>, path: &std::path::Path) -> Self {
        let mut session = fuser::Session::new(filesystem.clone(), path, &[]).unwrap();
        filesystem.set_notifier(session.notifier());
        let unmounter = session.unmount_callable();
        let worker = Some(thread::spawn(move || session.run()));
        Self {
            unmounter,
            worker,
            filesystem,
        }
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.unmounter
            .unmount()
            .expect("unmount owned test filesystem");
        self.worker.take().unwrap().join().unwrap().unwrap();
        self.filesystem.clear_notifier();
    }
}

struct MountDirectory(PathBuf);

impl Drop for MountDirectory {
    fn drop(&mut self) {
        // Never recursively remove a path that might still be mounted.
        let _ = fs::remove_dir(&self.0);
    }
}

#[test]
#[ignore = "requires an admitted non-root Linux runner with /dev/fuse and fusermount3"]
fn real_mount_crud_remote_root_and_remount() {
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "must exercise unprivileged mounting"
    );
    assert!(std::path::Path::new("/dev/fuse").exists());
    let path = std::env::temp_dir().join(format!("hashtree-fuse-native-{}", std::process::id()));
    fs::create_dir(&path).expect("create exclusive mount directory");
    let directory = MountDirectory(path);
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let root = block_on(tree.put_directory(Vec::new())).unwrap();
    let filesystem = HashtreeFuse::new(store.clone(), root).unwrap();
    let mounted = Mounted::new(filesystem.clone(), &directory.0);

    fs::create_dir(directory.0.join("docs")).unwrap();
    let draft = directory.0.join("docs/draft.txt");
    fs::write(&draft, b"first").unwrap();
    assert_eq!(fs::read(&draft).unwrap(), b"first");
    fs::write(&draft, b"updated").unwrap();
    let renamed = directory.0.join("docs/renamed.txt");
    fs::rename(&draft, &renamed).unwrap();
    assert_eq!(fs::read(&renamed).unwrap(), b"updated");
    assert_eq!(
        fs::read(&draft).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert!(fs::remove_dir(directory.0.join("docs")).is_err());
    fs::remove_file(&renamed).unwrap();
    fs::remove_dir(directory.0.join("docs")).unwrap();

    fs::write(directory.0.join("cached.txt"), b"old").unwrap();
    fs::write(directory.0.join("removed.txt"), b"gone").unwrap();
    assert_eq!(fs::read(directory.0.join("cached.txt")).unwrap(), b"old");
    assert!(fs::metadata(directory.0.join("removed.txt")).is_ok());
    assert!(fs::metadata(directory.0.join("added.txt")).is_err());
    let remote = HashtreeFuse::new(store, filesystem.current_root()).unwrap();
    let cached = remote.lookup_child(ROOT_INODE, "cached.txt").unwrap();
    remote.write_file(cached.inode, 0, b"new").unwrap();
    remote.unlink(ROOT_INODE, "removed.txt").unwrap();
    let added = remote.create_file(ROOT_INODE, "added.txt").unwrap();
    remote.write_file(added.inode, 0, b"remote").unwrap();
    filesystem.replace_root(remote.current_root()).unwrap();
    assert_eq!(fs::read(directory.0.join("cached.txt")).unwrap(), b"new");
    assert_eq!(fs::read(directory.0.join("added.txt")).unwrap(), b"remote");
    assert_eq!(
        fs::metadata(directory.0.join("removed.txt"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    drop(mounted);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 0);

    let remounted = Mounted::new(filesystem.clone(), &directory.0);
    assert_eq!(fs::read(directory.0.join("added.txt")).unwrap(), b"remote");
    drop(remounted);
    assert!(fuser::Session::new(filesystem, &directory.0.join("missing"), &[]).is_err());
    fs::remove_dir(&directory.0).expect("owned mount directory removed after normal unmount");
    println!("FUSE_NATIVE_ACCEPTANCE: crud=pass remote_root=pass remount=pass errors=pass normal_unmount=pass owned_mount_directory_removed=true");
}

#[test]
#[ignore = "requires an admitted non-root Linux runner with /dev/fuse and fusermount3"]
fn real_mount_encrypted_large_file_pagination_and_cache_coherence() {
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    struct CountPublisher(AtomicU64);
    impl RootPublisher for CountPublisher {
        fn publish(&self, _cid: &Cid) -> Result<(), FsError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    assert!(std::path::Path::new("/dev/fuse").exists());
    let path =
        std::env::temp_dir().join(format!("hashtree-fuse-native-perf-{}", std::process::id()));
    let _ = fs::remove_dir(&path);
    fs::create_dir(&path).expect("create exclusive mount directory");
    let directory = MountDirectory(path);

    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let root = block_on(tree.put_directory(Vec::new())).unwrap();
    let publisher = Arc::new(CountPublisher(AtomicU64::new(0)));
    let filesystem =
        HashtreeFuse::new_with_publisher(store.clone(), root, Some(publisher.clone())).unwrap();
    let mounted = Mounted::new(filesystem.clone(), &directory.0);

    // 1. Multi-chunk encrypted write (8 MiB) & read through real Linux FUSE kernel path.
    let mut payload = vec![0u8; 8 * 1024 * 1024 + 1234];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = (i.wrapping_mul(31).wrapping_add(7) & 0xff) as u8;
    }
    let big_path = directory.0.join("big.bin");
    publisher.0.store(0, Ordering::Relaxed);
    let write_start = Instant::now();
    fs::write(&big_path, &payload).unwrap();
    let write_ms = write_start.elapsed().as_secs_f64() * 1000.0;
    let write_pubs = publisher.0.load(Ordering::Relaxed);
    // create + single flush = at most 2 publishes (never 64+ per-chunk publishes!)
    assert!(
        write_pubs <= 2,
        "expected <= 2 publishes for 8 MiB fs::write, got {write_pubs}"
    );

    let read_start = Instant::now();
    let got = fs::read(&big_path).unwrap();
    let read_ms = read_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(got, payload);

    // Second read exercises FOPEN_KEEP_CACHE kernel page cache.
    let cached_read_start = Instant::now();
    let got2 = fs::read(&big_path).unwrap();
    let cached_read_ms = cached_read_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(got2, payload);

    // Random seek across chunk boundaries.
    let mut file = fs::File::open(&big_path).unwrap();
    let seek_off = 2 * 1024 * 1024 - 100;
    file.seek(SeekFrom::Start(seek_off as u64)).unwrap();
    let mut window = [0u8; 256];
    file.read_exact(&mut window).unwrap();
    assert_eq!(&window[..], &payload[seek_off..seek_off + 256]);
    drop(file);

    // O_TRUNC overwrite with new 5 MiB payload: should publish ONCE on flush!
    let payload2 = vec![0xABu8; 5 * 1024 * 1024 + 77];
    publisher.0.store(0, Ordering::Relaxed);
    fs::write(&big_path, &payload2).unwrap();
    let overwrite_pubs = publisher.0.load(Ordering::Relaxed);
    assert!(
        overwrite_pubs <= 1,
        "expected <= 1 publish for O_TRUNC overwrite, got {overwrite_pubs}"
    );
    assert_eq!(fs::read(&big_path).unwrap(), payload2);

    // Remote root update coherence with FOPEN_KEEP_CACHE active.
    let remote = HashtreeFuse::new(store.clone(), filesystem.current_root()).unwrap();
    let big_entry = remote.lookup_child(ROOT_INODE, "big.bin").unwrap();
    remote.truncate_file(big_entry.inode, 0).unwrap();
    remote
        .write_file(big_entry.inode, 0, b"remote-fresh")
        .unwrap();
    filesystem.replace_root(remote.current_root()).unwrap();
    assert_eq!(fs::read(&big_path).unwrap(), b"remote-fresh");

    // 2. Paginated readdir + stat across 250 files in a nested directory.
    let many_dir = directory.0.join("many");
    fs::create_dir(&many_dir).unwrap();
    let mut dir_entries = Vec::with_capacity(250);
    for i in 0..250 {
        let body = format!("entry-{i:03}");
        let (cid, sz) = block_on(tree.put(body.as_bytes())).unwrap();
        dir_entries.push(
            hashtree_core::DirEntry::from_cid(format!("f-{i:03}.txt"), &cid)
                .with_size(sz)
                .with_link_type(LinkType::Blob),
        );
    }
    let many_cid = block_on(tree.put_directory(dir_entries)).unwrap();
    let root_with_many = block_on(tree.set_entry(
        &filesystem.current_root(),
        &[],
        "many",
        &many_cid,
        0,
        LinkType::Fanout,
    ))
    .unwrap();
    filesystem.replace_root(root_with_many).unwrap();

    let ls_start = Instant::now();
    let listed: Vec<_> = fs::read_dir(&many_dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            assert!(meta.len() > 0);
            entry.file_name().to_string_lossy().into_owned()
        })
        .collect();
    let ls_ms = ls_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(listed.len(), 250);

    drop(mounted);
    fs::remove_dir(&directory.0).expect("owned perf mount directory removed");
    println!(
        "FUSE_NATIVE_PERF: write_8mib_ms={write_ms:.2} write_pubs={write_pubs} read_8mib_ms={read_ms:.2} cached_read_8mib_ms={cached_read_ms:.2} overwrite_pubs={overwrite_pubs} ls_stat_250_ms={ls_ms:.2}"
    );
}
