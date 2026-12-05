use super::*;
use hashtree_core::store::MemoryStore;
use hashtree_core::{sha256, to_hex, DEFAULT_CHUNK_SIZE};

#[cfg(feature = "fuse")]
use super::fuse_impl::{current_fs_stats, fallback_fs_stats};

struct RecordingPublisher {
    updates: Mutex<Vec<Cid>>,
}

impl RecordingPublisher {
    fn new() -> Self {
        Self {
            updates: Mutex::new(Vec::new()),
        }
    }

    fn updates(&self) -> Vec<Cid> {
        self.updates.lock().unwrap().clone()
    }
}

impl RootPublisher for RecordingPublisher {
    fn publish(&self, cid: &Cid) -> Result<(), FsError> {
        self.updates.lock().unwrap().push(cid.clone());
        Ok(())
    }
}

async fn empty_root(store: Arc<MemoryStore>) -> Cid {
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    tree.put_directory(Vec::new()).await.unwrap()
}

async fn empty_public_root(store: Arc<MemoryStore>) -> Cid {
    let tree = HashTree::new(HashTreeConfig::new(store.clone()).public());
    tree.put_directory(Vec::new()).await.unwrap()
}

#[tokio::test]
async fn test_create_write_read_file() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();

    let attr = fs.create_file(ROOT_INODE, "hello.txt").unwrap();
    assert_eq!(attr.kind, EntryKind::File);

    fs.write_file(attr.inode, 0, b"hello").unwrap();
    let read = fs.read_file(attr.inode, 0, 5).unwrap();
    assert_eq!(read, b"hello");

    let tree = HashTree::new(HashTreeConfig::new(store));
    let entries = tree.list_directory(&fs.current_root()).await.unwrap();
    let file = entries
        .iter()
        .find(|entry| entry.name == "hello.txt")
        .unwrap();
    assert_eq!(
        file.meta
            .as_ref()
            .and_then(|meta| meta.get("whole_file_hash"))
            .and_then(serde_json::Value::as_str),
        Some("2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824")
    );
}

#[tokio::test]
async fn test_mkdir_and_rename() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();

    let dir = fs.mkdir(ROOT_INODE, "docs").unwrap();
    let file = fs.create_file(dir.inode, "draft.txt").unwrap();
    fs.write_file(file.inode, 0, b"data").unwrap();

    fs.rename(dir.inode, "draft.txt", dir.inode, "final.txt")
        .unwrap();
    let entries = fs.read_dir(dir.inode).unwrap();
    let names: Vec<String> = entries.into_iter().map(|e| e.name).collect();
    assert!(names.contains(&"final.txt".to_string()));
    assert!(!names.contains(&"draft.txt".to_string()));

    let tree = HashTree::new(HashTreeConfig::new(store));
    let docs = tree
        .resolve(&fs.current_root(), "docs")
        .await
        .unwrap()
        .unwrap();
    let entries = tree.list_directory(&docs).await.unwrap();
    let file = entries
        .iter()
        .find(|entry| entry.name == "final.txt")
        .unwrap();
    let expected_hash = to_hex(&sha256(b"data"));
    assert_eq!(
        file.meta
            .as_ref()
            .and_then(|meta| meta.get("whole_file_hash"))
            .and_then(serde_json::Value::as_str),
        Some(expected_hash.as_str())
    );
}

#[tokio::test]
async fn test_truncate_file() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store, root).unwrap();

    let file = fs.create_file(ROOT_INODE, "file.bin").unwrap();
    fs.write_file(file.inode, 0, b"abcdef").unwrap();
    fs.truncate_file(file.inode, 3).unwrap();
    let read = fs.read_file(file.inode, 0, 10).unwrap();
    assert_eq!(read, b"abc");
}

#[tokio::test]
async fn test_directory_refresh_sentinel_is_virtual() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store, root.clone()).unwrap();

    let entries = fs.read_dir(ROOT_INODE).unwrap();
    assert!(!entries
        .iter()
        .any(|entry| entry.name == DIRECTORY_REFRESH_SENTINEL_NAME));
    let sentinel = fs
        .lookup_child(ROOT_INODE, DIRECTORY_REFRESH_SENTINEL_NAME)
        .unwrap();
    assert_eq!(sentinel.kind, EntryKind::File);
    assert!(fs.read_file(sentinel.inode, 0, 10).unwrap().is_empty());
    assert!(fs
        .create_file(ROOT_INODE, DIRECTORY_REFRESH_SENTINEL_NAME)
        .is_err());
    fs.unlink(ROOT_INODE, DIRECTORY_REFRESH_SENTINEL_NAME)
        .unwrap();
    assert_eq!(fs.current_root(), root);
}

#[test]
fn test_directory_refresh_sentinel_is_not_hidden() {
    assert!(!DIRECTORY_REFRESH_SENTINEL_NAME.starts_with('.'));
}

