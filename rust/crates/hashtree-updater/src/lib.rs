//! Hashtree-based update discovery and artifact installation helpers.
//!
//! This crate treats a signed hashtree mutable root as the update authority.
//! Apps bake an `npub` + release tree + channel/path, resolve it to an
//! immutable release directory, read `manifest.json`, select the asset for the
//! current platform, then download or install that asset locally.
//!
//! Asset bytes are authenticated end-to-end by hashtree itself: the resolved
//! root CID transitively pins every directory entry and chunk, so no extra
//! per-asset hash or signature is required.

mod error;
mod haps;
mod install;
mod manifest;
#[cfg(feature = "peer-storage")]
mod peer_storage;
mod product;
mod progress;
#[cfg(feature = "nostr-pubsub")]
mod pubsub;
#[cfg(feature = "nostr-pubsub")]
mod pubsub_resolver;
mod reference;
mod target;
mod update_policy;
mod updater;

#[cfg(feature = "peer-storage")]
pub use peer_storage::{build_update_store, UpdateStore};
#[cfg(feature = "nostr-pubsub")]
pub use product::{
    build_secure_pubsub_store_updater, select_product_update_unified,
    select_product_update_with_fallback,
};

pub use error::UpdateError;
pub use haps::{
    apply_haps_managed_update, apply_haps_managed_update_for_executable,
    apply_haps_managed_update_for_install, build_manifest_from_haps_release, current_haps_install,
    decode_haps_date_version, detect_haps_install, find_haps_binary, haps_payload_root,
    haps_release_event_id, is_haps_managed_executable, is_haps_managed_install,
    parse_haps_files_manifest, parse_haps_package_head, select_haps_pointer, HapsFilesManifest,
    HapsInstallInfo, HapsManagedUpdateResult, HapsPackageFile, HapsPackageHead, HapsPackageSpec,
    HapsReleaseAsset, HapsReleaseData, HapsReleaseMeta, HapsReleasePointer, HAPS_BIN_ENV,
    HAPS_CID_PATH_PREFIX, HAPS_FILES_PATH_PREFIX, HAPS_MANAGED_ENV, HAPS_PACKAGE_HEAD_KIND,
    HAPS_RELEASE_KIND, HAPS_RELEASE_MANIFEST_PREFIX, HAPS_RELEASE_META_TAG,
};
#[cfg(feature = "nostr-pubsub")]
pub use haps::{event_resolver_key, is_haps_resolver_key};
pub use install::{
    install, install_app_bundle, install_appimage, install_binary, install_binary_archive,
    install_file, InstallTarget,
};
pub use manifest::{
    infer_kind_from_name, infer_target_from_name, AssetKind, PublishedAt, UpdateAsset,
    UpdateManifest,
};
#[cfg(feature = "nostr-pubsub")]
pub use nostr_pubsub::NostrEventSubscriber;
pub use product::{
    archive_extension_for_target, current_archive_target, dedupe_nonempty, display_manifest_tag,
    download_product_selection, env_csv, platform_app_asset_suffixes,
    preferred_app_asset_for_suffixes, preferred_cli_asset_for_target, preferred_product_asset,
    product_result_from_selection, safe_download_file_name, select_product_update,
    selected_download_path, split_csv, update_ref_from_override, write_downloaded_asset,
    ProductAssetPolicy, ProductUpdateMode, ProductUpdateResult, ProductUpdateSelection,
    SECURE_SOURCE_NAME,
};
#[cfg(feature = "secure-nostr-blossom")]
pub use product::{
    build_secure_nostr_blossom_updater, build_secure_nostr_blossom_updater_with_events,
    build_secure_pubsub_blossom_updater, SecureNostrBlossomConfig, SecureNostrBlossomSelection,
    SecureNostrBlossomUpdater, SecurePubsubBlossomConfig, SecurePubsubBlossomSelection,
    SecurePubsubBlossomUpdater,
};
pub use progress::{DownloadCallback, DownloadEvent};
#[cfg(feature = "nostr-pubsub")]
pub use pubsub::UpdateEventCache;
#[cfg(feature = "nostr-pubsub")]
pub use pubsub_resolver::PubsubRootResolver;
pub use reference::{UpdateRef, HAPS_TREE_PREFIX};
pub use target::UpdateTarget;
pub use update_policy::UpdateAutoCheckPolicy;
#[cfg(feature = "nostr-pubsub")]
pub use updater::pick_best_update_check;
pub use updater::{
    DownloadOptions, DownloadedAsset, HashtreeUpdater, UpdateCheck, UpdateCheckOptions,
};
