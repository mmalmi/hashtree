#![cfg(feature = "nostr-pubsub")]

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hashtree_core::{
    nhash_encode_full, to_hex, Cid, DirEntry, HashTree, HashTreeConfig, LinkType, MemoryStore,
    NHashData, Store,
};
use hashtree_updater::{
    build_secure_pubsub_store_updater, decode_haps_date_version, is_haps_managed_executable,
    select_product_update_unified, select_product_update_with_fallback, DownloadOptions,
    HapsFilesManifest, HapsPackageFile, HapsPackageHead, HapsPackageSpec, HapsReleaseAsset,
    HapsReleaseData, HapsReleaseMeta, HapsReleasePointer, ProductAssetPolicy, ProductUpdateMode,
    UpdateCheckOptions, UpdateEventCache, UpdateRef, UpdateTarget, HAPS_PACKAGE_HEAD_KIND,
    HAPS_RELEASE_KIND, HAPS_RELEASE_META_TAG,
};
use nostr_pubsub::{
    EventBus, EventSource, Filter, InMemoryEventBus, NostrEventHandler, NostrEventSubscriber,
    NostrEventSubscription, SubscriptionDeliveryStatus, VerifiedEvent,
};
use nostr_sdk::{Event, EventBuilder, Keys, Kind, Tag, TagKind, Timestamp, ToBech32};
use semver::Version;
use tokio::sync::Notify;

#[derive(Default)]
struct LiveProvider {
    bus: InMemoryEventBus,
    started: Notify,
}

#[async_trait]
impl NostrEventSubscriber for LiveProvider {
    async fn subscribe(
        &self,
        filters: Vec<Filter>,
        handler: NostrEventHandler,
    ) -> nostr_pubsub::Result<Box<dyn NostrEventSubscription>> {
        let sub = self.bus.subscribe(filters, handler).await?;
        self.started.notify_one();
        Ok(Box::new(ActiveSub(sub)))
    }
}

struct ActiveSub(Box<dyn NostrEventSubscription>);

#[async_trait]
impl NostrEventSubscription for ActiveSub {
    fn delivery_status(&self) -> Option<SubscriptionDeliveryStatus> {
        Some(SubscriptionDeliveryStatus::Active)
    }

    async fn close(self: Box<Self>) -> nostr_pubsub::Result<()> {
        self.0.close().await
    }
}

async fn publish_peer_event(bus: &InMemoryEventBus, event: Event) {
    bus.publish(
        VerifiedEvent::try_from(event).expect("verified event"),
        EventSource::peer("release-peer"),
    )
    .await
    .expect("publish");
}

struct HapsFixture {
    head_event: Event,
    release_event: Event,
    payload_root: Cid,
}