#[tokio::test]
async fn test_publisher_invoked() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let publisher = Arc::new(RecordingPublisher::new());
    let fs = HashtreeFuse::new_with_publisher(store, root, Some(publisher.clone())).unwrap();

    let file = fs.create_file(ROOT_INODE, "note.txt").unwrap();
    fs.write_file(file.inode, 0, b"note").unwrap();

    let updates = publisher.updates();
    assert!(!updates.is_empty());
    assert_eq!(updates.last().unwrap(), &fs.current_root());
}

#[tokio::test]
async fn test_replace_root_refreshes_visible_tree_without_publishing() {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let root = empty_root(store.clone()).await;
    let publisher = Arc::new(RecordingPublisher::new());
    let fs = HashtreeFuse::new_with_publisher(store, root, Some(publisher.clone())).unwrap();

    let old_file = fs.create_file(ROOT_INODE, "old.txt").unwrap();
    fs.write_file(old_file.inode, 0, b"old").unwrap();
    assert!(!publisher.updates().is_empty());
    publisher.updates.lock().unwrap().clear();

    let (new_blob, new_size) = tree.put(b"new").await.unwrap();
    let new_root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid(
            "new.txt", &new_blob,
        )
        .with_size(new_size)
        .with_link_type(LinkType::Blob)])
        .await
        .unwrap();

    let old_lookup = fs.lookup_child(ROOT_INODE, "old.txt").unwrap();
    fs.replace_root(new_root.clone()).unwrap();

    assert_eq!(fs.current_root(), new_root);
    assert!(fs.lookup_child(ROOT_INODE, "old.txt").is_err());
    let new_lookup = fs.lookup_child(ROOT_INODE, "new.txt").unwrap();
    assert_ne!(old_lookup.inode, new_lookup.inode);
    assert_eq!(fs.read_file(new_lookup.inode, 0, 3).unwrap(), b"new");
    assert!(publisher.updates().is_empty());
}

#[tokio::test]
async fn test_replace_root_if_current_preserves_dirty_root() {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store, root.clone()).unwrap();

    let local = fs.create_file(ROOT_INODE, "local.txt").unwrap();
    fs.write_file(local.inode, 0, b"local").unwrap();
    let dirty_root = fs.current_root();

    let (remote_blob, remote_size) = tree.put(b"remote").await.unwrap();
    let remote_root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid(
            "remote.txt",
            &remote_blob,
        )
        .with_size(remote_size)
        .with_link_type(LinkType::Blob)])
        .await
        .unwrap();

    let replaced = fs
        .replace_root_if_current(&root, remote_root.clone())
        .unwrap();

    assert!(!replaced);
    assert_eq!(fs.current_root(), dirty_root);
    assert!(fs.lookup_child(ROOT_INODE, "local.txt").is_ok());
    assert!(fs.lookup_child(ROOT_INODE, "remote.txt").is_err());

    let replaced = fs
        .replace_root_if_current(&dirty_root, remote_root.clone())
        .unwrap();
    assert!(replaced);
    assert_eq!(fs.current_root(), remote_root);
}

#[cfg(feature = "fuse")]
#[tokio::test]
async fn test_replace_root_invalidates_removed_entries_without_inode_notification() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();

    let old_file = fs.create_file(ROOT_INODE, "old.txt").unwrap();
    fs.write_file(old_file.inode, 0, b"old").unwrap();
    let new_root = empty_root(store).await;

    let invalidations = fs.changed_known_entries_for_root(&new_root);

    assert!(invalidations.contains(&FuseInvalidation::Entry {
        parent: ROOT_INODE,
        name: "old.txt".to_string(),
    }));
    assert_eq!(invalidations.len(), 2);
}

#[cfg(feature = "fuse")]
#[tokio::test]
async fn test_replace_root_emits_delete_invalidation_for_removed_entries() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();

    let old_file = fs.create_file(ROOT_INODE, "old.txt").unwrap();
    fs.write_file(old_file.inode, 0, b"old").unwrap();
    let new_root = empty_root(store).await;

    let invalidations = fs.changed_known_entries_for_root(&new_root);

    assert!(invalidations.contains(&FuseInvalidation::Delete {
        parent: ROOT_INODE,
        child: old_file.inode,
        name: "old.txt".to_string(),
    }));
    assert_eq!(
        fs.removed_known_entry_paths_for_root(&new_root),
        vec![vec!["old.txt".to_string()]]
    );
    let delete_index = invalidations
        .iter()
        .position(|invalidation| {
            matches!(invalidation, FuseInvalidation::Delete { name, .. } if name == "old.txt")
        })
        .unwrap();
    let entry_index = invalidations
        .iter()
        .position(|invalidation| {
            matches!(invalidation, FuseInvalidation::Entry { name, .. } if name == "old.txt")
        })
        .unwrap();
    assert!(entry_index < delete_index);
}

