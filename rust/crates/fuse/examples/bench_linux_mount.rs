#[cfg(all(feature = "fuse", target_os = "linux"))]
mod linux_bench {
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    use futures::executor::block_on;
    use hashtree_core::{
        DirEntry as TreeDirEntry, HashTree, HashTreeConfig, LinkType, MemoryStore,
    };
    use hashtree_fuse::{FsError, HashtreeFuse, RootPublisher, ROOT_INODE};

    struct CountPublisher(AtomicU64);

    impl CountPublisher {
        fn new() -> Self {
            Self(AtomicU64::new(0))
        }
        fn reset(&self) {
            self.0.store(0, Ordering::Relaxed);
        }
        fn get(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    impl RootPublisher for CountPublisher {
        fn publish(&self, _cid: &hashtree_core::Cid) -> Result<(), FsError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    struct Mounted {
        unmounter: fuser::SessionUnmounter,
        worker: Option<thread::JoinHandle<std::io::Result<()>>>,
    }

    impl Mounted {
        fn new(filesystem: HashtreeFuse<MemoryStore>, path: &Path) -> Self {
            let mut session = fuser::Session::new(filesystem, path, &[]).unwrap();
            let unmounter = session.unmount_callable();
            let worker = Some(thread::spawn(move || session.run()));
            // Wait until root directory is readable through FUSE.
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            while fs::read_dir(path).is_err() {
                assert!(Instant::now() < deadline, "mount did not become ready");
                thread::sleep(std::time::Duration::from_millis(10));
            }
            Self { unmounter, worker }
        }
    }

    impl Drop for Mounted {
        fn drop(&mut self) {
            let _ = self.unmounter.unmount();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut x = 0x1357_9bdfu32 ^ (seed as u32);
        for chunk in out.chunks_mut(4) {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let b = x.to_le_bytes();
            let n = chunk.len();
            chunk.copy_from_slice(&b[..n]);
        }
        out
    }

    pub fn run() {
        assert!(Path::new("/dev/fuse").exists(), "/dev/fuse unavailable");
        let mountpoint =
            std::env::temp_dir().join(format!("hashtree-fuse-bench-{}", std::process::id()));
        let _ = fs::remove_dir(&mountpoint);
        fs::create_dir(&mountpoint).expect("create mountpoint");

        let store = Arc::new(MemoryStore::new());
        let tree = HashTree::new(HashTreeConfig::new(store.clone()));

        // Prepare a tree with:
        // - /read8m.bin (8 MiB encrypted pre-existing file for cold/warm read benchmarks)
        // - /a/b/c/ with 300 files for ls+stat and negative stat benchmarks
        // - /dirs/d-00..d-09 with 50 files each (500 files) for replace_root benchmark
        let read_payload = pattern(8 * 1024 * 1024, 1);
        let (read_cid, read_sz) = block_on(tree.put(&read_payload)).unwrap();

        let mut leaf_300 = Vec::with_capacity(300);
        for i in 0..300 {
            let (cid, sz) = block_on(tree.put(format!("body-{i:04}").as_bytes())).unwrap();
            leaf_300.push(
                TreeDirEntry::from_cid(format!("f-{i:04}.txt"), &cid)
                    .with_size(sz)
                    .with_link_type(LinkType::Blob),
            );
        }
        let c_cid = block_on(tree.put_directory(leaf_300)).unwrap();
        let b_cid = block_on(tree.put_directory(vec![
            TreeDirEntry::from_cid("c", &c_cid).with_link_type(LinkType::Dir),
        ]))
        .unwrap();
        let a_cid = block_on(tree.put_directory(vec![
            TreeDirEntry::from_cid("b", &b_cid).with_link_type(LinkType::Dir),
        ]))
        .unwrap();

        let mut dir_entries = Vec::new();
        for d in 0..10 {
            let mut files = Vec::new();
            for f in 0..50 {
                let (cid, sz) = block_on(tree.put(format!("d{d}-f{f}").as_bytes())).unwrap();
                files.push(
                    TreeDirEntry::from_cid(format!("item-{f:02}.txt"), &cid)
                        .with_size(sz)
                        .with_link_type(LinkType::Blob),
                );
            }
            let d_cid = block_on(tree.put_directory(files)).unwrap();
            dir_entries.push(
                TreeDirEntry::from_cid(format!("d-{d:02}"), &d_cid).with_link_type(LinkType::Dir),
            );
        }
        let dirs_cid = block_on(tree.put_directory(dir_entries)).unwrap();

        let root = block_on(tree.put_directory(vec![
            TreeDirEntry::from_cid("read8m.bin", &read_cid)
                .with_size(read_sz)
                .with_link_type(LinkType::File),
            TreeDirEntry::from_cid("a", &a_cid).with_link_type(LinkType::Dir),
            TreeDirEntry::from_cid("dirs", &dirs_cid).with_link_type(LinkType::Dir),
        ]))
        .unwrap();

        let publisher = Arc::new(CountPublisher::new());
        let filesystem =
            HashtreeFuse::new_with_publisher(store.clone(), root, Some(publisher.clone())).unwrap();
        let mounted = Mounted::new(filesystem.clone(), &mountpoint);

        println!("=== real Linux /dev/fuse benchmark ===");

        // 1. Cold 8 MiB encrypted read through Linux kernel FUSE
        let t0 = Instant::now();
        let got = fs::read(mountpoint.join("read8m.bin")).unwrap();
        let cold_read_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(got.len(), read_payload.len());
        assert_eq!(got[0], read_payload[0]);
        assert_eq!(got[got.len() - 1], read_payload[read_payload.len() - 1]);
        println!(
            "mount_read_enc_8mib_cold             | {:8.2} ms | {:7.1} MiB/s",
            cold_read_ms,
            8.0 / (cold_read_ms / 1000.0)
        );

        // 2. Warm 8 MiB encrypted read (exercises kernel page cache / FOPEN_KEEP_CACHE)
        let t0 = Instant::now();
        let got2 = fs::read(mountpoint.join("read8m.bin")).unwrap();
        let warm_read_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(got2.len(), read_payload.len());
        println!(
            "mount_read_enc_8mib_warm             | {:8.2} ms | {:7.1} MiB/s",
            warm_read_ms,
            8.0 / (warm_read_ms / 1000.0)
        );

        // 3. Write 4 MiB encrypted file through Linux kernel FUSE
        let write_payload = pattern(4 * 1024 * 1024, 2);
        publisher.reset();
        let t0 = Instant::now();
        fs::write(mountpoint.join("write4m.bin"), &write_payload).unwrap();
        let write_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let write_pubs = publisher.get();
        println!(
            "mount_write_enc_4mib                 | {:8.2} ms | {:7.1} MiB/s | pub={write_pubs}",
            write_ms,
            4.0 / (write_ms / 1000.0)
        );

        // 4. Overwrite existing 4 MiB file (O_TRUNC + write + close)
        let write_payload2 = pattern(4 * 1024 * 1024, 3);
        publisher.reset();
        let t0 = Instant::now();
        fs::write(mountpoint.join("write4m.bin"), &write_payload2).unwrap();
        let overwrite_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let overwrite_pubs = publisher.get();
        println!(
            "mount_overwrite_enc_4mib             | {:8.2} ms | {:7.1} MiB/s | pub={overwrite_pubs}",
            overwrite_ms,
            4.0 / (overwrite_ms / 1000.0)
        );
        assert_eq!(
            fs::read(mountpoint.join("write4m.bin")).unwrap(),
            write_payload2
        );

        // 5. ls + stat of 300 files at depth 3 (/a/b/c)
        let dir_c = mountpoint.join("a/b/c");
        let t0 = Instant::now();
        let mut count = 0usize;
        for entry in fs::read_dir(&dir_c).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            assert!(meta.len() > 0);
            count += 1;
        }
        let ls_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(count, 300);
        println!(
            "mount_ls_stat_300_depth3             | {:8.2} ms | 300 files",
            ls_ms
        );

        // 6. 300 negative lookups (ENOENT)
        let t0 = Instant::now();
        for i in 0..300 {
            assert!(fs::metadata(dir_c.join(format!("._missing-{i:04}"))).is_err());
        }
        let neg_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "mount_negative_stat_300              | {:8.2} ms | 300 ENOENT",
            neg_ms
        );

        // 7. Populate 500 known inodes under /dirs, then apply remote replace_root (1 changed file)
        for d in 0..10 {
            let sub = mountpoint.join(format!("dirs/d-{d:02}"));
            for entry in fs::read_dir(&sub).unwrap() {
                let _ = entry.unwrap().metadata().unwrap();
            }
        }
        let remote = HashtreeFuse::new(store.clone(), filesystem.current_root()).unwrap();
        let dirs_ino = remote.lookup_child(ROOT_INODE, "dirs").unwrap().inode;
        let d4_ino = remote.lookup_child(dirs_ino, "d-04").unwrap().inode;
        let target_ino = remote.lookup_child(d4_ino, "item-12.txt").unwrap().inode;
        remote.truncate_file(target_ino, 0).unwrap();
        remote.write_file(target_ino, 0, b"updated-remote").unwrap();

        let t0 = Instant::now();
        filesystem.replace_root(remote.current_root()).unwrap();
        let replace_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            fs::read(mountpoint.join("dirs/d-04/item-12.txt")).unwrap(),
            b"updated-remote"
        );
        println!(
            "mount_replace_root_500inodes_1change | {:8.2} ms | verified fresh read",
            replace_ms
        );

        drop(mounted);
        let _ = fs::remove_dir(&mountpoint);
    }
}

fn main() {
    #[cfg(all(feature = "fuse", target_os = "linux"))]
    linux_bench::run();

    #[cfg(not(all(feature = "fuse", target_os = "linux")))]
    eprintln!("bench_linux_mount requires Linux with --features fuse");
}
