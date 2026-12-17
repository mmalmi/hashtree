use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::storage::HashtreeStore;

pub const BACKGROUND_EVICTION_INTERVAL: Duration = Duration::from_secs(300);

pub fn spawn_background_eviction_task(
    store: Arc<HashtreeStore>,
    interval: Duration,
    context: &'static str,
) -> JoinHandle<()> {
    spawn_background_eviction_task_with_buckets(store, None, interval, context)
}

pub fn spawn_background_eviction_task_with_buckets(
    store: Arc<HashtreeStore>,
    buckets: Option<Arc<hashtree_buckets::BucketManager>>,
    interval: Duration,
    context: &'static str,
) -> JoinHandle<()> {
    spawn_background_eviction_task_with_buckets_until(
        store,
        buckets,
        interval,
        context,
        Arc::new(Notify::new()),
    )
}

pub fn spawn_background_eviction_task_with_buckets_until(
    store: Arc<HashtreeStore>,
    buckets: Option<Arc<hashtree_buckets::BucketManager>>,
    interval: Duration,
    context: &'static str,
    shutdown: Arc<Notify>,
) -> JoinHandle<()> {
    spawn_background_eviction_task_full(store, buckets, None, interval, context, shutdown)
}

pub fn spawn_background_eviction_task_full(
    store: Arc<HashtreeStore>,
    buckets: Option<Arc<hashtree_buckets::BucketManager>>,
    social_plaintext_bucket: Option<Arc<crate::social_plaintext_bucket::SocialPlaintextBucket>>,
    interval: Duration,
    context: &'static str,
    shutdown: Arc<Notify>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        loop {
            tokio::select! {
                _ = shutdown.notified() => break,
                _ = ticker.tick() => {}
            }
            if let Some(buckets) = buckets.as_deref() {
                match crate::storage_buckets::run_bucket_expiry_sweep_preserving(
                    buckets,
                    store.as_ref(),
                    None,
                    social_plaintext_bucket.as_deref(),
                ) {
                    Ok(report) if !report.expired_grant_ids.is_empty() => {
                        tracing::info!(
                            "{} bucket expiry sweep purged {} grant(s), released {} owner claim(s)",
                            context,
                            report.expired_grant_ids.len(),
                            report.released_owner_hashes.len()
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!("{} bucket expiry sweep error: {}", context, err);
                    }
                }
            }
            run_background_eviction_pass(store.as_ref(), context);
        }
    })
}

fn run_background_eviction_pass(store: &HashtreeStore, context: &str) {
    match store.evict_if_needed() {
        Ok(freed) => {
            if freed > 0 {
                tracing::info!("{} background eviction freed {} bytes", context, freed);
            }
        }
        Err(err) => {
            tracing::warn!("{} background eviction error: {}", context, err);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use hashtree_config::StorageBackend;
    use hashtree_core::from_hex;
    use tempfile::TempDir;

    use super::spawn_background_eviction_task;
    use crate::storage::{HashtreeStore, PRIORITY_OTHER};

    #[tokio::test]
    async fn background_eviction_task_evicts_over_limit_tree() {
        let temp_dir = TempDir::new().expect("temp dir");
        let store = Arc::new(
            HashtreeStore::with_options_and_backend(
                temp_dir.path(),
                None,
                512,
                true,
                &StorageBackend::Fs,
            )
            .expect("create store"),
        );

        let hash_hex = store.put_blob(&vec![7u8; 1024]).expect("put blob");
        let hash = from_hex(&hash_hex).expect("decode hash");

        store
            .index_tree(&hash, "owner", Some("tree"), PRIORITY_OTHER, None)
            .expect("index tree");
        assert!(store.get_tree_meta(&hash).expect("read meta").is_some());

        let handle =
            spawn_background_eviction_task(Arc::clone(&store), Duration::from_millis(10), "test");

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if store.get_tree_meta(&hash).expect("read meta").is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("background eviction timed out");

        handle.abort();
    }
}