#[cfg(feature = "fuse")]
#[tokio::test]
async fn test_replace_root_invalidates_changed_known_entry_by_name_and_new_inode() {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let (old_blob, old_size) = tree.put(b"old").await.unwrap();
    let root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid(
            "note.txt", &old_blob,
        )
        .with_size(old_size)
        .with_link_type(LinkType::Blob)])
        .await
        .unwrap();
    let fs = HashtreeFuse::new(store, root).unwrap();
    let old_file = fs.lookup_child(ROOT_INODE, "note.txt").unwrap();

    let (new_blob, new_size) = tree.put(b"new").await.unwrap();
    let new_root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid(
            "note.txt", &new_blob,
        )
        .with_size(new_size)
        .with_link_type(LinkType::Blob)])
        .await
        .unwrap();

    let invalidations = fs.changed_known_entries_for_root(&new_root);

    assert!(invalidations.contains(&FuseInvalidation::Entry {
        parent: ROOT_INODE,
        name: "note.txt".to_string(),
    }));
    assert_eq!(invalidations.len(), 1);

    fs.replace_root(new_root).unwrap();
    let new_file = fs.lookup_child(ROOT_INODE, "note.txt").unwrap();
    assert_ne!(old_file.inode, new_file.inode);
    assert_eq!(fs.read_file(new_file.inode, 0, 3).unwrap(), b"new");
}

#[cfg(feature = "fuse")]
#[tokio::test]
async fn test_replace_root_invalidates_removed_name_without_known_child_inode() {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let (old_blob, old_size) = tree.put(b"old").await.unwrap();
    let root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid(
            "old.txt", &old_blob,
        )
        .with_size(old_size)
        .with_link_type(LinkType::Blob)])
        .await
        .unwrap();
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let new_root = empty_root(store).await;

    let invalidations = fs.changed_known_entries_for_root(&new_root);

    assert!(invalidations.contains(&FuseInvalidation::Entry {
        parent: ROOT_INODE,
        name: "old.txt".to_string(),
    }));
}

#[tokio::test]
async fn test_refresh_unlink_does_not_publish_or_change_root() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let publisher = Arc::new(RecordingPublisher::new());
    let fs = HashtreeFuse::new_with_publisher(store, root, Some(publisher.clone())).unwrap();

    let old_file = fs.create_file(ROOT_INODE, "old.txt").unwrap();
    fs.write_file(old_file.inode, 0, b"old").unwrap();
    let old_root = fs.current_root();
    publisher.updates.lock().unwrap().clear();

    fs.begin_refresh_unlinks(vec![vec!["old.txt".to_string()]]);
    fs.unlink(ROOT_INODE, "old.txt").unwrap();

    assert_eq!(fs.current_root(), old_root);
    assert!(publisher.updates().is_empty());
    assert!(fs.lookup_child(ROOT_INODE, "old.txt").is_ok());
}

#[cfg(feature = "fuse")]
#[tokio::test]
async fn test_replace_root_invalidates_added_entries_by_name() {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store, root).unwrap();

    let (new_blob, new_size) = tree.put(b"new").await.unwrap();
    let new_root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid(
            "new.txt", &new_blob,
        )
        .with_size(new_size)
        .with_link_type(LinkType::Blob)])
        .await
        .unwrap();

    let invalidations = fs.changed_known_entries_for_root(&new_root);

    assert!(invalidations.contains(&FuseInvalidation::Entry {
        parent: ROOT_INODE,
        name: "new.txt".to_string(),
    }));
}

