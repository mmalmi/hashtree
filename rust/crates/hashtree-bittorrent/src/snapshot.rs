use crate::{
    config::{validate_component, validate_path, MAX_FILES},
    Error, Result, MAX_READ_BYTES,
};
use async_trait::async_trait;
use hashtree_core::{
    decrypt_object, sha256, to_hex, try_decode_tree_node, Cid, Hash, HashTree, HashTreeConfig,
    LinkType, Store, StoreError, TreeNode,
};
use serde::Serialize;
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};
use tokio::sync::Mutex;

/// Public file information contains neither CIDs nor decryption capabilities.
#[derive(Clone, Debug, Serialize)]
pub struct File {
    pub index: usize,
    pub path: String,
    pub size: u64,
}

#[async_trait]
// async-trait adds must_use to a method returning an already must-use Future.
#[allow(clippy::double_must_use)]
pub(crate) trait Source: Send + Sync {
    async fn read(&self, file: usize, offset: u64, len: usize) -> Result<Vec<u8>>;
}

#[derive(Clone)]
pub struct Snapshot {
    pub(crate) source: Arc<dyn Source>,
    files: Arc<Vec<File>>,
}

struct TreeSource<S: Store> {
    tree: HashTree<VerifiedStore<S>>,
    files: Vec<(Cid, u64)>,
    windows: Mutex<VecDeque<ReadWindow>>,
}

// Peer requests are normally 16 KiB. Reuse a few immutable 2 MiB windows
// instead of reading, hashing and decrypting the same hashtree chunk 128 times.
const WINDOW_BYTES: u64 = 2 * 1024 * 1024;
const MAX_WINDOWS: usize = 8;
const SNAPSHOT_BATCH_SIZE: usize = 64;

struct ReadWindow {
    file: usize,
    start: u64,
    bytes: Arc<Vec<u8>>,
}

#[async_trait]
impl<S: Store + 'static> Source for TreeSource<S> {
    async fn read(&self, file: usize, offset: u64, len: usize) -> Result<Vec<u8>> {
        let (cid, size) = self
            .files
            .get(file)
            .ok_or_else(|| Error::Invalid("unknown file".into()))?;
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| Error::Invalid("range overflow".into()))?;
        if end > *size || len > MAX_READ_BYTES {
            return Err(Error::Invalid("range exceeds file or read limit".into()));
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut position = offset;
        let mut result = Vec::with_capacity(len);
        while position < end {
            let start = position / WINDOW_BYTES * WINDOW_BYTES;
            let window_end = start.saturating_add(WINDOW_BYTES).min(*size);

            // Check window cache without holding the mutex across store/decrypt I/O.
            let cached = {
                let mut windows = self.windows.lock().await;
                if let Some(index) = windows
                    .iter()
                    .position(|w| w.file == file && w.start == start)
                {
                    let entry = windows.remove(index).expect("existing window");
                    let bytes = Arc::clone(&entry.bytes);
                    windows.push_front(entry);
                    Some(bytes)
                } else {
                    None
                }
            };

            let window_bytes = match cached {
                Some(bytes) => bytes,
                None => {
                    let bytes = self
                        .tree
                        .read_file_range_cid(cid, start, Some(window_end))
                        .await?
                        .ok_or(Error::Content)?;
                    if bytes.len() as u64 != window_end - start {
                        return Err(Error::Content);
                    }
                    let arc = Arc::new(bytes);
                    let mut windows = self.windows.lock().await;
                    if let Some(index) = windows
                        .iter()
                        .position(|w| w.file == file && w.start == start)
                    {
                        let entry = windows.remove(index).expect("existing window");
                        let existing = Arc::clone(&entry.bytes);
                        windows.push_front(entry);
                        existing
                    } else {
                        windows.push_front(ReadWindow {
                            file,
                            start,
                            bytes: Arc::clone(&arc),
                        });
                        windows.truncate(MAX_WINDOWS);
                        arc
                    }
                }
            };

            let take_until = end.min(window_end);
            result.extend_from_slice(
                &window_bytes[(position - start) as usize..(take_until - start) as usize],
            );
            position = take_until;
        }
        Ok(result)
    }
}

