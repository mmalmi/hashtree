//! Coordinate Blossom owner changes across handles and processes using the same store.
//! A publisher holds a shared lock from the body write through the owner-index commit.
//! An explicit release takes the exclusive lock before checking for the last owner.

use super::HashtreeStore;
use std::fs::File;
use std::io;

pub(super) enum Access {
    Publish,
    Release,
}

const LOCK_FILE: &str = ".blossom-claims.lock";

impl HashtreeStore {
    pub(super) fn lock_blossom_claims(&self, access: Access) -> io::Result<File> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.base_path.join(LOCK_FILE))?;
        #[cfg(not(target_os = "android"))]
        match access {
            Access::Publish => file.lock_shared()?,
            Access::Release => file.lock()?,
        }
        // Older supported Android toolchains return Unsupported from std's file locks.
        #[cfg(target_os = "android")]
        {
            use std::os::fd::AsRawFd;
            let mode = match access {
                Access::Publish => libc::LOCK_SH,
                Access::Release => libc::LOCK_EX,
            };
            loop {
                // SAFETY: file owns the descriptor for the whole call.
                if unsafe { libc::flock(file.as_raw_fd(), mode) } == 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_config::StorageBackend;
    use hashtree_core::sha256;
    use std::sync::mpsc;

    #[test]
    fn last_owner_delete_during_another_upload_preserves_backup() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let open = || {
            HashtreeStore::with_options_and_backend(
                dir.path(),
                None,
                1024 * 1024,
                true,
                &StorageBackend::Fs,
            )
        };
        let writer = open()?;
        let remover = open()?;
        let alice = [1; 32];
        let bob = [2; 32];
        for batch in [false, true] {
            let data = vec![u8::from(batch); 4096];
            let hash = sha256(&data);
            writer.put_owned_blob(&data, &alice)?;
            let (body_ready, releasing) = mpsc::sync_channel(0);
            std::thread::scope(|scope| -> anyhow::Result<()> {
                let remover = &remover;
                let deleting = scope.spawn(move || {
                    releasing
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                    remover.delete_blossom_blob(&hash, &alice)
                });
                let after_body = || {
                    // A distinct file handle cannot release the last claim in this gap.
                    #[cfg(not(target_os = "android"))]
                    {
                        let probe = File::options()
                            .read(true)
                            .write(true)
                            .open(dir.path().join(LOCK_FILE))
                            .unwrap();
                        assert!(matches!(
                            probe.try_lock(),
                            Err(std::fs::TryLockError::WouldBlock)
                        ));
                    }
                    body_ready.send(()).unwrap();
                };
                if batch {
                    writer.put_owned_blobs_report_after_bodies(
                        &[(hash, data.clone())],
                        &bob,
                        after_body,
                    )?;
                } else {
                    writer.put_owned_blob_with_inserted_after_body(&data, &bob, after_body)?;
                }
                assert!(!deleting.join().unwrap()?);
                Ok(())
            })?;
            assert!(!writer.is_blob_owner(&hash, &alice)?);
            assert!(writer.is_blob_owner(&hash, &bob)?);
            assert_eq!(writer.get_blob(&hash)?, Some(data));
        }
        Ok(())
    }
}