#[tokio::test]
async fn test_replace_root_preserves_existing_directory_inodes() {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store, root).unwrap();

    let docs = fs.mkdir(ROOT_INODE, "docs").unwrap();
    let old_file = fs.create_file(docs.inode, "old.txt").unwrap();
    fs.write_file(old_file.inode, 0, b"old").unwrap();
    let old_entries = fs.read_dir(docs.inode).unwrap();
    assert!(old_entries.iter().any(|entry| entry.name == "old.txt"));

    let (new_blob, new_size) = tree.put(b"new").await.unwrap();
    let new_docs = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid(
            "new.txt", &new_blob,
        )
        .with_size(new_size)
        .with_link_type(LinkType::Blob)])
        .await
        .unwrap();
    let new_root = tree
        .put_directory(vec![
            hashtree_core::DirEntry::from_cid("docs", &new_docs).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();

    fs.replace_root(new_root).unwrap();

    assert_eq!(
        fs.lookup_child(ROOT_INODE, "docs").unwrap().inode,
        docs.inode
    );
    assert_eq!(fs.get_attr(docs.inode).unwrap().kind, EntryKind::Directory);
    let new_entries = fs.read_dir(docs.inode).unwrap();
    let names: Vec<String> = new_entries.into_iter().map(|entry| entry.name).collect();
    assert!(names.contains(&"new.txt".to_string()));
    assert!(!names.contains(&"old.txt".to_string()));
}

#[tokio::test]
async fn test_fanout_directory_entry_behaves_as_directory() {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()).with_max_links(2));
    let mut fanout_entries = Vec::new();
    for index in 0..5 {
        let body = format!("file-{index}");
        let (cid, size) = tree.put(body.as_bytes()).await.unwrap();
        fanout_entries.push(
            hashtree_core::DirEntry::from_cid(format!("file-{index}.txt"), &cid)
                .with_size(size)
                .with_link_type(LinkType::Blob),
        );
    }
    let fanout_dir = tree.put_directory(fanout_entries).await.unwrap();
    let root = tree
        .put_directory(vec![
            hashtree_core::DirEntry::from_cid("big", &fanout_dir).with_link_type(LinkType::Fanout)
        ])
        .await
        .unwrap();
    let fs = HashtreeFuse::new(store, root).unwrap();

    let big = fs.lookup_child(ROOT_INODE, "big").unwrap();
    assert_eq!(big.kind, EntryKind::Directory);
    assert!(matches!(fs.read_file(big.inode, 0, 8), Err(FsError::IsDir)));
    assert!(matches!(fs.unlink(ROOT_INODE, "big"), Err(FsError::IsDir)));
    assert!(matches!(
        fs.rmdir(ROOT_INODE, "big"),
        Err(FsError::NotEmpty)
    ));

    let names: Vec<String> = fs
        .read_dir(big.inode)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert!(names.contains(&"file-3.txt".to_string()));

    let file = fs.lookup_child(big.inode, "file-3.txt").unwrap();
    assert_eq!(file.kind, EntryKind::File);
    assert_eq!(fs.read_file(file.inode, 0, 6).unwrap(), b"file-3");
}

#[cfg(feature = "fuse")]
#[test]
fn test_fallback_fs_stats_reports_free_space() {
    let stats = fallback_fs_stats();
    assert!(stats.blocks > 0);
    assert!(stats.bfree > 0);
    assert!(stats.bavail > 0);
    assert!(stats.bsize > 0);
    assert_eq!(stats.bfree, stats.bavail);
}

#[cfg(feature = "fuse")]
#[test]
fn test_current_fs_stats_reports_free_space() {
    let stats = current_fs_stats();
    assert!(stats.blocks > 0);
    assert!(stats.bfree > 0);
    assert!(stats.bavail > 0);
    assert!(stats.bsize > 0);
}

// ============ OPTIMIZATION CORRECTNESS & EDGE-CASE TESTS ============

fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = 0x9e37_79b9u32 ^ (seed as u32);
    for chunk in out.chunks_mut(4) {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let b = x.to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&b[..n]);
    }
    out
}

#[tokio::test]
async fn test_buffered_write_matches_hashtree_put_cid_for_encrypted_and_public() {
    for encrypted in [true, false] {
        let store = Arc::new(MemoryStore::new());
        let root = if encrypted {
            empty_root(store.clone()).await
        } else {
            empty_public_root(store.clone()).await
        };
        let publisher = Arc::new(RecordingPublisher::new());
        let fs =
            HashtreeFuse::new_with_publisher(store.clone(), root, Some(publisher.clone())).unwrap();

        let tree = if encrypted {
            HashTree::new(HashTreeConfig::new(store.clone()))
        } else {
            HashTree::new(HashTreeConfig::new(store.clone()).public())
        };

        // Test sizes: 0, small, exact chunk boundary, chunk+1, multi-chunk (5 MiB).
        for (idx, size) in [
            0usize,
            137,
            DEFAULT_CHUNK_SIZE,
            DEFAULT_CHUNK_SIZE + 1,
            DEFAULT_CHUNK_SIZE * 2 + 123_456,
        ]
        .into_iter()
        .enumerate()
        {
            let payload = pattern_bytes(size, idx as u8 + 10);
            let name = format!("f-{idx}.bin");
            let attr = fs.create_file(ROOT_INODE, &name).unwrap();
            let fh = fs.open_write_handle(attr.inode, false, true).unwrap();
            publisher.updates.lock().unwrap().clear();

            for (chunk_i, slice) in payload.chunks(128 * 1024).enumerate() {
                let off = (chunk_i * 128 * 1024) as u64;
                let written = fs.write_open_handle(attr.inode, fh, off, slice).unwrap();
                assert_eq!(written as usize, slice.len());
            }

            // Read-after-write before flush must see the full staged content and live size.
            assert_eq!(fs.get_attr(attr.inode).unwrap().size, size as u64);
            assert_eq!(
                fs.lookup_child(ROOT_INODE, &name).unwrap().size,
                size as u64
            );
            if !payload.is_empty() {
                let tail_off = size.saturating_sub(64) as u64;
                assert_eq!(
                    fs.read_file(attr.inode, tail_off, 64).unwrap(),
                    &payload[tail_off as usize..]
                );
            }

            // No publishes happened during buffered writes!
            assert!(publisher.updates().is_empty());

            fs.flush_dirty_inode(attr.inode).unwrap();
            fs.release_open_handle(attr.inode, fh).unwrap();

            // Exactly 1 publish for non-empty writes, 0 for empty untouched file.
            assert_eq!(publisher.updates().len(), usize::from(!payload.is_empty()));

            // Verify CID and whole_file_hash match HashTree::put byte-for-byte!
            let (expected_cid, expected_size) = tree.put(&payload).await.unwrap();
            let entries = tree.list_directory(&fs.current_root()).await.unwrap();
            let entry = entries.iter().find(|e| e.name == name).unwrap();
            assert_eq!(entry.size, expected_size);
            assert_eq!(
                Cid {
                    hash: entry.hash,
                    key: entry.key
                },
                expected_cid
            );
            assert_eq!(
                entry
                    .meta
                    .as_ref()
                    .and_then(|m| m.get(WHOLE_FILE_HASH_META_KEY))
                    .and_then(serde_json::Value::as_str),
                Some(to_hex(&sha256(&payload)).as_str())
            );

            // Verify chunked & cross-chunk reads after flush match payload exactly.
            let mut cursor = 0usize;
            while cursor < payload.len() {
                let step = (192 * 1024).min(payload.len() - cursor);
                let got = fs
                    .read_file(attr.inode, cursor as u64, step as u32)
                    .unwrap();
                assert_eq!(got, &payload[cursor..cursor + step]);
                cursor += step;
            }
        }
    }
}

