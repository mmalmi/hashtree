use std::path::Path;

use hashtree_core::{Cid, HashTree, Store};
use hashtree_resolver::RootResolver;

use crate::error::UpdateError;
use crate::haps::{
    download_haps_cid, download_haps_files_as_archive, materialize_haps_files, HapsFilesManifest,
    HAPS_CID_PATH_PREFIX, HAPS_FILES_PATH_PREFIX,
};
use crate::manifest::{UpdateAsset, UpdateManifest};
use crate::progress::{DownloadCallback, DownloadEvent};
use crate::reference::UpdateRef;
use crate::target::UpdateTarget;

const DEFAULT_MANIFEST_PATH: &str = "release.json";
const DEFAULT_MAX_MANIFEST_SIZE: u64 = 1024 * 1024;
const DEFAULT_PROGRESS_CHUNK: u64 = 256 * 1024;

#[derive(Debug, Clone)]
pub struct UpdateCheckOptions {
    pub reference: UpdateRef,
    pub current_version: String,
    pub target: UpdateTarget,
    pub manifest_path: String,
    pub max_manifest_size: u64,
}

impl Default for UpdateCheckOptions {
    fn default() -> Self {
        Self {
            reference: UpdateRef::default(),
            current_version: "0.0.0".to_string(),
            target: UpdateTarget::current(),
            manifest_path: DEFAULT_MANIFEST_PATH.to_string(),
            max_manifest_size: DEFAULT_MAX_MANIFEST_SIZE,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpdateCheck {
    pub root_cid: Cid,
    pub release_cid: Cid,
    pub manifest_path: String,
    pub manifest: UpdateManifest,
    pub asset: Option<UpdateAsset>,
    pub update_available: bool,
}

#[derive(Debug, Clone)]
pub struct DownloadedAsset {
    pub asset: UpdateAsset,
    pub cid: Cid,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct DownloadOptions {
    /// Refuse to download if the asset is larger than this many bytes.
    pub max_size: Option<u64>,
    /// Approximate bytes between `Progress` events. Defaults to 256 KiB.
    pub progress_chunk: Option<u64>,
}

pub struct HashtreeUpdater<R, S: Store> {
    resolver: R,
    tree: HashTree<S>,
}

impl<R, S> HashtreeUpdater<R, S>
where
    R: RootResolver,
    S: Store,
{
    pub fn new(resolver: R, tree: HashTree<S>) -> Self {
        Self { resolver, tree }
    }

    pub fn tree(&self) -> &HashTree<S> {
        &self.tree
    }

    pub fn resolver(&self) -> &R {
        &self.resolver
    }

    pub async fn check(&self, options: UpdateCheckOptions) -> Result<UpdateCheck, UpdateError> {
        if options.reference.npub.is_empty() || options.reference.tree_name.is_empty() {
            return Err(UpdateError::InvalidReference(
                "reference must contain npub and tree name".to_string(),
            ));
        }
        if options.reference.is_haps() {
            return Err(UpdateError::InvalidReference(
                "haps:// references require check_unified with a Nostr event resolver".to_string(),
            ));
        }

        let resolver_key = options.reference.resolver_key();
        let root_cid = self
            .resolver
            .resolve(&resolver_key)
            .await?
            .ok_or_else(|| UpdateError::ReleaseNotFound(resolver_key.clone()))?;
        self.check_tree_root(root_cid, options).await
    }

    pub(crate) async fn check_tree_root(
        &self,
        root_cid: Cid,
        options: UpdateCheckOptions,
    ) -> Result<UpdateCheck, UpdateError> {
        let release_cid = match options.reference.path.as_deref() {
            Some(path) => self
                .tree
                .resolve_path(&root_cid, path)
                .await?
                .ok_or_else(|| UpdateError::ReleaseNotFound(path.to_string()))?,
            None => root_cid.clone(),
        };

        let manifest_cid = self
            .tree
            .resolve_path(&release_cid, &options.manifest_path)
            .await?
            .ok_or_else(|| UpdateError::ManifestNotFound(options.manifest_path.clone()))?;
        let manifest_bytes = self
            .tree
            .get(&manifest_cid, Some(options.max_manifest_size))
            .await?
            .ok_or_else(|| UpdateError::ManifestNotFound(options.manifest_path.clone()))?;
        let manifest: UpdateManifest = serde_json::from_slice(&manifest_bytes)?;
        manifest.validate()?;

        let asset = manifest
            .select_asset(&options.target)
            .ok_or_else(|| UpdateError::AssetNotFound(options.target.as_str().to_string()))?
            .clone();
        let update_available = manifest.is_newer_than(&options.current_version)?;

        Ok(UpdateCheck {
            root_cid,
            release_cid,
            manifest_path: options.manifest_path,
            manifest,
            asset: Some(asset),
            update_available,
        })
    }

    /// Download the selected asset, emitting progress to the optional callback.
    ///
    /// Supports legacy Hashtree release directory paths, direct Haps public
    /// Hashtree CIDs (`haps-cid/<cid>`), and unpacked Haps file manifests
    /// (`haps-files/<manifest_cid>`). Every chunk is SHA-256 verified by
    /// hashtree underneath.
    pub async fn download(
        &self,
        check: &UpdateCheck,
        options: DownloadOptions,
        on_event: Option<DownloadCallback>,
    ) -> Result<DownloadedAsset, UpdateError> {
        let asset = check.asset.clone().ok_or(UpdateError::NoSelectedAsset)?;
        asset.validate()?;

        if let Some(raw_cid) = asset.path.strip_prefix(HAPS_CID_PATH_PREFIX) {
            let cid = Cid::parse(raw_cid)
                .map_err(|e| UpdateError::InvalidManifest(format!("invalid asset CID: {e}")))?;
            let bytes = download_haps_cid(
                self.tree.get_store(),
                &check.root_cid,
                &cid,
                options.max_size,
                options.progress_chunk,
                &on_event,
            )
            .await?;
            return Ok(DownloadedAsset { asset, cid, bytes });
        }

        if let Some(raw_manifest_cid) = asset.path.strip_prefix(HAPS_FILES_PATH_PREFIX) {
            let manifest_cid = Cid::parse(raw_manifest_cid).map_err(|e| {
                UpdateError::InvalidManifest(format!("invalid Haps manifest CID: {e}"))
            })?;
            let bytes = download_haps_files_as_archive(
                self.tree.get_store(),
                &check.root_cid,
                &manifest_cid,
                &asset.name,
                options.max_size,
                &on_event,
            )
            .await?;
            return Ok(DownloadedAsset {
                asset,
                cid: manifest_cid,
                bytes,
            });
        }

        let cid = self
            .tree
            .resolve_path(&check.release_cid, &asset.path)
            .await?
            .ok_or_else(|| UpdateError::AssetPathNotFound(asset.path.clone()))?;

        let total = self.tree.get_size_cid(&cid).await.ok();
        if let (Some(limit), Some(size)) = (options.max_size, total) {
            if size > limit {
                return Err(UpdateError::Install(format!(
                    "asset size {size} exceeds max_size {limit}",
                )));
            }
        }

        emit(
            &on_event,
            DownloadEvent::Started {
                content_length: total,
            },
        );

        let bytes = match total {
            Some(size) if size > 0 => {
                self.read_with_progress(&cid, size, &options, &on_event)
                    .await?
            }
            _ => {
                let bytes = self
                    .tree
                    .get(&cid, options.max_size)
                    .await?
                    .ok_or_else(|| UpdateError::AssetPathNotFound(asset.path.clone()))?;
                emit(
                    &on_event,
                    DownloadEvent::Progress {
                        chunk_len: bytes.len() as u64,
                        downloaded: bytes.len() as u64,
                    },
                );
                bytes
            }
        };

        emit(
            &on_event,
            DownloadEvent::Finished {
                total: bytes.len() as u64,
            },
        );

        Ok(DownloadedAsset { asset, cid, bytes })
    }

    /// Materialize an unpacked `haps.files.v1` payload directly into
    /// `destination_dir` without creating an intermediate archive.
    pub async fn download_haps_files(
        &self,
        check: &UpdateCheck,
        destination_dir: &Path,
        options: DownloadOptions,
        on_event: Option<DownloadCallback>,
    ) -> Result<HapsFilesManifest, UpdateError> {
        let asset = check.asset.as_ref().ok_or(UpdateError::NoSelectedAsset)?;
        let raw_manifest_cid =
            asset
                .path
                .strip_prefix(HAPS_FILES_PATH_PREFIX)
                .ok_or_else(|| {
                    UpdateError::Install(format!(
                        "selected asset {} is not an unpacked haps.files.v1 payload",
                        asset.name
                    ))
                })?;
        let manifest_cid = Cid::parse(raw_manifest_cid)
            .map_err(|e| UpdateError::InvalidManifest(format!("invalid Haps manifest CID: {e}")))?;
        materialize_haps_files(
            self.tree.get_store(),
            &check.root_cid,
            &manifest_cid,
            destination_dir,
            options.max_size,
            &on_event,
        )
        .await
    }

    /// Backwards-compatible wrapper around `download` with no progress callback.
    pub async fn download_asset(
        &self,
        check: &UpdateCheck,
        max_size: Option<u64>,
    ) -> Result<DownloadedAsset, UpdateError> {
        self.download(
            check,
            DownloadOptions {
                max_size,
                ..Default::default()
            },
            None,
        )
        .await
    }

    async fn read_with_progress(
        &self,
        cid: &Cid,
        total: u64,
        options: &DownloadOptions,
        on_event: &Option<DownloadCallback>,
    ) -> Result<Vec<u8>, UpdateError> {
        let chunk = options
            .progress_chunk
            .unwrap_or(DEFAULT_PROGRESS_CHUNK)
            .max(1);
        let mut buf = Vec::with_capacity(total.min(64 * 1024 * 1024) as usize);
        let mut offset = 0u64;
        while offset < total {
            let end = (offset + chunk).min(total);
            let part = self
                .tree
                .read_file_range_cid(cid, offset, Some(end))
                .await?
                .unwrap_or_default();
            let part_len = part.len() as u64;
            if part_len == 0 {
                break;
            }
            buf.extend_from_slice(&part);
            offset += part_len;
            emit(
                on_event,
                DownloadEvent::Progress {
                    chunk_len: part_len,
                    downloaded: offset,
                },
            );
        }
        Ok(buf)
    }
}

fn emit(cb: &Option<DownloadCallback>, event: DownloadEvent) {
    if let Some(cb) = cb {
        cb(event);
    }
}

#[cfg(feature = "nostr-pubsub")]
impl<R, S> HashtreeUpdater<R, S>
where
    R: RootResolver,
    S: Store,
{
    /// Verify and evaluate an already-fetched signed Nostr event (either a
    /// Haps `kind 32267` package head or a Hashtree `kind 30064` mutable root)
    /// against the updater's store.
    pub async fn check_event(
        &self,
        event: &hashtree_resolver::Event,
        options: &UpdateCheckOptions,
    ) -> Result<UpdateCheck, UpdateError> {
        if options.reference.is_haps() {
            return self.check_haps_event(event, options).await;
        }
        let key = options.reference.resolver_key();
        let root_cid = hashtree_resolver::nostr::NostrRootResolver::root_from_event(&key, event)?
            .ok_or(UpdateError::ReleaseNotFound(key))?;
        self.check_tree_root(root_cid, options.clone()).await
    }

    /// Verify and evaluate an already-fetched signed Haps `kind 32267` package
    /// head event against the updater's store.
    pub async fn check_haps_event(
        &self,
        head_event: &hashtree_resolver::Event,
        options: &UpdateCheckOptions,
    ) -> Result<UpdateCheck, UpdateError> {
        use crate::haps::{
            build_manifest_from_haps_release, haps_payload_root, parse_haps_resolver_key,
            read_haps_blob, select_haps_pointer, verify_haps_package_head_event,
            verify_haps_release_event,
        };

        let key = options.reference.resolver_key();
        let (expected_pubkey, expected_package) = parse_haps_resolver_key(&key)?;
        let head = verify_haps_package_head_event(head_event, &key)?;
        let payload_root = haps_payload_root(&head)?;

        // Match pointers for target; if a channel filter is requested, inspect
        // matching candidates newest-first until one satisfies the channel.
        let requested_channel = options.reference.haps_channel();
        let mut candidates: Vec<_> = head
            .releases
            .iter()
            .filter(|p| options.target.matches(&p.target))
            .collect();
        if candidates.is_empty() {
            return Err(UpdateError::AssetNotFound(
                options.target.as_str().to_string(),
            ));
        }
        candidates.sort_by(|a, b| a.version.cmp(&b.version).then_with(|| a.id.cmp(&b.id)));
        let ordered_pointers: Vec<_> = if requested_channel.is_some() {
            candidates.into_iter().rev().collect()
        } else {
            let best = select_haps_pointer(&head, &options.target)
                .ok_or_else(|| UpdateError::AssetNotFound(options.target.as_str().to_string()))?;
            vec![best]
        };

        let mut selected = None;
        for pointer in ordered_pointers {
            let release_cid = Cid::parse(&pointer.cid).map_err(|e| {
                UpdateError::InvalidManifest(format!("invalid Haps release CID: {e}"))
            })?;
            let release_bytes = read_haps_blob(
                self.tree.get_store(),
                &payload_root,
                &release_cid,
                Some(options.max_manifest_size),
            )
            .await?
            .ok_or_else(|| UpdateError::ManifestNotFound(pointer.cid.clone()))?;
            let release_event: hashtree_resolver::Event = serde_json::from_slice(&release_bytes)?;
            let (release_data, release_meta) = verify_haps_release_event(
                release_event,
                &expected_pubkey,
                &expected_package,
                pointer,
            )?;
            if let Some(channel) = requested_channel {
                let actual = release_meta
                    .as_ref()
                    .and_then(|m| m.channel.as_deref())
                    .unwrap_or("stable");
                if actual != channel {
                    continue;
                }
            }
            selected = Some((pointer, release_cid, release_data, release_meta));
            break;
        }

        let (pointer, release_cid, release_data, release_meta) = selected
            .ok_or_else(|| UpdateError::ReleaseNotFound(options.reference.resolver_key()))?;
        let manifest = build_manifest_from_haps_release(
            &release_data,
            release_meta.as_ref(),
            &options.target,
        )?;
        let asset = manifest.select_asset(&options.target).cloned();
        let update_available = manifest.is_newer_than(&options.current_version)?;
        Ok(UpdateCheck {
            root_cid: payload_root,
            release_cid,
            manifest_path: format!("haps.release.v1:{}", pointer.id),
            manifest,
            asset,
            update_available,
        })
    }
}

#[cfg(feature = "nostr-pubsub")]
impl<S> HashtreeUpdater<crate::PubsubRootResolver, S>
where
    S: Store,
{
    /// Resolve either a unified `haps://npub/package` release or a legacy
    /// `htree://npub/releases%2Frepo/latest` release over the shared pubsub
    /// resolver.
    pub async fn check_unified(
        &self,
        options: UpdateCheckOptions,
    ) -> Result<UpdateCheck, UpdateError> {
        if options.reference.npub.is_empty() || options.reference.tree_name.is_empty() {
            return Err(UpdateError::InvalidReference(
                "reference must contain npub and tree name".to_string(),
            ));
        }
        if options.reference.is_haps() {
            let key = options.reference.resolver_key();
            let event = self
                .resolver
                .resolve_event(&key)
                .await?
                .ok_or_else(|| UpdateError::ReleaseNotFound(key.clone()))?;
            let check = self.check_haps_event(&event, &options).await?;
            if check.asset.is_none() {
                return Err(UpdateError::AssetNotFound(
                    options.target.as_str().to_string(),
                ));
            }
            return Ok(check);
        }
        self.check(options).await
    }

    /// Observe `primary` (typically `haps://...`) and `fallback` (typically
    /// legacy `htree://...`) in a single pubsub observation window, selecting
    /// whichever verified release is newer (preferring `primary` on equal
    /// versions).
    pub async fn check_with_fallback(
        &self,
        primary: UpdateCheckOptions,
        fallback: UpdateCheckOptions,
    ) -> Result<UpdateCheck, UpdateError> {
        let checks = self.resolve_candidate_checks(&primary, &fallback).await?;
        let mut valid: Vec<(bool, UpdateCheck)> = Vec::new();
        let mut last_error = None;
        for (is_primary, result) in checks {
            match result {
                Ok(check) if check.asset.is_some() => valid.push((is_primary, check)),
                Ok(_) => {
                    last_error = Some(UpdateError::AssetNotFound(
                        primary.target.as_str().to_string(),
                    ));
                }
                Err(err) => last_error = Some(err),
            }
        }
        pick_best_update_check(valid).ok_or_else(|| {
            last_error
                .unwrap_or_else(|| UpdateError::ReleaseNotFound(primary.reference.resolver_key()))
        })
    }

    pub(crate) async fn resolve_candidate_checks(
        &self,
        primary: &UpdateCheckOptions,
        fallback: &UpdateCheckOptions,
    ) -> Result<Vec<(bool, Result<UpdateCheck, UpdateError>)>, UpdateError> {
        use hashtree_resolver::nostr::NostrRootResolver;

        let primary_key = primary.reference.resolver_key();
        let fallback_key = fallback.reference.resolver_key();
        let events = self
            .resolver
            .resolve_events(&[primary_key.clone(), fallback_key.clone()])
            .await?;

        let mut out = Vec::new();
        for (is_primary, key, opts) in [
            (true, primary_key, primary),
            (false, fallback_key, fallback),
        ] {
            let Some(event) = events.get(&key) else {
                continue;
            };
            let result = if opts.reference.is_haps() {
                self.check_haps_event(event, opts).await
            } else {
                match NostrRootResolver::root_from_event(&key, event) {
                    Ok(Some(root_cid)) => self.check_tree_root(root_cid, opts.clone()).await,
                    Ok(None) => Err(UpdateError::ReleaseNotFound(key)),
                    Err(err) => Err(UpdateError::Resolve(err)),
                }
            };
            out.push((is_primary, result));
        }
        Ok(out)
    }
}

#[cfg(feature = "nostr-pubsub")]
pub fn pick_best_update_check(candidates: Vec<(bool, UpdateCheck)>) -> Option<UpdateCheck> {
    use crate::manifest::parse_version;

    candidates
        .into_iter()
        .max_by(|(a_primary, a), (b_primary, b)| {
            let va = parse_version(&a.manifest.effective_version()).ok();
            let vb = parse_version(&b.manifest.effective_version()).ok();
            va.cmp(&vb).then_with(|| a_primary.cmp(b_primary))
        })
        .map(|(_, check)| check)
}
