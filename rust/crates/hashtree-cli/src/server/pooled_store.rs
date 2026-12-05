//! Read-through store for HTTP tree requests. Local and upstream reads use
//! the same bounded storage pool and verified blob path as raw HTTP reads.

use super::auth::AppState;
use super::handlers::{
    fetch_blob_for_tree, get_blob_range_without_blocking_runtime,
    get_blob_size_without_blocking_runtime, get_blob_without_blocking_runtime,
    get_blobs_many_without_blocking_runtime,
};
use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{self, StreamExt};
use hashtree_core::{store::slice_blob_range, Hash, Store, StoreError};
use std::collections::HashMap;

#[derive(Clone)]
pub(super) struct PooledReadStore {
    state: AppState,
}

impl PooledReadStore {
    pub(super) fn new(state: AppState) -> Self {
        Self { state }
    }

    async fn read_upstream(&self, hash: &Hash) -> Result<Option<Bytes>, StoreError> {
        fetch_blob_for_tree(&self.state, hash)
            .await
            .map_err(StoreError::Other)
    }
}

#[async_trait]
impl Store for PooledReadStore {
    async fn put(&self, hash: Hash, data: Vec<u8>) -> Result<bool, StoreError> {
        self.state.store.store_arc().put(hash, data).await
    }

    async fn put_many(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.state.store.store_arc().put_many(items).await
    }

    async fn put_many_optimistic(&self, items: Vec<(Hash, Vec<u8>)>) -> Result<usize, StoreError> {
        self.state
            .store
            .store_arc()
            .put_many_optimistic(items)
            .await
    }

    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(data) = get_blob_without_blocking_runtime(&self.state, *hash)
            .await
            .map_err(StoreError::Other)?
        {
            return Ok(Some(data.to_vec()));
        }
        Ok(self.read_upstream(hash).await?.map(|data| data.to_vec()))
    }

    fn supports_batch_get(&self) -> bool {
        true
    }

    async fn get_many(&self, hashes: &[Hash]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let local = get_blobs_many_without_blocking_runtime(&self.state, hashes)
            .await
            .map_err(StoreError::Other)?;
        let mut results: Vec<Option<Vec<u8>>> = Vec::with_capacity(hashes.len());
        let mut missing_by_hash: HashMap<Hash, Vec<usize>> = HashMap::new();
        for (idx, (hash, item)) in hashes.iter().zip(local).enumerate() {
            if let Some(bytes) = item {
                results.push(Some(bytes.to_vec()));
            } else {
                results.push(None);
                missing_by_hash.entry(*hash).or_default().push(idx);
            }
        }
        if missing_by_hash.is_empty() {
            return Ok(results);
        }

        let unique_missing: Vec<Hash> = missing_by_hash.keys().copied().collect();
        let mut fetched = stream::iter(
            unique_missing
                .into_iter()
                .map(|hash| async move { (hash, self.read_upstream(&hash).await) }),
        )
        .buffer_unordered(16);

        while let Some((hash, outcome)) = fetched.next().await {
            if let Some(bytes) = outcome? {
                if let Some(indices) = missing_by_hash.get(&hash) {
                    for &idx in indices {
                        results[idx] = Some(bytes.to_vec());
                    }
                }
            }
        }

        Ok(results)
    }

    async fn get_range(
        &self,
        hash: &Hash,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(data) =
            get_blob_range_without_blocking_runtime(&self.state, *hash, start, end_inclusive)
                .await
                .map_err(StoreError::Other)?
        {
            return Ok(Some(data));
        }
        self.read_upstream(hash)
            .await?
            .map(|data| slice_blob_range(&data, start, end_inclusive))
            .transpose()
    }

    async fn blob_size(&self, hash: &Hash) -> Result<Option<u64>, StoreError> {
        if let Some(size) = get_blob_size_without_blocking_runtime(&self.state, *hash)
            .await
            .map_err(StoreError::Other)?
        {
            return Ok(Some(size));
        }
        Ok(self
            .read_upstream(hash)
            .await?
            .map(|data| data.len() as u64))
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        Ok(self.blob_size(hash).await?.is_some())
    }

    async fn has_committed_many(&self, hashes: &[Hash]) -> Result<Vec<bool>, StoreError> {
        let router = self.state.store.store_arc();
        let hashes = hashes.to_vec();
        tokio::task::spawn_blocking(move || router.has_committed_many_sync(&hashes))
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?
    }

    async fn delete(&self, hash: &Hash) -> Result<bool, StoreError> {
        self.state.store.store_arc().delete(hash).await
    }

    async fn delete_many(&self, hashes: Vec<Hash>) -> Result<usize, StoreError> {
        self.state.store.store_arc().delete_many(hashes).await
    }
}