#[tokio::test]
async fn test_buffered_write_spills_chunks_above_memory_cap_and_preserves_hash() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();

    // 10 chunks = 20 MiB > MAX_BUFFERED_CHUNKS (8 chunks = 16 MiB), forcing spill!
    let payload = pattern_bytes(DEFAULT_CHUNK_SIZE * 10 + 777, 42);
    let attr = fs.create_file(ROOT_INODE, "huge.bin").unwrap();
    let fh = fs.open_write_handle(attr.inode, false, true).unwrap();

    for (i, slice) in payload.chunks(256 * 1024).enumerate() {
        fs.write_open_handle(attr.inode, fh, (i * 256 * 1024) as u64, slice)
            .unwrap();
    }

    // Spot-check a spilled early chunk and the buffered tail before flush.
    assert_eq!(
        fs.read_file(attr.inode, 1024, 4096).unwrap(),
        &payload[1024..5120]
    );
    assert_eq!(
        fs.read_file(attr.inode, (payload.len() - 777) as u64, 777)
            .unwrap(),
        &payload[payload.len() - 777..]
    );

    fs.flush_dirty_inode(attr.inode).unwrap();
    fs.release_open_handle(attr.inode, fh).unwrap();

    let tree = HashTree::new(HashTreeConfig::new(store));
    let entries = tree.list_directory(&fs.current_root()).await.unwrap();
    let entry = entries.iter().find(|e| e.name == "huge.bin").unwrap();
    assert_eq!(entry.size, payload.len() as u64);
    assert_eq!(
        entry
            .meta
            .as_ref()
            .and_then(|m| m.get(WHOLE_FILE_HASH_META_KEY))
            .and_then(serde_json::Value::as_str),
        Some(to_hex(&sha256(&payload)).as_str())
    );
    let full = tree
        .get(
            &Cid {
                hash: entry.hash,
                key: entry.key,
            },
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(full, payload);
}

#[tokio::test]
async fn test_replace_root_if_current_respects_unflushed_staged_writes() {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let (blob, size) = tree.put(b"initial").await.unwrap();
    let root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid("doc.txt", &blob)
            .with_size(size)
            .with_link_type(LinkType::Blob)])
        .await
        .unwrap();
    let fs = HashtreeFuse::new(store.clone(), root.clone()).unwrap();

    let doc = fs.lookup_child(ROOT_INODE, "doc.txt").unwrap();
    let fh = fs.open_write_handle(doc.inode, false, false).unwrap();
    fs.write_open_handle(doc.inode, fh, 0, b"edited-locally")
        .unwrap();

    // Remote root arrives while local write is still buffered (before flush).
    let (remote_blob, remote_size) = tree.put(b"remote").await.unwrap();
    let remote_root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid(
            "doc.txt",
            &remote_blob,
        )
        .with_size(remote_size)
        .with_link_type(LinkType::Blob)])
        .await
        .unwrap();

    let replaced = fs
        .replace_root_if_current(&root, remote_root.clone())
        .unwrap();
    assert!(!replaced, "must not clobber uncommitted staged writes");
    assert_eq!(fs.read_file(doc.inode, 0, 32).unwrap(), b"edited-locally");

    fs.flush_dirty_inode(doc.inode).unwrap();
    fs.release_open_handle(doc.inode, fh).unwrap();
    assert_eq!(fs.read_file(doc.inode, 0, 32).unwrap(), b"edited-locally");
}