async fn publish_public_haps_release(
    store: Arc<MemoryStore>,
    publisher: &Keys,
    spec: HapsPackageSpec,
    files: &[(&str, &[u8], bool)],
    meta: Option<HapsReleaseMeta>,
    created_at: u64,
) -> HapsFixture {
    let tree = HashTree::new(HashTreeConfig::new(store).public());
    let mut manifest_files = Vec::new();
    for (path, bytes, executable) in files {
        let (cid, size) = tree.put_file(bytes).await.expect("put file");
        manifest_files.push(HapsPackageFile {
            path: (*path).to_string(),
            cid: cid.to_string(),
            size,
            executable: *executable,
        });
    }
    let files_manifest = HapsFilesManifest {
        schema: "haps.files.v1".to_string(),
        files: manifest_files,
    };
    let (manifest_cid, _) = tree
        .put(&serde_json::to_vec(&files_manifest).unwrap())
        .await
        .expect("put manifest");
    let release_data = HapsReleaseData {
        schema: "haps.release.v1".to_string(),
        package: spec.clone(),
        manifest: manifest_cid.to_string(),
    };
    let mut release_tags = vec![Tag::identifier(format!(
        "haps/release/{}/{}/{}",
        spec.name, spec.version, spec.target
    ))];
    if let Some(meta) = meta {
        release_tags.push(
            Tag::parse([
                HAPS_RELEASE_META_TAG,
                &serde_json::to_string(&meta).unwrap(),
            ])
            .unwrap(),
        );
    }
    let release_event = EventBuilder::new(
        Kind::Custom(HAPS_RELEASE_KIND),
        serde_json::to_string(&release_data).unwrap(),
    )
    .tags(release_tags)
    .custom_created_at(Timestamp::from(created_at))
    .sign_with_keys(publisher)
    .expect("sign release");
    let (release_cid, _) = tree
        .put(&serde_json::to_vec(&release_event).unwrap())
        .await
        .expect("put release event");
    let (card_cid, _) = tree.put(br#"{"schema":"haps.package.v1"}"#).await.unwrap();
    let payload_root = tree
        .put_directory(vec![
            DirEntry::from_cid("release.json", &release_cid).with_link_type(LinkType::File)
        ])
        .await
        .expect("put payload root");
    let payload_nhash = nhash_encode_full(&NHashData {
        hash: payload_root.hash,
        decrypt_key: payload_root.key,
    })
    .unwrap();
    let head = HapsPackageHead {
        schema: "haps.package-head.v1".to_string(),
        description: spec.description.clone(),
        payload: format!("htree://{payload_nhash}"),
        card: card_cid.to_string(),
        releases: vec![HapsReleasePointer {
            id: release_event.id.to_hex(),
            cid: release_cid.to_string(),
            version: spec.version.clone(),
            target: spec.target.clone(),
        }],
    };
    let head_event = EventBuilder::new(
        Kind::Custom(HAPS_PACKAGE_HEAD_KIND),
        serde_json::to_string(&head).unwrap(),
    )
    .tags([
        Tag::identifier(&spec.name),
        Tag::parse(["name", &spec.name]).unwrap(),
        Tag::hashtag("haps"),
        Tag::parse(["haps_head", "1"]).unwrap(),
    ])
    .custom_created_at(Timestamp::from(created_at))
    .sign_with_keys(publisher)
    .expect("sign head");
    HapsFixture {
        head_event,
        release_event,
        payload_root,
    }
}

#[test]
fn parses_haps_references_and_detects_haps_managed_slots() {
    let parsed = UpdateRef::parse("haps://npub1owner/iris-drive").unwrap();
    assert!(parsed.is_haps());
    assert_eq!(parsed.haps_package(), Some("iris-drive"));
    assert_eq!(parsed.haps_channel(), None);
    assert_eq!(parsed.to_uri(), "haps://npub1owner/iris-drive");

    let beta = UpdateRef::parse("haps://npub1owner/iris-drive/beta").unwrap();
    assert_eq!(beta.haps_package(), Some("iris-drive"));
    assert_eq!(beta.haps_channel(), Some("beta"));
    assert_eq!(beta.to_uri(), "haps://npub1owner/iris-drive/beta");

    assert!(UpdateRef::parse("haps://npub1owner/BadName").is_err());
    assert!(UpdateRef::parse("haps://npub1owner/pkg/a/b").is_err());

    let hex = "a".repeat(64);
    let slot = format!("/Users/alice/Library/Application Support/haps/packages/{hex}/iris-drive/{hex}/Iris Drive.app/Contents/MacOS/Iris Drive");
    assert!(is_haps_managed_executable(Path::new(&slot)));
    assert!(!is_haps_managed_executable(Path::new(
        "/Applications/Iris Drive.app/Contents/MacOS/Iris Drive"
    )));
    assert_eq!(
        decode_haps_date_version(&Version::parse("2026.12.1502").unwrap()).as_deref(),
        Some("v2026.12.15.2")
    );
    assert_eq!(
        decode_haps_date_version(&Version::parse("2026.12.1500").unwrap()).as_deref(),
        Some("v2026.12.15")
    );
    assert_eq!(
        decode_haps_date_version(&Version::parse("0.4.1").unwrap()),
        None
    );
}

#[tokio::test]
async fn unified_haps_release_serves_attached_installer_and_unpacked_app_without_double_upload() {
    let publisher = Keys::generate();
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()).public());

    let dmg_bytes = b"notarized-macos-dmg-bytes".to_vec();
    let (dmg_cid, dmg_size) = tree.put_file(&dmg_bytes).await.unwrap();

    let spec = HapsPackageSpec {
        name: "iris-drive".to_string(),
        version: Version::parse("0.9.0").unwrap(),
        target: "aarch64-apple-darwin".to_string(),
        description: "Private file sync".to_string(),
        commands: BTreeMap::from([(
            "iris-drive".to_string(),
            "Iris Drive.app/Contents/MacOS/Iris Drive".to_string(),
        )]),
        app: Some("Iris Drive.app".to_string()),
    };
    let meta = HapsReleaseMeta {
        tag: Some("v0.9.0".to_string()),
        channel: Some("stable".to_string()),
        notes: Some("Single publish release notes".to_string()),
        published_at: Some(1_765_830_000),
        min_version: None,
        assets: vec![HapsReleaseAsset {
            name: "iris-drive-v0.9.0-macos-arm64.dmg".to_string(),
            cid: dmg_cid.to_string(),
            size: dmg_size,
            kind: Some("archive".to_string()),
            targets: vec!["aarch64-apple-darwin".to_string()],
            executable: None,
        }],
    };
    let fixture = publish_public_haps_release(
        store.clone(),
        &publisher,
        spec,
        &[
            ("Iris Drive.app/Contents/Info.plist", b"<plist/>", false),
            (
                "Iris Drive.app/Contents/MacOS/Iris Drive",
                b"#!/bin/sh\necho drive\n",
                true,
            ),
        ],
        Some(meta),
        100,
    )
    .await;

    let provider = Arc::new(LiveProvider::default());
    let updater = build_secure_pubsub_store_updater(
        provider.clone(),
        store.clone(),
        Duration::from_millis(25),
    );
    let reference = UpdateRef::haps(publisher.public_key().to_bech32().unwrap(), "iris-drive");
    let check_fut = updater.check_unified(UpdateCheckOptions {
        reference: reference.clone(),
        current_version: "0.8.0".to_string(),
        target: UpdateTarget::new("aarch64-apple-darwin"),
        ..Default::default()
    });
    let publish_fut = async {
        provider.started.notified().await;
        publish_peer_event(&provider.bus, fixture.head_event.clone()).await;
    };
    let (check, ()) = tokio::join!(check_fut, publish_fut);
    let mut check = check.expect("unified check");
    assert!(check.update_available);
    assert_eq!(check.manifest.effective_version(), "0.9.0");
    assert_eq!(
        check.manifest.notes.as_deref(),
        Some("Single publish release notes")
    );
    assert_eq!(
        check.manifest_path,
        format!("haps.release.v1:{}", fixture.release_event.id.to_hex())
    );
    assert_eq!(check.root_cid, fixture.payload_root);

    // 1. Direct download of attached single-file OS installer (.dmg).
    let dmg_asset = check
        .manifest
        .assets
        .iter()
        .find(|a| a.name == "iris-drive-v0.9.0-macos-arm64.dmg")
        .expect("dmg asset")
        .clone();
    check.asset = Some(dmg_asset);
    let downloaded_dmg = updater
        .download(&check, DownloadOptions::default(), None)
        .await
        .expect("download dmg");
    assert_eq!(downloaded_dmg.bytes, dmg_bytes);

    // 2. Synthesized .app.tar.gz from unpacked haps.files.v1 (zero archive uploaded!).
    let bundle_asset = check
        .manifest
        .assets
        .iter()
        .find(|a| a.name == "iris-drive-v0.9.0-macos-arm64.app.tar.gz")
        .expect("synthesized app bundle")
        .clone();
    check.asset = Some(bundle_asset);
    let downloaded_bundle = updater
        .download(&check, DownloadOptions::default(), None)
        .await
        .expect("download synthesized app.tar.gz");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(Cursor::new(
        &downloaded_bundle.bytes,
    )));
    let mut unpacked = BTreeMap::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().to_string();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
        unpacked.insert(path, data);
    }
    assert_eq!(
        unpacked
            .get("Iris Drive.app/Contents/MacOS/Iris Drive")
            .unwrap(),
        b"#!/bin/sh\necho drive\n"
    );

    // 3. Zero-archive direct materialization straight to disk.
    let temp = tempfile::tempdir().unwrap();
    updater
        .download_haps_files(&check, temp.path(), DownloadOptions::default(), None)
        .await
        .expect("materialize haps files");
    assert_eq!(
        std::fs::read(temp.path().join("Iris Drive.app/Contents/Info.plist")).unwrap(),
        b"<plist/>"
    );
}