impl Snapshot {
    /// Resolve an immutable snapshot. Encrypted parents, children and file chunks
    /// all require permission; a public directory cannot bypass this check.
    pub async fn new<S: Store + 'static>(
        store: Arc<S>,
        root: Cid,
        name: &str,
        allow_plaintext: bool,
    ) -> Result<Self> {
        validate_component(name)?;
        let verified = Arc::new(VerifiedStore(store));
        let tree = HashTree::new(HashTreeConfig::new(verified.clone()));
        let mut pending: Vec<(Cid, String, usize, Option<LinkType>)> =
            vec![(root, name.to_owned(), 0usize, None)];
        let mut files = Vec::new();
        let mut batch = Vec::with_capacity(SNAPSHOT_BATCH_SIZE);
        let mut batch_hashes = Vec::with_capacity(SNAPSHOT_BATCH_SIZE);

        while !pending.is_empty() {
            batch.clear();
            batch_hashes.clear();
            while batch.len() < SNAPSHOT_BATCH_SIZE {
                let Some(item) = pending.pop() else {
                    break;
                };
                if item.2 > 128 || files.len() + pending.len() + batch.len() >= MAX_FILES {
                    return Err(Error::Invalid("snapshot exceeds file/depth limit".into()));
                }
                if item.0.key.is_some() && !allow_plaintext {
                    return Err(Error::PlaintextPermission);
                }
                validate_path(&item.1)?;
                batch_hashes.push(item.0.hash);
                batch.push(item);
            }

            let raw_blobs = verified.get_many(&batch_hashes).await?;
            for ((cid, path, depth, hint_link_type), raw_opt) in batch.drain(..).zip(raw_blobs) {
                let raw = raw_opt.ok_or(Error::Content)?;
                let plaintext = match cid.key {
                    Some(key) => decrypt_object(&raw, &key).map_err(|_| Error::Content)?,
                    None => raw,
                };

                match try_decode_tree_node(&plaintext) {
                    Some(node) if node.node_type.is_directory_like() => {
                        push_dir_children(&tree, &cid, &node, &path, depth, &mut pending).await?;
                    }
                    Some(node) if node.node_type == LinkType::File => {
                        // A historical byte-chunked directory may be wrapped in a File node
                        // when its parent did not already tag it as LinkType::File.
                        if hint_link_type != Some(LinkType::File) && tree.is_dir(&cid).await? {
                            let entries = tree.list_directory_required(&cid).await?;
                            let mut names = HashSet::with_capacity(entries.len());
                            for entry in entries {
                                validate_component(&entry.name)?;
                                if !names.insert(entry.name.clone()) {
                                    return Err(Error::Invalid("duplicate directory entry".into()));
                                }
                                pending.push((
                                    Cid {
                                        hash: entry.hash,
                                        key: entry.key,
                                    },
                                    format!("{path}/{}", entry.name),
                                    depth + 1,
                                    Some(entry.link_type),
                                ));
                            }
                        } else {
                            if !allow_plaintext {
                                check_public_file_links(&verified, &node.links, 1).await?;
                            }
                            let size: u64 = node.links.iter().map(|link| link.size).sum();
                            files.push((path, cid, size));
                        }
                    }
                    Some(node) => {
                        if !allow_plaintext {
                            check_public_file_links(&verified, &node.links, 1).await?;
                        }
                        let size: u64 = node.links.iter().map(|link| link.size).sum();
                        files.push((path, cid, size));
                    }
                    None => {
                        // Plain leaf blob file: already verified and decoded in one read.
                        files.push((path, cid, plaintext.len() as u64));
                    }
                }
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        if files.is_empty() {
            return Err(Error::Invalid(
                "BitTorrent snapshots need at least one file".into(),
            ));
        }
        let public_files = files
            .iter()
            .enumerate()
            .map(|(index, (path, _, size))| File {
                index,
                path: path.clone(),
                size: *size,
            })
            .collect();
        let source = TreeSource {
            tree,
            windows: Mutex::new(VecDeque::new()),
            files: files
                .into_iter()
                .map(|(_, cid, size)| (cid, size))
                .collect(),
        };
        Ok(Self {
            source: Arc::new(source),
            files: Arc::new(public_files),
        })
    }

    #[cfg(feature = "libtorrent")]
    pub(crate) fn set_single_path(&mut self, path: &str) {
        debug_assert_eq!(self.files.len(), 1);
        Arc::make_mut(&mut self.files)[0].path = path.to_owned();
    }

    pub fn files(&self) -> &[File] {
        &self.files
    }

    pub async fn read(&self, file: usize, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.source.read(file, offset, len).await
    }
}

async fn push_dir_children<S: Store>(
    tree: &HashTree<S>,
    cid: &Cid,
    node: &TreeNode,
    path: &str,
    depth: usize,
    pending: &mut Vec<(Cid, String, usize, Option<LinkType>)>,
) -> Result<()> {
    let has_internal_subdir = node
        .links
        .iter()
        .any(|link| link.name.is_none() && link.link_type.is_directory_like());
    if has_internal_subdir {
        let entries = tree.list_directory_required(cid).await?;
        let mut names = HashSet::with_capacity(entries.len());
        for entry in entries {
            validate_component(&entry.name)?;
            if !names.insert(entry.name.clone()) {
                return Err(Error::Invalid("duplicate directory entry".into()));
            }
            pending.push((
                Cid {
                    hash: entry.hash,
                    key: entry.key,
                },
                format!("{path}/{}", entry.name),
                depth + 1,
                Some(entry.link_type),
            ));
        }
        return Ok(());
    }

    let mut names = HashSet::with_capacity(node.links.len());
    for link in &node.links {
        let name = link.name.clone().unwrap_or_else(|| to_hex(&link.hash));
        validate_component(&name)?;
        if !names.insert(name.clone()) {
            return Err(Error::Invalid("duplicate directory entry".into()));
        }
        pending.push((
            Cid {
                hash: link.hash,
                key: link.key,
            },
            format!("{path}/{name}"),
            depth + 1,
            Some(link.link_type),
        ));
    }
    Ok(())
}

async fn check_public_file_links<S: Store>(
    verified: &VerifiedStore<S>,
    root_links: &[hashtree_core::Link],
    initial_depth: usize,
) -> Result<()> {
    let mut pending: Vec<(Hash, usize)> = Vec::new();
    let mut seen = HashSet::new();
    for link in root_links {
        if link.key.is_some() {
            return Err(Error::PlaintextPermission);
        }
        if link.link_type.is_tree() && seen.insert(link.hash) {
            pending.push((link.hash, initial_depth));
        }
    }

    while !pending.is_empty() {
        let mut batch = Vec::with_capacity(pending.len().min(SNAPSHOT_BATCH_SIZE));
        let mut batch_hashes = Vec::with_capacity(pending.len().min(SNAPSHOT_BATCH_SIZE));
        while batch.len() < SNAPSHOT_BATCH_SIZE {
            let Some((hash, depth)) = pending.pop() else {
                break;
            };
            if depth > 128 {
                return Err(Error::Invalid("file tree is too deep".into()));
            }
            batch_hashes.push(hash);
            batch.push(depth);
        }
        let blobs = verified.get_many(&batch_hashes).await?;
        for (depth, blob_opt) in batch.into_iter().zip(blobs) {
            if let Some(bytes) = blob_opt {
                if let Some(node) = try_decode_tree_node(&bytes) {
                    for link in node.links {
                        if link.key.is_some() {
                            return Err(Error::PlaintextPermission);
                        }
                        if link.link_type.is_tree() && seen.insert(link.hash) {
                            pending.push((link.hash, depth + 1));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

struct VerifiedStore<S>(Arc<S>);

#[async_trait]
impl<S: Store> Store for VerifiedStore<S> {
    async fn get(&self, hash: &Hash) -> std::result::Result<Option<Vec<u8>>, StoreError> {
        let data = self.0.get(hash).await?;
        if data.as_ref().is_some_and(|data| sha256(data) != *hash) {
            return Err(StoreError::Other(
                "snapshot blob failed SHA-256 verification".into(),
            ));
        }
        Ok(data)
    }

    fn supports_batch_get(&self) -> bool {
        self.0.supports_batch_get()
    }

    async fn get_many(
        &self,
        hashes: &[Hash],
    ) -> std::result::Result<Vec<Option<Vec<u8>>>, StoreError> {
        let items = self.0.get_many(hashes).await?;
        for (hash, data) in hashes.iter().zip(&items) {
            if data.as_ref().is_some_and(|bytes| sha256(bytes) != *hash) {
                return Err(StoreError::Other(
                    "snapshot blob failed SHA-256 verification".into(),
                ));
            }
        }
        Ok(items)
    }

    async fn put(&self, _: Hash, _: Vec<u8>) -> std::result::Result<bool, StoreError> {
        Err(StoreError::Other("snapshot is read-only".into()))
    }
    async fn delete(&self, _: &Hash) -> std::result::Result<bool, StoreError> {
        Err(StoreError::Other("snapshot is read-only".into()))
    }
    async fn has(&self, hash: &Hash) -> std::result::Result<bool, StoreError> {
        Ok(self.get(hash).await?.is_some())
    }
}