#[tokio::test]
async fn test_patch_sparse_write_and_truncate_multi_chunk() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();

    let mut expected = pattern_bytes(DEFAULT_CHUNK_SIZE * 2 + 5000, 77);
    let file = fs.create_file(ROOT_INODE, "patch.bin").unwrap();
    fs.write_file(file.inode, 0, &expected).unwrap();

    // Patch across chunk 0 -> chunk 1 boundary!
    let patch_off = DEFAULT_CHUNK_SIZE - 100;
    let patch_data = vec![0x5Au8; 300];
    fs.write_file(file.inode, patch_off as u64, &patch_data)
        .unwrap();
    expected[patch_off..patch_off + 300].copy_from_slice(&patch_data);

    let read_slice = fs
        .read_file(file.inode, (patch_off - 50) as u64, 400)
        .unwrap();
    assert_eq!(read_slice, &expected[patch_off - 50..patch_off + 350]);

    // Shrink across chunk boundary to exactly 1 chunk + 123 bytes.
    let shrunk = DEFAULT_CHUNK_SIZE + 123;
    fs.truncate_file(file.inode, shrunk as u64).unwrap();
    expected.truncate(shrunk);
    assert_eq!(fs.get_attr(file.inode).unwrap().size, shrunk as u64);
    assert_eq!(
        fs.read_file(file.inode, DEFAULT_CHUNK_SIZE as u64, 200)
            .unwrap(),
        &expected[DEFAULT_CHUNK_SIZE..]
    );

    // Extend with sparse write leaving a zero hole across a chunk boundary.
    let hole_target = DEFAULT_CHUNK_SIZE * 2 + 40;
    fs.write_file(file.inode, hole_target as u64, b"tail")
        .unwrap();
    expected.resize(hole_target, 0);
    expected.extend_from_slice(b"tail");
    assert_eq!(fs.get_attr(file.inode).unwrap().size, expected.len() as u64);
    assert_eq!(
        fs.read_file(file.inode, (hole_target - 16) as u64, 32)
            .unwrap(),
        &expected[hole_target - 16..]
    );

    // Truncate to zero.
    fs.truncate_file(file.inode, 0).unwrap();
    assert_eq!(fs.get_attr(file.inode).unwrap().size, 0);
    assert!(fs.read_file(file.inode, 0, 16).unwrap().is_empty());
}

#[tokio::test]
async fn test_rename_flushes_dirty_file_overwrites_target_and_blocks_cycles() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store, root).unwrap();

    let dir_a = fs.mkdir(ROOT_INODE, "a").unwrap();
    let dir_b = fs.mkdir(dir_a.inode, "b").unwrap();

    // Moving a directory into its own descendant must fail with InvalidName.
    assert!(matches!(
        fs.rename(ROOT_INODE, "a", dir_b.inode, "a"),
        Err(FsError::InvalidName)
    ));

    // Create target and dirty source; rename must flush source and replace target cleanly.
    let target = fs.create_file(dir_a.inode, "dst.txt").unwrap();
    fs.write_file(target.inode, 0, b"old-dst").unwrap();

    let src = fs.create_file(dir_a.inode, "src.txt").unwrap();
    let fh = fs.open_write_handle(src.inode, false, true).unwrap();
    fs.write_open_handle(src.inode, fh, 0, b"fresh-src")
        .unwrap();

    fs.rename(dir_a.inode, "src.txt", dir_a.inode, "dst.txt")
        .unwrap();
    fs.release_open_handle(src.inode, fh).unwrap();

    let dst = fs.lookup_child(dir_a.inode, "dst.txt").unwrap();
    assert_eq!(fs.read_file(dst.inode, 0, 16).unwrap(), b"fresh-src");
    assert!(matches!(
        fs.lookup_child(dir_a.inode, "src.txt"),
        Err(FsError::NotFound)
    ));

    // Cross-directory rename.
    fs.rename(dir_a.inode, "dst.txt", dir_b.inode, "moved.txt")
        .unwrap();
    let moved = fs.lookup_child(dir_b.inode, "moved.txt").unwrap();
    assert_eq!(fs.read_file(moved.inode, 0, 16).unwrap(), b"fresh-src");
    assert!(matches!(
        fs.lookup_child(dir_a.inode, "dst.txt"),
        Err(FsError::NotFound)
    ));
}

#[tokio::test]
async fn test_negative_lookup_does_not_burn_inodes() {
    let store = Arc::new(MemoryStore::new());
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store, root).unwrap();

    let first = fs.create_file(ROOT_INODE, "a.txt").unwrap();
    for i in 0..100 {
        assert!(matches!(
            fs.lookup_child(ROOT_INODE, &format!("missing-{i}.txt")),
            Err(FsError::NotFound)
        ));
    }
    let second = fs.create_file(ROOT_INODE, "b.txt").unwrap();
    assert_eq!(second.inode, first.inode + 1);
}