#[tokio::test]
async fn legacy_chk_haps_catalog_works_through_blobs_fallback() {
    let publisher = Keys::generate();
    let inner_store = Arc::new(MemoryStore::new());
    let chk_tree = HashTree::new(HashTreeConfig::new(inner_store.clone()));

    let bin = b"#!/bin/sh\necho legacy-chk\n";
    let (file_cid, file_size) = chk_tree.put_file(bin).await.unwrap();
    let files_manifest = HapsFilesManifest {
        schema: "haps.files.v1".to_string(),
        files: vec![HapsPackageFile {
            path: "nvpn".to_string(),
            cid: file_cid.to_string(),
            size: file_size,
            executable: true,
        }],
    };
    let (manifest_cid, _) = chk_tree
        .put(&serde_json::to_vec(&files_manifest).unwrap())
        .await
        .unwrap();
    assert!(manifest_cid.key.is_some());

    let spec = HapsPackageSpec {
        name: "nvpn".to_string(),
        version: Version::parse("4.2.0").unwrap(),
        target: "x86_64-unknown-linux-gnu".to_string(),
        description: "CLI".to_string(),
        commands: BTreeMap::from([("nvpn".to_string(), "nvpn".to_string())]),
        app: None,
    };
    let release_data = HapsReleaseData {
        schema: "haps.release.v1".to_string(),
        package: spec.clone(),
        manifest: manifest_cid.to_string(),
    };
    let release_event = EventBuilder::new(
        Kind::Custom(HAPS_RELEASE_KIND),
        serde_json::to_string(&release_data).unwrap(),
    )
    .tags([Tag::identifier(format!(
        "haps/release/{}/{}/{}",
        spec.name, spec.version, spec.target
    ))])
    .sign_with_keys(&publisher)
    .unwrap();
    let (release_cid, _) = chk_tree
        .put(&serde_json::to_vec(&release_event).unwrap())
        .await
        .unwrap();
    let (card_cid, _) = chk_tree
        .put(br#"{"schema":"haps.package.v1"}"#)
        .await
        .unwrap();

    // Pack inner_store blocks under blobs/aa/bb/rest inside an encrypted outer Hashtree catalog.
    let outer_store = Arc::new(MemoryStore::new());
    let outer_tree = HashTree::new(HashTreeConfig::new(outer_store.clone()));
    let mut tree_levels: BTreeMap<String, BTreeMap<String, Vec<DirEntry>>> = BTreeMap::new();
    for hash in inner_store.keys() {
        let bytes = inner_store.get(&hash).await.unwrap().unwrap();
        let (entry_cid, size) = outer_tree.put_file(&bytes).await.unwrap();
        let hex = to_hex(&hash);
        tree_levels
            .entry(hex[..2].to_string())
            .or_default()
            .entry(hex[2..4].to_string())
            .or_default()
            .push(
                DirEntry::from_cid(&hex[4..], &entry_cid)
                    .with_size(size)
                    .with_link_type(LinkType::File),
            );
    }
    let mut aa_entries = Vec::new();
    for (aa, bb_map) in tree_levels {
        let mut bb_entries = Vec::new();
        for (bb, leaf_entries) in bb_map {
            let bb_cid = outer_tree.put_directory(leaf_entries).await.unwrap();
            bb_entries.push(DirEntry::from_cid(&bb, &bb_cid).with_link_type(LinkType::Dir));
        }
        let aa_cid = outer_tree.put_directory(bb_entries).await.unwrap();
        aa_entries.push(DirEntry::from_cid(&aa, &aa_cid).with_link_type(LinkType::Dir));
    }
    let blobs_cid = outer_tree.put_directory(aa_entries).await.unwrap();
    let payload_root = outer_tree
        .put_directory(vec![
            DirEntry::from_cid("blobs", &blobs_cid).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();
    assert!(payload_root.key.is_some());
    let payload_nhash = nhash_encode_full(&NHashData {
        hash: payload_root.hash,
        decrypt_key: payload_root.key,
    })
    .unwrap();
    let head = HapsPackageHead {
        schema: "haps.package-head.v1".to_string(),
        description: "CLI".to_string(),
        payload: format!("htree://{payload_nhash}"),
        card: card_cid.to_string(),
        releases: vec![HapsReleasePointer {
            id: release_event.id.to_hex(),
            cid: release_cid.to_string(),
            version: spec.version.clone(),
            target: spec.target.clone(),
        }],
    };
    let head_event = EventBuilder::new(
        Kind::Custom(HAPS_PACKAGE_HEAD_KIND),
        serde_json::to_string(&head).unwrap(),
    )
    .tags([
        Tag::identifier("nvpn"),
        Tag::parse(["name", "nvpn"]).unwrap(),
        Tag::hashtag("haps"),
        Tag::parse(["haps_head", "1"]).unwrap(),
    ])
    .sign_with_keys(&publisher)
    .unwrap();

    let provider = Arc::new(LiveProvider::default());
    let updater = build_secure_pubsub_store_updater(
        provider.clone(),
        outer_store.clone(),
        Duration::from_millis(25),
    );
    let reference = UpdateRef::haps(publisher.public_key().to_bech32().unwrap(), "nvpn");
    let check_fut = updater.check_unified(UpdateCheckOptions {
        reference,
        current_version: "4.1.0".to_string(),
        target: UpdateTarget::new("x86_64-unknown-linux-musl"),
        ..Default::default()
    });
    let publish_fut = async {
        provider.started.notified().await;
        publish_peer_event(&provider.bus, head_event).await;
    };
    let (check, ()) = tokio::join!(check_fut, publish_fut);
    let check = check.expect("legacy CHK Haps check");
    assert!(check.update_available);
    assert_eq!(check.manifest.effective_version(), "4.2.0");
    let downloaded = updater
        .download(&check, DownloadOptions::default(), None)
        .await
        .expect("download synthesized CLI tar.gz from legacy CHK catalog");
    assert!(!downloaded.bytes.is_empty());
}

#[tokio::test]
async fn dual_source_with_fallback_prefers_haps_and_falls_back_to_legacy_in_one_window() {
    let publisher = Keys::generate();
    let store = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(store.clone()).public());
    let npub = publisher.public_key().to_bech32().unwrap();

    let target = hashtree_updater::current_archive_target();
    let ext = hashtree_updater::archive_extension_for_target(target);
    let cli_asset_name = format!("idrive-v0.5.0-{target}{ext}");

    // Publish Haps CLI release v0.5.0 (no duplicate archive uploaded — unpacked only).
    let haps_fixture = publish_public_haps_release(
        store.clone(),
        &publisher,
        HapsPackageSpec {
            name: "idrive".to_string(),
            version: Version::parse("0.5.0").unwrap(),
            target: target.to_string(),
            description: "CLI".to_string(),
            commands: BTreeMap::from([(
                "idrive".to_string(),
                if target.contains("windows") {
                    "idrive.exe".to_string()
                } else {
                    "idrive".to_string()
                },
            )]),
            app: None,
        },
        &[(
            if target.contains("windows") {
                "idrive.exe"
            } else {
                "idrive"
            },
            b"new-idrive-binary",
            true,
        )],
        Some(HapsReleaseMeta {
            tag: Some("v0.5.0".to_string()),
            ..Default::default()
        }),
        200,
    )
    .await;

    // Publish legacy kind-30064 tree at the SAME v0.5.0 version.
    let legacy_manifest = serde_json::json!({
        "tag": "v0.5.0",
        "assets": [{"name": cli_asset_name, "path": format!("assets/{cli_asset_name}")}]
    });
    let (legacy_m_cid, legacy_m_size) = tree
        .put_file(legacy_manifest.to_string().as_bytes())
        .await
        .unwrap();
    let (legacy_a_cid, legacy_a_size) = tree.put_file(b"legacy-archive").await.unwrap();
    let assets_dir = tree
        .put_directory(vec![DirEntry::from_cid(&cli_asset_name, &legacy_a_cid)
            .with_size(legacy_a_size)
            .with_link_type(LinkType::File)])
        .await
        .unwrap();
    let latest_dir = tree
        .put_directory(vec![
            DirEntry::from_cid("release.json", &legacy_m_cid)
                .with_size(legacy_m_size)
                .with_link_type(LinkType::File),
            DirEntry::from_cid("assets", &assets_dir).with_link_type(LinkType::Dir),
        ])
        .await
        .unwrap();
    let legacy_root = tree
        .put_directory(vec![
            DirEntry::from_cid("latest", &latest_dir).with_link_type(LinkType::Dir)
        ])
        .await
        .unwrap();
    let legacy_event = EventBuilder::new(Kind::Custom(30064), "")
        .tags([
            Tag::identifier("releases/iris-drive"),
            Tag::custom(
                TagKind::SingleLetter(nostr_sdk::SingleLetterTag::lowercase(
                    nostr_sdk::Alphabet::L,
                )),
                ["hashtree"],
            ),
            Tag::custom(TagKind::Custom("hash".into()), [to_hex(&legacy_root.hash)]),
        ])
        .custom_created_at(Timestamp::from(200))
        .sign_with_keys(&publisher)
        .unwrap();

    let policy = ProductAssetPolicy::new("idrive", "idrive CLI", "Iris Drive app");
    let primary_ref = UpdateRef::haps(&npub, "idrive");
    let fallback_ref = UpdateRef {
        npub: npub.clone(),
        tree_name: "releases/iris-drive".to_string(),
        path: Some("latest".to_string()),
    };

    // Case 1: Both announce v0.5.0 -> prefers unified Haps primary.
    let provider = Arc::new(LiveProvider::default());
    let updater = build_secure_pubsub_store_updater(
        provider.clone(),
        store.clone(),
        Duration::from_millis(25),
    );
    let select_fut = select_product_update_with_fallback(
        updater,
        primary_ref.clone(),
        fallback_ref.clone(),
        "0.4.0",
        ProductUpdateMode::Cli,
        &policy,
    );
    let send_fut = async {
        provider.started.notified().await;
        publish_peer_event(&provider.bus, haps_fixture.head_event.clone()).await;
        publish_peer_event(&provider.bus, legacy_event.clone()).await;
    };
    let (selection, ()) = tokio::join!(select_fut, send_fut);
    let selection = selection.expect("dual-source selection");
    assert!(selection.update_available);
    assert!(selection
        .check
        .manifest_path
        .starts_with("haps.release.v1:"));

    // Case 2: Only legacy announces -> cleanly falls back to legacy.
    let provider2 = Arc::new(LiveProvider::default());
    let updater2 = build_secure_pubsub_store_updater(
        provider2.clone(),
        store.clone(),
        Duration::from_millis(25),
    );
    let select_fut2 = select_product_update_with_fallback(
        updater2,
        primary_ref.clone(),
        fallback_ref,
        "0.4.0",
        ProductUpdateMode::Cli,
        &policy,
    );
    let send_fut2 = async {
        provider2.started.notified().await;
        publish_peer_event(&provider2.bus, legacy_event).await;
    };
    let (selection2, ()) = tokio::join!(select_fut2, send_fut2);
    let selection2 = selection2.expect("fallback selection");
    assert_eq!(selection2.check.manifest_path, "release.json");

    // Case 3: Direct unified selection on Haps only + rollback watermark check.
    let mut cache = UpdateEventCache::new(&primary_ref).unwrap();
    assert!(cache.ingest_event(haps_fixture.head_event.clone()).unwrap());
    let provider3 = Arc::new(LiveProvider::default());
    let updater3 = build_secure_pubsub_store_updater(
        provider3.clone(),
        store.clone(),
        Duration::from_millis(25),
    );
    let select_fut3 = select_product_update_unified(
        updater3,
        primary_ref,
        "0.4.0",
        ProductUpdateMode::Cli,
        &policy,
    );
    let send_fut3 = async {
        provider3.started.notified().await;
        publish_peer_event(&provider3.bus, haps_fixture.head_event).await;
    };
    let (selection3, ()) = tokio::join!(select_fut3, send_fut3);
    let selection3 = selection3.expect("haps-only unified selection");
    assert_eq!(selection3.tag, "v0.5.0");
    assert_eq!(
        hashtree_updater::haps_release_event_id(&selection3.check),
        Some(haps_fixture.release_event.id.to_hex().as_str())
    );
}

#[test]
fn detects_haps_install_slots_and_delegates_updates() {
    use hashtree_updater::{
        apply_haps_managed_update_for_executable, detect_haps_install, is_haps_managed_executable,
        HapsInstallInfo,
    };

    let pubkey = "a".repeat(64);
    let old_release = "b".repeat(64);
    let new_release = "c".repeat(64);

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".haps");
    let app_exe = home
        .join("packages")
        .join(&pubkey)
        .join("iris-chat")
        .join(&old_release)
        .join("Iris Chat.app")
        .join("Contents")
        .join("MacOS")
        .join("Iris Chat");

    let info = detect_haps_install(&app_exe).expect("detect macOS app slot");
    assert_eq!(
        info,
        HapsInstallInfo {
            home: home.clone(),
            publisher_hex: pubkey.clone(),
            package: "iris-chat".to_string(),
            current_release_id: old_release.clone(),
        }
    );
    assert_eq!(info.package_identity(), format!("{pubkey}/iris-chat"));
    assert!(is_haps_managed_executable(&app_exe));
    assert!(detect_haps_install(std::path::Path::new("/usr/local/bin/idrive")).is_none());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let bin_dir = home.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let haps_bin = bin_dir.join("haps");
        let args_log = temp.path().join("args.txt");
        let new_slot = home
            .join("packages")
            .join(&pubkey)
            .join("iris-chat")
            .join(&new_release);
        let new_app = new_slot.join("Iris Chat.app");
        let new_cmd = new_app.join("Contents/MacOS/Iris Chat");

        // 1. Modern `haps >= 0.1.38` JSON response including install_dir, app_path, command_paths.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat <<'EOF'\n{{\"status\":\"installed\",\"release\":{{\"release_id\":\"{new_release}\",\"package\":{{\"name\":\"iris-chat\",\"version\":\"2026.12.16+1\",\"app\":\"Iris Chat.app\",\"commands\":{{\"iris-chat\":\"Iris Chat.app/Contents/MacOS/Iris Chat\"}}}}}},\"install_dir\":\"{}\",\"app_path\":\"{}\",\"command_paths\":{{\"iris-chat\":\"{}\"}}}}\nEOF\n",
            args_log.display(),
            new_slot.display(),
            new_app.display(),
            new_cmd.display(),
        );
        std::fs::write(&haps_bin, script).unwrap();
        std::fs::set_permissions(&haps_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let result =
            apply_haps_managed_update_for_executable(&app_exe, Some(&new_release)).unwrap();
        assert_eq!(result.package, "iris-chat");
        assert_eq!(result.version, "2026.12.16+1");
        assert_eq!(result.tag, "v2026.12.16+1");
        assert_eq!(result.release_id, new_release);
        assert!(result.updated);
        assert_eq!(result.install_dir, new_slot);
        assert_eq!(result.app_path.as_deref(), Some(new_app.as_path()));
        assert_eq!(
            result.command_path(Some("iris-chat")),
            Some(new_cmd.as_path())
        );

        let recorded = std::fs::read_to_string(&args_log).unwrap();
        let recorded_args: Vec<&str> = recorded.lines().collect();
        assert_eq!(
            recorded_args,
            vec![
                "--home",
                home.to_str().unwrap(),
                "update",
                &format!("{pubkey}/iris-chat"),
                "--if-current",
                &old_release,
                "--json",
                "--release",
                &new_release,
            ]
        );

        // 2. Older `haps <= 0.1.37` JSON without install_dir/app_path derives paths cleanly.
        let legacy_script = format!(
            "#!/bin/sh\ncat <<'EOF'\n{{\"status\":\"installed\",\"release\":{{\"release_id\":\"{new_release}\",\"package\":{{\"name\":\"iris-chat\",\"version\":\"2026.12.16+1\",\"app\":\"Iris Chat.app\",\"commands\":{{\"iris-chat\":\"Iris Chat.app/Contents/MacOS/Iris Chat\"}}}}}}}}\nEOF\n"
        );
        std::fs::write(&haps_bin, legacy_script).unwrap();
        let legacy_result = apply_haps_managed_update_for_executable(&app_exe, None).unwrap();
        assert_eq!(legacy_result.install_dir, new_slot);
        assert_eq!(legacy_result.app_path.as_deref(), Some(new_app.as_path()));
        assert_eq!(
            legacy_result.command_path(Some("iris-chat")),
            Some(new_cmd.as_path())
        );

        // 3. Structured JSON error from `haps` is surfaced cleanly.
        let err_script = "#!/bin/sh\necho '{\"error\":{\"code\":\"operation_failed\",\"message\":\"release requires audit attestation\"}}'\nexit 1\n";
        std::fs::write(&haps_bin, err_script).unwrap();
        let err = apply_haps_managed_update_for_executable(&app_exe, Some(&new_release))
            .expect_err("expected error");
        assert!(
            err.to_string()
                .contains("release requires audit attestation"),
            "unexpected error: {err}"
        );

        // 4. Older `haps` CLI rejecting an unaudited target retries with `--allow-unaudited`
        // when `--check` confirms the currently running release is unaudited and policy is default.
        let calls_log = temp.path().join("calls.txt");
        let row = |id: &str, version: &str| {
            serde_json::json!({
                "identity": info.package_identity(), "release_id": id, "audits": [], "warnings": [],
                "muted": false, "overmuted": false, "package": {"name": "iris-chat", "version": version},
            })
        };
        let check = serde_json::json!({
            "status":"available", "minimum_attestations":1,
            "current":row(&old_release,"1.0.0"),"release":row(&new_release,"1.1.0")
        });
        let fallback_script = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
has_check=0
has_allow=0
for arg in "$@"; do
  [ "$arg" = "--check" ] && has_check=1
  [ "$arg" = "--allow-unaudited" ] && has_allow=1
done
if [ "$has_check" = 1 ]; then
  cat <<'EOF'
{check}
EOF
  exit 0
fi
if [ "$has_allow" = 1 ]; then
  cat <<'EOF'
{{"status":"installed","release":{{"release_id":"{new_release}","package":{{"name":"iris-chat","version":"2026.12.16+1","app":"Iris Chat.app","commands":{{"iris-chat":"Iris Chat.app/Contents/MacOS/Iris Chat"}}}}}},"install_dir":"{}","app_path":"{}","command_paths":{{"iris-chat":"{}"}}}}
EOF
  exit 0
fi
echo '{{"error":{{"code":"operation_failed","message":"release requires 1 audit(s) from your social graph; found 0. bypass with --allow-unaudited"}}}}'
exit 1
"#,
            calls_log.display(),
            new_slot.display(),
            new_app.display(),
            new_cmd.display(),
        );
        std::fs::write(&haps_bin, &fallback_script).unwrap();
        let unaudited_result =
            apply_haps_managed_update_for_executable(&app_exe, Some(&new_release)).unwrap();
        assert_eq!(unaudited_result.release_id, new_release);
        let calls = std::fs::read_to_string(&calls_log).unwrap();
        let call_lines: Vec<&str> = calls.lines().collect();
        assert_eq!(
            call_lines.len(),
            3,
            "expected update, --check, retry: {calls}"
        );
        assert!(call_lines[1].contains("--check"));
        assert!(call_lines[2].contains("--allow-unaudited"));

        assert!(call_lines[2].contains(&format!("--release {new_release}")));

        // 5. Routine/partial-relay stderr notices during `--check`, unpinned-source
        // context prefixes, and modern CLI `inherit_unaudited: true` still retry cleanly.
        let noisy_stderr_script = fallback_script.replace(
            "if [ \"$has_check\" = 1 ]; then\n",
            "if [ \"$has_check\" = 1 ]; then\n  echo 'Some event sources were unavailable; results may be incomplete.' >&2\n",
        );
        std::fs::write(&haps_bin, &noisy_stderr_script).unwrap();
        let noisy_result =
            apply_haps_managed_update_for_executable(&app_exe, Some(&new_release)).unwrap();
        assert_eq!(noisy_result.release_id, new_release);

        let unpinned_err_script = noisy_stderr_script.replace(
            "release requires 1 audit(s) from your social graph; found 0.",
            "Audit and install requires pinned source. A completed manual audit can be recorded with its provenance: release requires 1 audit(s) from your social graph; found 0.",
        );
        std::fs::write(&haps_bin, &unpinned_err_script).unwrap();
        let unpinned_result =
            apply_haps_managed_update_for_executable(&app_exe, Some(&new_release)).unwrap();
        assert_eq!(unpinned_result.release_id, new_release);

        let mut modern_approved = check.clone();
        modern_approved["inherit_unaudited"] = serde_json::json!(true);
        std::fs::write(
            &haps_bin,
            noisy_stderr_script.replace(&check.to_string(), &modern_approved.to_string()),
        )
        .unwrap();
        let modern_result =
            apply_haps_managed_update_for_executable(&app_exe, Some(&new_release)).unwrap();
        assert_eq!(modern_result.release_id, new_release);

        // Total feedback refresh failure on stderr still blocks fallback.
        let feedback_down_script = fallback_script.replace(
            "if [ \"$has_check\" = 1 ]; then\n",
            "if [ \"$has_check\" = 1 ]; then\n  echo 'Feedback refresh unavailable; cached findings may be incomplete.' >&2\n",
        );
        std::fs::write(&haps_bin, &feedback_down_script).unwrap();
        let err = apply_haps_managed_update_for_executable(&app_exe, Some(&new_release))
            .expect_err("feedback unavailable stderr must block fallback");
        assert!(err.to_string().contains("requires 1 audit"), "{err}");

        // Missing evidence, changes in identity or policy, and dependency
        // closures cannot authorize a legacy blanket override.
        for (pointer, value) in [
            ("/current/audits", serde_json::json!([{}])),
            ("/minimum_attestations", serde_json::json!(2)),
            ("/release/warnings", serde_json::json!([{}])),
            ("/release/overmuted", serde_json::json!(true)),
            ("/current/muted", serde_json::json!(true)),
            ("/release/identity", serde_json::json!("someone/iris-chat")),
            ("/release/release_id", serde_json::json!("d".repeat(64))),
            ("/release/package/version", serde_json::json!("0.9.9")),
            ("/current/release_id", serde_json::json!("e".repeat(64))),
            ("/current/audits", serde_json::Value::Null),
            ("/release/package/dependencies", serde_json::json!([{}])),
            ("/inherit_unaudited", serde_json::json!(false)),
        ] {
            let mut denied = check.clone();
            if pointer == "/inherit_unaudited" {
                denied["inherit_unaudited"] = value;
            } else if pointer == "/release/package/dependencies" {
                denied["release"]["package"]["dependencies"] = value;
            } else {
                *denied.pointer_mut(pointer).unwrap() = value;
            }
            std::fs::write(
                &haps_bin,
                fallback_script.replace(&check.to_string(), &denied.to_string()),
            )
            .unwrap();
            let err = apply_haps_managed_update_for_executable(&app_exe, Some(&new_release))
                .expect_err(pointer);
            assert!(err.to_string().contains("requires 1 audit"), "{err}");
        }
    }
}
