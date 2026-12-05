use super::*;
use std::sync::{Arc, Barrier};

#[test]
fn independent_stores_concurrently_put_the_same_blob_without_losing_writes() {
    const WRITERS: usize = 8;
    const ROUNDS: usize = 16;
    let directory = tempfile::tempdir().unwrap();
    let blobs: Vec<_> = (0..ROUNDS)
        .map(|round| {
            let bytes = vec![round as u8; 256 * 1024];
            (hashtree_core::sha256(&bytes), bytes)
        })
        .collect();
    let barrier = Arc::new(Barrier::new(WRITERS));
    let errors = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WRITERS)
            .map(|_| {
                let store = FsBlobStore::new(directory.path()).unwrap();
                let barrier = barrier.clone();
                let blobs = &blobs;
                scope.spawn(move || {
                    let mut errors = Vec::new();
                    for (round, (hash, bytes)) in blobs.iter().enumerate() {
                        barrier.wait();
                        if let Err(error) = store.put_sync(*hash, bytes) {
                            errors.push(format!("round {round}: {error}"));
                        }
                        barrier.wait();
                    }
                    errors
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("concurrent writer"))
            .collect::<Vec<_>>()
    });
    assert!(
        errors.is_empty(),
        "concurrent writes failed {} times: {:?}",
        errors.len(),
        &errors[..errors.len().min(3)]
    );
    let reopened = FsBlobStore::new(directory.path()).unwrap();
    for (hash, expected) in &blobs {
        assert_eq!(reopened.get_sync(hash).unwrap().as_ref(), Some(expected));
        let parent = reopened.blob_path(hash).parent().unwrap().to_path_buf();
        assert!(
            fs::read_dir(parent).unwrap().all(|entry| {
                entry
                    .unwrap()
                    .path()
                    .extension()
                    .and_then(|part| part.to_str())
                    != Some("tmp")
            }),
            "successful concurrent writes must leave no temporary files"
        );
    }
}

#[test]
fn failed_atomic_blob_write_removes_only_its_own_temporary_file() {
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("completed");
    fs::create_dir(&destination).unwrap();
    let completed = destination.join("existing-blob");
    fs::write(&completed, b"preserved completed data").unwrap();
    let other_writer = directory.path().join("other-writer.tmp");
    fs::write(&other_writer, b"another writer owns this").unwrap();

    assert!(write_blob_atomically(&destination, b"new data").is_err());
    assert_eq!(fs::read(completed).unwrap(), b"preserved completed data");
    assert_eq!(fs::read(other_writer).unwrap(), b"another writer owns this");
    assert_eq!(
        fs::read_dir(directory.path()).unwrap().count(),
        2,
        "the failed writer must remove its own temporary file"
    );
}

#[test]
fn concurrent_pin_unpin_and_batch_ops_preserve_consistent_state() {
    const THREADS: usize = 6;
    const PER_THREAD: usize = 24;
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(FsBlobStore::new(directory.path()).unwrap());

    let blobs: Vec<Vec<(Hash, Vec<u8>)>> = (0..THREADS)
        .map(|t| {
            (0..PER_THREAD)
                .map(|i| {
                    let data = format!("thread-{t}-item-{i:04}-payload").into_bytes();
                    (hashtree_core::sha256(&data), data)
                })
                .collect()
        })
        .collect();

    std::thread::scope(|scope| {
        for thread_blobs in &blobs {
            let store = store.clone();
            scope.spawn(move || {
                assert_eq!(store.put_many_sync(thread_blobs).unwrap(), PER_THREAD);
                let hashes: Vec<Hash> = thread_blobs.iter().map(|(h, _)| *h).collect();
                let present = store.has_many_sync(&hashes).unwrap();
                assert!(present.iter().all(|&ok| ok));
                for (hash, _) in &thread_blobs[..4] {
                    store.pins.pin(hash).unwrap();
                    store.pins.pin(hash).unwrap();
                    store.pins.unpin(hash).unwrap();
                }
                let loaded = store.get_many_sync(&hashes).unwrap();
                for ((_, expected), actual) in thread_blobs.iter().zip(loaded) {
                    assert_eq!(actual.as_ref(), Some(expected));
                }
            });
        }
    });

    let reopened = FsBlobStore::new(directory.path()).unwrap();
    assert_eq!(reopened.list().unwrap().len(), THREADS * PER_THREAD);
    for thread_blobs in &blobs {
        for (idx, (hash, _)) in thread_blobs.iter().enumerate() {
            let expected_pins = if idx < 4 { 1 } else { 0 };
            assert_eq!(reopened.pin_count(hash), expected_pins);
        }
    }
}