#[tokio::test]
async fn test_opendir_snapshot_refreshes_on_rewind_after_replace_root() {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));
    let root = empty_root(store.clone()).await;
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();

    let f1 = fs.create_file(ROOT_INODE, "one.txt").unwrap();
    fs.write_file(f1.inode, 0, b"1").unwrap();

    let dh = fs.open_dir_handle(ROOT_INODE).unwrap();
    let snap1 = fs.read_dir_handle_snapshot(ROOT_INODE, dh, true).unwrap();
    assert!(snap1.entries.iter().any(|(_, _, n)| n == "one.txt"));

    let (b2, s2) = tree.put(b"2").await.unwrap();
    let new_root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid("two.txt", &b2)
            .with_size(s2)
            .with_link_type(LinkType::Blob)])
        .await
        .unwrap();
    fs.replace_root(new_root).unwrap();

    // Non-rewind pagination preserves consistent snapshot; rewind (offset 0) refreshes!
    let snap_mid = fs.read_dir_handle_snapshot(ROOT_INODE, dh, false).unwrap();
    assert!(snap_mid.entries.iter().any(|(_, _, n)| n == "one.txt"));

    let snap_rewind = fs.read_dir_handle_snapshot(ROOT_INODE, dh, true).unwrap();
    assert!(snap_rewind.entries.iter().any(|(_, _, n)| n == "two.txt"));
    assert!(!snap_rewind.entries.iter().any(|(_, _, n)| n == "one.txt"));

    fs.release_dir_handle(dh);
}

#[tokio::test]
async fn test_read_encrypted_non_standard_small_chunk_file() {
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(
        HashTreeConfig::new(store.clone())
            .with_chunk_size(7)
            .with_max_links(3),
    );
    let data = b"multi-level-encrypted-tree-payload-0123456789".to_vec();
    let (cid, size) = tree.put(&data).await.unwrap();
    let root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid("nested.bin", &cid)
            .with_size(size)
            .with_link_type(LinkType::File)])
        .await
        .unwrap();

    let fs = HashtreeFuse::new(store, root).unwrap();
    let attr = fs.lookup_child(ROOT_INODE, "nested.bin").unwrap();
    assert_eq!(attr.size, data.len() as u64);

    // Read every possible 5-byte window across multi-level chunks.
    for start in 0..data.len() {
        let end = (start + 5).min(data.len());
        let got = fs.read_file(attr.inode, start as u64, 5).unwrap();
        assert_eq!(got, &data[start..end]);
    }

    // Also verify modifying a non-standard-chunk-size file works cleanly.
    fs.write_file(attr.inode, 6, b"LEVEL").unwrap();
    let mut expected = data;
    expected[6..11].copy_from_slice(b"LEVEL");
    assert_eq!(
        fs.read_file(attr.inode, 0, expected.len() as u32).unwrap(),
        expected
    );
}

struct CountingStore {
    inner: MemoryStore,
    gets: AtomicU64,
    get_bytes: AtomicU64,
    puts: AtomicU64,
    put_bytes: AtomicU64,
    put_tx: AtomicU64,
}

impl CountingStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            gets: AtomicU64::new(0),
            get_bytes: AtomicU64::new(0),
            puts: AtomicU64::new(0),
            put_bytes: AtomicU64::new(0),
            put_tx: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.gets.store(0, Ordering::Relaxed);
        self.get_bytes.store(0, Ordering::Relaxed);
        self.puts.store(0, Ordering::Relaxed);
        self.put_bytes.store(0, Ordering::Relaxed);
        self.put_tx.store(0, Ordering::Relaxed);
    }
}

impl Store for CountingStore {
    fn put<'life0, 'async_trait>(
        &'life0 self,
        hash: hashtree_core::Hash,
        data: Vec<u8>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<bool, hashtree_core::StoreError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.put_tx.fetch_add(1, Ordering::Relaxed);
        self.puts.fetch_add(1, Ordering::Relaxed);
        self.put_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.inner.put(hash, data)
    }

    fn put_many<'life0, 'async_trait>(
        &'life0 self,
        items: Vec<(hashtree_core::Hash, Vec<u8>)>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<usize, hashtree_core::StoreError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.put_tx.fetch_add(1, Ordering::Relaxed);
        self.puts.fetch_add(items.len() as u64, Ordering::Relaxed);
        let bytes: u64 = items.iter().map(|(_, d)| d.len() as u64).sum();
        self.put_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.inner.put_many(items)
    }

    fn get<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hash: &'life1 hashtree_core::Hash,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Option<Vec<u8>>, hashtree_core::StoreError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let fut = self.inner.get(hash);
        Box::pin(async move {
            let res = fut.await?;
            self.gets.fetch_add(1, Ordering::Relaxed);
            if let Some(ref data) = res {
                self.get_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            Ok(res)
        })
    }

    fn has<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hash: &'life1 hashtree_core::Hash,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<bool, hashtree_core::StoreError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.has(hash)
    }

    fn delete<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hash: &'life1 hashtree_core::Hash,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<bool, hashtree_core::StoreError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.delete(hash)
    }
}

#[tokio::test]
async fn test_perf_regression_store_io_bounds() {
    let store = Arc::new(CountingStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()));

    // 1. Encrypted 6 MiB sequential read in 128 KiB reads:
    //    must only fetch root tree node + 3 leaf chunks (4 gets, ~6 MiB), NOT 48x full file!
    let payload = pattern_bytes(DEFAULT_CHUNK_SIZE * 3, 99);
    let (file_cid, size) = tree.put(&payload).await.unwrap();
    let root = tree
        .put_directory(vec![hashtree_core::DirEntry::from_cid(
            "big.bin", &file_cid,
        )
        .with_size(size)
        .with_link_type(LinkType::File)])
        .await
        .unwrap();
    let fs = HashtreeFuse::new(store.clone(), root).unwrap();
    let big = fs.lookup_child(ROOT_INODE, "big.bin").unwrap();

    store.reset();
    let mut offset = 0u64;
    while offset < big.size {
        let chunk = fs.read_file(big.inode, offset, 128 * 1024).unwrap();
        assert!(!chunk.is_empty());
        offset += chunk.len() as u64;
    }
    assert_eq!(store.gets.load(Ordering::Relaxed), 4);
    assert!(store.get_bytes.load(Ordering::Relaxed) < (payload.len() as u64) + 64 * 1024);

    // 2. Buffered 6 MiB FUSE write in 48 x 128 KiB writes + 1 flush:
    //    must batch all chunks + file tree + root dir into ONE put_many transaction (~6 MiB)!
    let created = fs.create_file(ROOT_INODE, "staged.bin").unwrap();
    let fh = fs.open_write_handle(created.inode, false, true).unwrap();
    store.reset();
    for (i, slice) in payload.chunks(128 * 1024).enumerate() {
        fs.write_open_handle(created.inode, fh, (i * 128 * 1024) as u64, slice)
            .unwrap();
    }
    assert_eq!(store.puts.load(Ordering::Relaxed), 0);
    fs.flush_dirty_inode(created.inode).unwrap();
    fs.release_open_handle(created.inode, fh).unwrap();
    assert_eq!(store.put_tx.load(Ordering::Relaxed), 1);
    assert_eq!(store.puts.load(Ordering::Relaxed), 5); // 3 chunks + 1 file tree + 1 root dir
    assert!(store.put_bytes.load(Ordering::Relaxed) < (payload.len() as u64) + 64 * 1024);

    // 3. Truncate-to-zero must perform 0 store reads.
    store.reset();
    fs.truncate_file(big.inode, 0).unwrap();
    assert_eq!(store.gets.load(Ordering::Relaxed), 0);

    // 4. Merkle replace_root across 10 directories with 1 changed file must prune 9 subtrees.
    let mut top = Vec::new();
    for d in 0..10 {
        let mut entries = Vec::new();
        for f in 0..10 {
            let (cid, sz) = tree.put(format!("d{d}-f{f}").as_bytes()).await.unwrap();
            entries.push(
                hashtree_core::DirEntry::from_cid(format!("f-{f}.txt"), &cid)
                    .with_size(sz)
                    .with_link_type(LinkType::Blob),
            );
        }
        let sub = tree.put_directory(entries).await.unwrap();
        top.push(
            hashtree_core::DirEntry::from_cid(format!("d-{d}"), &sub).with_link_type(LinkType::Dir),
        );
    }
    let multi_root = tree.put_directory(top).await.unwrap();
    let fs2 = HashtreeFuse::new(store.clone(), multi_root.clone()).unwrap();
    for d in fs2.read_dir(ROOT_INODE).unwrap() {
        let _ = fs2.read_dir(d.inode).unwrap();
    }
    let (new_blob, new_sz) = tree.put(b"changed").await.unwrap();
    let updated_root = tree
        .set_entry(
            &multi_root,
            &["d-3"],
            "f-4.txt",
            &new_blob,
            new_sz,
            LinkType::Blob,
        )
        .await
        .unwrap();

    store.reset();
    fs2.replace_root(updated_root).unwrap();
    // Only needs to validate new root + load new root + load new d-3 (<= 3 gets, NOT 100+!).
    assert!(store.gets.load(Ordering::Relaxed) <= 3);

    // 5. Same-directory rename at depth 2 must batch all ancestor dirs into 1 put_many tx and 0 gets!
    let d3 = fs2.lookup_child(ROOT_INODE, "d-3").unwrap();
    store.reset();
    fs2.rename(d3.inode, "f-4.txt", d3.inode, "f-4-renamed.txt")
        .unwrap();
    assert_eq!(store.gets.load(Ordering::Relaxed), 0);
    assert_eq!(store.put_tx.load(Ordering::Relaxed), 1);
    assert_eq!(store.puts.load(Ordering::Relaxed), 2); // d-3 + root
}
