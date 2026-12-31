//! Unified Haps release discovery, verification, and payload reading.
//!
//! Reads signed Haps `kind 32267` (`haps.package-head.v1`) and `kind 30078`
//! (`haps.release.v1` + optional `haps/release-meta-v1`) events directly over
//! `nostr-pubsub` and fetches public native Hashtree blocks directly through the
//! caller's `HashTree<S>` (`UpdateStore` / FIPS peers + Blossom), with seamless
//! `blobs/aa/bb/rest` fallback for legacy CHK-encrypted Haps catalogs.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use async_trait::async_trait;
use flate2::write::GzEncoder;
use flate2::{Compression, Crc};
use hashtree_core::{
    nhash_decode, sha256, to_hex, Cid, Hash, HashTree, HashTreeConfig, Store, StoreError,
};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::error::UpdateError;
use crate::manifest::{PublishedAt, UpdateAsset, UpdateManifest};
use crate::progress::{DownloadCallback, DownloadEvent};
use crate::reference::is_safe_haps_name;
use crate::target::UpdateTarget;

pub const HAPS_PACKAGE_HEAD_KIND: u16 = 32267;
pub const HAPS_RELEASE_KIND: u16 = 30078;
pub const HAPS_RELEASE_META_TAG: &str = "haps/release-meta-v1";
pub const HAPS_CID_PATH_PREFIX: &str = "haps-cid/";
pub const HAPS_FILES_PATH_PREFIX: &str = "haps-files/";
pub const HAPS_MANAGED_ENV: &str = "HAPS_MANAGED_PACKAGE";
pub const HAPS_BIN_ENV: &str = "HAPS_BIN";
pub const HAPS_RELEASE_MANIFEST_PREFIX: &str = "haps.release.v1:";

const MAX_HAPS_METADATA: u64 = 8 * 1024 * 1024;
const MAX_HAPS_BLOCK: usize = 4 * 1024 * 1024;
const MAX_HAPS_FILES: usize = 100_000;
const MAX_HAPS_RELEASE_POINTERS: usize = 64;
#[cfg(feature = "nostr-pubsub")]
const MAX_HAPS_META_TAG_BYTES: usize = 16 * 1024;
#[cfg(feature = "nostr-pubsub")]
const MAX_HAPS_ASSETS: usize = 32;
const DEFAULT_PROGRESS_CHUNK: u64 = 256 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HapsReleasePointer {
    pub id: String,
    pub cid: String,
    pub version: Version,
    pub target: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HapsPackageHead {
    pub schema: String,
    pub description: String,
    pub payload: String,
    pub card: String,
    pub releases: Vec<HapsReleasePointer>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HapsPackageSpec {
    pub name: String,
    pub version: Version,
    pub target: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub commands: BTreeMap<String, String>,
    #[serde(default)]
    pub app: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HapsReleaseData {
    pub schema: String,
    pub package: HapsPackageSpec,
    pub manifest: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HapsReleaseMeta {
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub published_at: Option<i64>,
    #[serde(default)]
    pub min_version: Option<String>,
    #[serde(default)]
    pub assets: Vec<HapsReleaseAsset>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HapsReleaseAsset {
    pub name: String,
    pub cid: String,
    pub size: u64,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub executable: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HapsFilesManifest {
    pub schema: String,
    pub files: Vec<HapsPackageFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HapsPackageFile {
    pub path: String,
    pub cid: String,
    pub size: u64,
    pub executable: bool,
}

/// Detect whether the given executable path resides inside a Haps-managed
/// versioned package slot (`.../packages/<64-hex>/<name>/<64-hex>/...`) or
/// whether `HAPS_MANAGED_PACKAGE` is set in the environment.
/// Metadata derived from an executable running inside a Haps immutable slot:
/// `<home>/packages/<publisher_hex>/<package>/<release_event_id>/...`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HapsInstallInfo {
    pub home: PathBuf,
    pub publisher_hex: String,
    pub package: String,
    pub current_release_id: String,
}

impl HapsInstallInfo {
    /// Unambiguous `<publisher_hex>/<package>` identifier accepted by `haps update`.
    #[must_use]
    pub fn package_identity(&self) -> String {
        format!("{}/{}", self.publisher_hex, self.package)
    }
}

/// Outcome returned by delegating an update to `haps update --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HapsManagedUpdateResult {
    pub package: String,
    pub version: String,
    pub tag: String,
    pub release_id: String,
    pub updated: bool,
    pub install_dir: PathBuf,
    pub app_path: Option<PathBuf>,
    pub command_paths: BTreeMap<String, PathBuf>,
}

impl HapsManagedUpdateResult {
    /// Return the updated executable path for a CLI command (or the app bundle path).
    #[must_use]
    pub fn command_path(&self, name: Option<&str>) -> Option<&Path> {
        if let Some(name) = name {
            if let Some(path) = self.command_paths.get(name) {
                return Some(path.as_path());
            }
        }
        if self.command_paths.len() == 1 {
            if let Some(path) = self.command_paths.values().next() {
                return Some(path.as_path());
            }
        }
        self.app_path.as_deref()
    }
}

/// Inspect `path` and return Haps slot metadata if it lives inside
/// `<home>/packages/<64-hex-publisher>/<package>/<64-hex-release_id>/...`.
#[must_use]
pub fn detect_haps_install(path: &Path) -> Option<HapsInstallInfo> {
    let components: Vec<Component<'_>> = path.components().collect();
    if components.len() < 6 {
        return None;
    }
    for idx in 1..components.len().saturating_sub(4) {
        let is_packages = matches!(
            components[idx],
            Component::Normal(s) if s.to_str() == Some("packages")
        );
        if !is_packages {
            continue;
        }
        let publisher = match components[idx + 1] {
            Component::Normal(s) => s.to_str()?,
            _ => continue,
        };
        let package = match components[idx + 2] {
            Component::Normal(s) => s.to_str()?,
            _ => continue,
        };
        let release_id = match components[idx + 3] {
            Component::Normal(s) => s.to_str()?,
            _ => continue,
        };
        if !is_64_lower_hex(publisher)
            || !is_safe_haps_name(package)
            || !is_64_lower_hex(release_id)
        {
            continue;
        }
        let mut home = PathBuf::new();
        for comp in &components[..idx] {
            home.push(comp.as_os_str());
        }
        if home.as_os_str().is_empty() {
            continue;
        }
        return Some(HapsInstallInfo {
            home,
            publisher_hex: publisher.to_string(),
            package: package.to_string(),
            current_release_id: release_id.to_string(),
        });
    }
    None
}

/// Inspect `std::env::current_exe()` (and its canonical path) to detect
/// whether this process is running out of a Haps immutable package slot.
#[must_use]
pub fn current_haps_install() -> Option<HapsInstallInfo> {
    let exe = std::env::current_exe().ok()?;
    detect_haps_install(&exe).or_else(|| {
        exe.canonicalize()
            .ok()
            .and_then(|p| detect_haps_install(&p))
    })
}

/// Extract the signed Haps `kind 30078` release event ID from an `UpdateCheck`,
/// suitable for passing to `haps update --release <event_id>`.
#[must_use]
pub fn haps_release_event_id(check: &crate::UpdateCheck) -> Option<&str> {
    check
        .manifest_path
        .strip_prefix(HAPS_RELEASE_MANIFEST_PREFIX)
        .filter(|id| is_64_lower_hex(id))
}

/// Locate the `haps` binary for a given Haps home, searching well-known user
/// bin locations so GUI apps launched with a minimal `PATH` still find it.
#[must_use]
pub fn find_haps_binary(home: &Path) -> PathBuf {
    if let Some(explicit) = std::env::var_os(HAPS_BIN_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    let bin_name = if cfg!(windows) { "haps.exe" } else { "haps" };
    let mut candidates = vec![home.join("bin").join(bin_name)];
    if let Some(user_home) = user_home_dir() {
        candidates.push(user_home.join(".local").join("bin").join(bin_name));
        candidates.push(user_home.join(".cargo").join("bin").join(bin_name));
        candidates.push(user_home.join(".haps").join("bin").join(bin_name));
    }
    #[cfg(unix)]
    {
        candidates.push(PathBuf::from("/opt/homebrew/bin/haps"));
        candidates.push(PathBuf::from("/usr/local/bin/haps"));
    }
    for candidate in candidates {
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(bin_name)
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Apply an update for the currently running Haps-managed executable by
/// delegating to `haps --home <home> update <publisher>/<pkg> --if-current <id> [--release <id>] --json`.
///
/// This preserves Haps' immutable package slots, symlinks, desktop launchers,
/// rollback receipts, and user trust/audit policies.
pub fn apply_haps_managed_update(
    release_id: Option<&str>,
) -> Result<HapsManagedUpdateResult, UpdateError> {
    let exe = std::env::current_exe()?;
    let resolved = if detect_haps_install(&exe).is_some() {
        exe
    } else {
        exe.canonicalize().unwrap_or(exe)
    };
    apply_haps_managed_update_for_executable(&resolved, release_id)
}

/// Same as [`apply_haps_managed_update`], using an explicit executable path.
pub fn apply_haps_managed_update_for_executable(
    executable: &Path,
    release_id: Option<&str>,
) -> Result<HapsManagedUpdateResult, UpdateError> {
    let info = detect_haps_install(executable).ok_or_else(|| {
        UpdateError::Install(format!(
            "{} is not inside a Haps package slot",
            executable.display()
        ))
    })?;
    apply_haps_managed_update_for_install(&info, release_id)
}

/// Delegate an update for an already-detected [`HapsInstallInfo`] to `haps`.
///
/// Preserves strict audit verification whenever the currently installed release
/// is audited or a hardened threshold (`minimum_attestations > 1`) is active.
/// If an older `haps` CLI rejects an unaudited target release even though the
/// currently running release was itself unaudited (and no warnings or mutes
/// apply), retries with `--allow-unaudited`.
pub fn apply_haps_managed_update_for_install(
    info: &HapsInstallInfo,
    release_id: Option<&str>,
) -> Result<HapsManagedUpdateResult, UpdateError> {
    let haps_bin = find_haps_binary(&info.home);
    let release_id = release_id.map(str::trim);
    if release_id.is_some_and(|id| !is_64_lower_hex(id)) {
        return Err(UpdateError::Install("invalid Haps release ID".into()));
    }
    let failure = |message| UpdateError::Install(format!("haps update failed: {message}"));
    let mut expected = release_id.map(str::to_owned);
    let stdout = match run_haps_update_command(&haps_bin, info, release_id, false)? {
        Ok(stdout) => stdout,
        Err(message) => {
            if !is_haps_zero_audit_error(&message) {
                return Err(failure(message));
            }
            let target = legacy_unaudited_target(&haps_bin, info, release_id)
                .ok_or_else(|| failure(message))?;
            expected = Some(target);
            run_haps_update_command(&haps_bin, info, expected.as_deref(), true)?.map_err(failure)?
        }
    };
    let result = parse_haps_update_output(info, &stdout)?;
    if result.package != info.package || expected.is_some_and(|id| id != result.release_id) {
        return Err(UpdateError::Install("unexpected Haps update result".into()));
    }
    Ok(result)
}

fn is_haps_zero_audit_error(message: &str) -> bool {
    const ZERO_AUDIT: &str = "release requires 1 audit(s) from your social graph; found 0.";
    const UNPINNED_SOURCE_PREFIX: &str = "Audit and install requires pinned source. A completed manual audit can be recorded with its provenance: ";
    message.starts_with(ZERO_AUDIT)
        || message
            .strip_prefix(UNPINNED_SOURCE_PREFIX)
            .is_some_and(|rest| rest.starts_with(ZERO_AUDIT))
}

fn run_haps_update_command(
    haps_bin: &Path,
    info: &HapsInstallInfo,
    release_id: Option<&str>,
    allow_unaudited: bool,
) -> Result<Result<String, String>, UpdateError> {
    let mut cmd = Command::new(haps_bin);
    cmd.arg("--home")
        .arg(&info.home)
        .arg("update")
        .arg(info.package_identity())
        .arg("--if-current")
        .arg(&info.current_release_id)
        .arg("--json");
    if let Some(release_id) = release_id.map(str::trim).filter(|id| is_64_lower_hex(id)) {
        cmd.arg("--release").arg(release_id);
    }
    if allow_unaudited {
        cmd.arg("--allow-unaudited");
    }
    let output = cmd.stdin(Stdio::null()).output().map_err(|err| {
        UpdateError::Install(format!(
            "failed to launch {} for Haps-managed update: {err}",
            haps_bin.display()
        ))
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let message = parse_haps_json_error(&stdout)
            .or_else(|| {
                let err = stderr.trim();
                (!err.is_empty()).then(|| err.to_string())
            })
            .or_else(|| {
                let out = stdout.trim();
                (!out.is_empty()).then(|| out.to_string())
            })
            .unwrap_or_else(|| format!("exit status {}", output.status));
        return Ok(Err(message));
    }

    Ok(Ok(stdout))
}

#[derive(Deserialize)]
struct HapsCliCheckEnvelope {
    status: String,
    current: HapsCliCheckRelease,
    release: HapsCliCheckRelease,
    minimum_attestations: usize,
    // A modern CLI already made the decision for the entire dependency plan.
    // Never override its refusal, even if the root alone would qualify.
    inherit_unaudited: Option<bool>,
}

#[derive(Deserialize)]
struct HapsCliCheckRelease {
    identity: String,
    release_id: String,
    audits: Vec<serde_json::Value>,
    warnings: Vec<serde_json::Value>,
    muted: bool,
    overmuted: bool,
    package: HapsCheckPackage,
}

#[derive(Deserialize)]
struct HapsCheckPackage {
    name: String,
    version: semver::Version,
    // Haps omits this field for a package with no dependencies.
    #[serde(default)]
    dependencies: Vec<serde_json::Value>,
}

fn legacy_unaudited_target(
    haps_bin: &Path,
    info: &HapsInstallInfo,
    release_id: Option<&str>,
) -> Option<String> {
    let mut cmd = Command::new(haps_bin);
    cmd.arg("--home")
        .arg(&info.home)
        .arg("update")
        .arg(info.package_identity())
        .arg("--check")
        .arg("--if-current")
        .arg(&info.current_release_id)
        .arg("--json");
    if let Some(release_id) = release_id.map(str::trim).filter(|id| is_64_lower_hex(id)) {
        cmd.arg("--release").arg(release_id);
    }
    let output = cmd.stdin(Stdio::null()).output().ok()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() || stderr.contains("Feedback refresh unavailable") {
        return None;
    }
    let check: HapsCliCheckEnvelope = serde_json::from_slice(&output.stdout).ok()?;
    let eligible = |r: &HapsCliCheckRelease| {
        r.identity == info.package_identity()
            && r.package.name == info.package
            && r.audits.is_empty() && r.warnings.is_empty()
            && !r.muted && !r.overmuted
            // Legacy --allow-unaudited applies to every dependency.
            && r.package.dependencies.is_empty()
    };
    (check.status == "available"
        && check.inherit_unaudited != Some(false)
        && check.minimum_attestations == 1
        && check.current.release_id == info.current_release_id
        && check.release.release_id != info.current_release_id
        && is_64_lower_hex(&check.release.release_id)
        && release_id.is_none_or(|id| id == check.release.release_id)
        && check.release.package.version > check.current.package.version
        && eligible(&check.current)
        && eligible(&check.release))
    .then_some(check.release.release_id)
}

#[derive(Deserialize)]
struct HapsCliErrorEnvelope {
    error: Option<HapsCliErrorDetail>,
}

#[derive(Deserialize)]
struct HapsCliErrorDetail {
    message: Option<String>,
}

fn parse_haps_json_error(stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    let envelope: HapsCliErrorEnvelope = serde_json::from_str(trimmed).ok()?;
    envelope
        .error
        .and_then(|err| err.message)
        .map(|msg| msg.trim().to_string())
        .filter(|msg| !msg.is_empty())
}

#[derive(Deserialize)]
struct HapsCliInstallEnvelope {
    #[serde(default)]
    status: String,
    release: HapsCliReleaseJson,
    #[serde(default)]
    install_dir: Option<PathBuf>,
    #[serde(default)]
    app_path: Option<PathBuf>,
    #[serde(default)]
    command_paths: BTreeMap<String, PathBuf>,
}

#[derive(Deserialize)]
struct HapsCliReleaseJson {
    release_id: String,
    package: HapsCliPackageJson,
}

#[derive(Deserialize)]
struct HapsCliPackageJson {
    name: String,
    version: String,
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    commands: BTreeMap<String, String>,
}

fn parse_haps_update_output(
    info: &HapsInstallInfo,
    stdout: &str,
) -> Result<HapsManagedUpdateResult, UpdateError> {
    let trimmed = stdout.trim();
    let parsed: HapsCliInstallEnvelope = serde_json::from_str(trimmed).map_err(|err| {
        UpdateError::Install(format!(
            "failed to parse `haps update --json` output: {err}"
        ))
    })?;
    if !parsed.status.is_empty() && parsed.status != "installed" && parsed.status != "current" {
        return Err(UpdateError::Install(format!(
            "unexpected `haps update --json` status: {}",
            parsed.status
        )));
    }
    let package = parsed.release.package.name;
    let version = parsed.release.package.version;
    let release_id = parsed.release.release_id;
    let tag = if version.starts_with('v') || version.starts_with('V') {
        version.clone()
    } else {
        format!("v{version}")
    };
    let install_dir = parsed.install_dir.unwrap_or_else(|| {
        info.home
            .join("packages")
            .join(&info.publisher_hex)
            .join(&package)
            .join(&release_id)
    });
    let app_path = parsed.app_path.or_else(|| {
        parsed
            .release
            .package
            .app
            .as_deref()
            .filter(|rel| validate_safe_relative_path(rel).is_ok())
            .map(|rel| install_dir.join(rel))
    });
    let mut command_paths = parsed.command_paths;
    if command_paths.is_empty() {
        for (cmd_name, rel) in &parsed.release.package.commands {
            if validate_safe_relative_path(rel).is_ok() {
                command_paths.insert(cmd_name.clone(), install_dir.join(rel));
            }
        }
    }
    let updated = release_id != info.current_release_id;
    Ok(HapsManagedUpdateResult {
        package,
        version,
        tag,
        release_id,
        updated,
        install_dir,
        app_path,
        command_paths,
    })
}

pub fn is_haps_managed_executable(path: &Path) -> bool {
    if std::env::var(HAPS_MANAGED_ENV)
        .ok()
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    detect_haps_install(path).is_some()
}

/// Check whether the currently running executable is managed by Haps.
/// Apps can use this to delegate self-updates via [`apply_haps_managed_update`]
/// instead of overwriting files inside Haps' immutable version slot.
pub fn is_haps_managed_install() -> bool {
    if std::env::var(HAPS_MANAGED_ENV)
        .ok()
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    current_haps_install().is_some()
}

fn is_64_lower_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn parse_haps_package_head(content: &str) -> Result<HapsPackageHead, UpdateError> {
    let head: HapsPackageHead = serde_json::from_str(content)?;
    if head.schema != "haps.package-head.v1" {
        return Err(UpdateError::InvalidManifest(format!(
            "unsupported Haps package head schema: {}",
            head.schema
        )));
    }
    if !head.payload.starts_with("htree://nhash") {
        return Err(UpdateError::InvalidManifest(
            "Haps package head payload must be an immutable htree://nhash reference".to_string(),
        ));
    }
    haps_payload_root(&head)?;
    Cid::parse(&head.card)
        .map_err(|e| UpdateError::InvalidManifest(format!("invalid Haps card CID: {e}")))?;
    if head.releases.is_empty() || head.releases.len() > MAX_HAPS_RELEASE_POINTERS {
        return Err(UpdateError::InvalidManifest(
            "Haps package head requires 1-64 release pointers".to_string(),
        ));
    }
    let mut coords = BTreeSet::new();
    for pointer in &head.releases {
        if !is_64_lower_hex(&pointer.id) {
            return Err(UpdateError::InvalidManifest(format!(
                "invalid Haps release event ID: {}",
                pointer.id
            )));
        }
        Cid::parse(&pointer.cid)
            .map_err(|e| UpdateError::InvalidManifest(format!("invalid Haps release CID: {e}")))?;
        if pointer.target.is_empty() || pointer.target.len() > 128 {
            return Err(UpdateError::InvalidManifest(
                "invalid Haps release target".to_string(),
            ));
        }
        if !coords.insert((&pointer.version, &pointer.target)) {
            return Err(UpdateError::InvalidManifest(
                "duplicate Haps release coordinate".to_string(),
            ));
        }
    }
    Ok(head)
}

pub fn haps_payload_root(head: &HapsPackageHead) -> Result<Cid, UpdateError> {
    let nhash = head
        .payload
        .strip_prefix("htree://")
        .ok_or_else(|| UpdateError::InvalidManifest("missing htree:// payload prefix".into()))?;
    let decoded = nhash_decode(nhash)
        .map_err(|e| UpdateError::InvalidManifest(format!("invalid payload nhash: {e}")))?;
    Ok(Cid {
        hash: decoded.hash,
        key: decoded.decrypt_key,
    })
}

pub fn parse_haps_files_manifest(bytes: &[u8]) -> Result<HapsFilesManifest, UpdateError> {
    let manifest: HapsFilesManifest = serde_json::from_slice(bytes)?;
    if manifest.schema != "haps.files.v1" {
        return Err(UpdateError::InvalidManifest(format!(
            "unsupported Haps files manifest schema: {}",
            manifest.schema
        )));
    }
    if manifest.files.is_empty() || manifest.files.len() > MAX_HAPS_FILES {
        return Err(UpdateError::InvalidManifest(
            "invalid Haps file manifest count".to_string(),
        ));
    }
    let mut seen = BTreeSet::new();
    for file in &manifest.files {
        validate_safe_relative_path(&file.path)?;
        Cid::parse(&file.cid)
            .map_err(|e| UpdateError::InvalidManifest(format!("invalid Haps file CID: {e}")))?;
        if !seen.insert(file.path.to_ascii_lowercase()) {
            return Err(UpdateError::InvalidManifest(format!(
                "duplicate Haps file path: {}",
                file.path
            )));
        }
    }
    Ok(manifest)
}

fn validate_safe_relative_path(path: &str) -> Result<(), UpdateError> {
    if path.is_empty() || path.len() > 4096 || path.starts_with('/') {
        return Err(UpdateError::InvalidManifest(format!(
            "unsafe Haps file path: {path}"
        )));
    }
    for segment in path.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.ends_with(['.', ' '])
            || segment
                .chars()
                .any(|c| c.is_control() || "\\:<>\"|?*".contains(c))
        {
            return Err(UpdateError::InvalidManifest(format!(
                "unsafe Haps file path: {path}"
            )));
        }
    }
    Ok(())
}

/// Decode Haps' `date-revision` SemVer encoding (`YYYY.M.(D*100+N)`) back into
/// a calendar display tag (`vYYYY.M.D` or `vYYYY.M.D.N`) when no explicit
/// `haps/release-meta-v1` tag is attached.
pub fn decode_haps_date_version(version: &Version) -> Option<String> {
    if (2000..=9999).contains(&version.major)
        && (1..=12).contains(&version.minor)
        && (100..=3199).contains(&version.patch)
        && version.pre.is_empty()
        && version.build.is_empty()
    {
        let day = version.patch / 100;
        let rev = version.patch % 100;
        if (1..=31).contains(&day) {
            return Some(if rev == 0 {
                format!("v{}.{}.{}", version.major, version.minor, day)
            } else {
                format!("v{}.{}.{}.{}", version.major, version.minor, day, rev)
            });
        }
    }
    None
}

/// Select the newest pointer from a `HapsPackageHead` matching `target`.
/// Prefers stable releases unless only prereleases exist for `target`.
pub fn select_haps_pointer<'a>(
    head: &'a HapsPackageHead,
    target: &UpdateTarget,
) -> Option<&'a HapsReleasePointer> {
    let mut matching: Vec<&HapsReleasePointer> = head
        .releases
        .iter()
        .filter(|pointer| target.matches(&pointer.target))
        .collect();
    if matching.is_empty() {
        return None;
    }
    matching.sort_by(|a, b| a.version.cmp(&b.version).then_with(|| a.id.cmp(&b.id)));
    matching
        .iter()
        .rev()
        .find(|pointer| pointer.version.pre.is_empty())
        .copied()
        .or_else(|| matching.last().copied())
}

/// Build an [`UpdateManifest`] from a verified Haps release and optional
/// `haps/release-meta-v1` extension so existing `hashtree-updater` selection and
/// download pipelines work identically across Haps and legacy releases.
pub fn build_manifest_from_haps_release(
    release: &HapsReleaseData,
    meta: Option<&HapsReleaseMeta>,
    requested_target: &UpdateTarget,
) -> Result<UpdateManifest, UpdateError> {
    let pkg = &release.package;
    let display_tag = meta
        .and_then(|m| m.tag.clone())
        .filter(|t| !t.trim().is_empty())
        .or_else(|| decode_haps_date_version(&pkg.version))
        .unwrap_or_else(|| format!("v{}", pkg.version));
    let effective_version = display_tag
        .strip_prefix('v')
        .unwrap_or(&display_tag)
        .to_string();

    let mut assets = Vec::new();
    let mut seen_names = BTreeSet::new();

    // 1. Attached single-file OS installers or archives from haps/release-meta-v1.
    if let Some(meta) = meta {
        for item in &meta.assets {
            let targets = if item.targets.is_empty() {
                vec![pkg.target.clone()]
            } else {
                item.targets.clone()
            };
            let update_asset = UpdateAsset {
                name: item.name.clone(),
                path: format!("{HAPS_CID_PATH_PREFIX}{}", item.cid),
                target: None,
                targets,
                kind: item.kind.clone(),
                executable: item.executable.clone(),
            };
            update_asset.validate()?;
            seen_names.insert(update_asset.name.to_ascii_lowercase());
            assets.push(update_asset);
        }
    }

    // 2. Synthesize unpacked payload asset from haps.files.v1 so pure Haps
    // releases work without uploading duplicate .app.tar.gz or CLI tarballs.
    let manifest_path = format!("{HAPS_FILES_PATH_PREFIX}{}", release.manifest);
    if let Some(app_bundle) = pkg.app.as_deref() {
        let arch = if pkg.target.starts_with("aarch64-") {
            "arm64"
        } else if pkg.target.starts_with("x86_64-") {
            "x64"
        } else {
            "universal"
        };
        let has_app_bundle = assets
            .iter()
            .any(|a| a.name.to_ascii_lowercase().ends_with(".app.tar.gz"));
        if !has_app_bundle {
            let synth_name = format!("{}-{display_tag}-macos-{arch}.app.tar.gz", pkg.name);
            if seen_names.insert(synth_name.to_ascii_lowercase()) {
                assets.push(UpdateAsset {
                    name: synth_name,
                    path: manifest_path.clone(),
                    target: Some(pkg.target.clone()),
                    targets: Vec::new(),
                    kind: Some("app-bundle".to_string()),
                    executable: Some(app_bundle.to_string()),
                });
            }
        }
    } else if !pkg.commands.is_empty() {
        let is_windows = pkg.target.contains("windows");
        let ext = if is_windows { ".zip" } else { ".tar.gz" };
        let has_cli_archive = assets.iter().any(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower.starts_with(&format!("{}-", pkg.name.to_ascii_lowercase()))
                && lower.ends_with(ext)
        });
        if !has_cli_archive {
            let archive_target = if requested_target.matches(&pkg.target) {
                requested_target.as_str()
            } else {
                pkg.target.as_str()
            };
            let synth_name = format!("{}-{display_tag}-{archive_target}{ext}", pkg.name);
            if seen_names.insert(synth_name.to_ascii_lowercase()) {
                let executable = pkg
                    .commands
                    .get(&pkg.name)
                    .or_else(|| pkg.commands.values().next())
                    .cloned();
                let kind = if is_windows {
                    "archive"
                } else {
                    "binary-archive"
                };
                assets.push(UpdateAsset {
                    name: synth_name,
                    path: manifest_path,
                    target: Some(pkg.target.clone()),
                    targets: Vec::new(),
                    kind: Some(kind.to_string()),
                    executable,
                });
            }
        }
    }

    let manifest = UpdateManifest {
        schema: Some("haps.release.v1".to_string()),
        app: pkg.name.clone(),
        version: effective_version,
        channel: meta.and_then(|m| m.channel.clone()),
        notes: meta.and_then(|m| m.notes.clone()),
        published_at: meta
            .and_then(|m| m.published_at)
            .map(PublishedAt::UnixSeconds),
        min_version: meta.and_then(|m| m.min_version.clone()),
        assets,
        tag: Some(display_tag),
        title: None,
    };
    manifest.validate()?;
    Ok(manifest)
}

/// Store adapter that reads native public blocks directly when `payload_root`
/// is unencrypted, and transparently resolves `blobs/aa/bb/rest` inside
/// `payload_root` for legacy CHK-encrypted Haps catalogs.
pub(crate) struct HapsPayloadStore<S: Store> {
    store: Arc<S>,
    payload_root: Cid,
}

impl<S: Store> HapsPayloadStore<S> {
    pub(crate) fn new(store: Arc<S>, payload_root: Cid) -> Self {
        Self {
            store,
            payload_root,
        }
    }

    pub(crate) fn tree(self: Arc<Self>) -> HashTree<Self> {
        HashTree::new(HashTreeConfig::new(self).public())
    }
}

#[async_trait]
impl<S: Store> Store for HapsPayloadStore<S> {
    async fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if self.payload_root.key.is_none() {
            if let Ok(Some(bytes)) = self.store.get(hash).await {
                if bytes.len() <= MAX_HAPS_BLOCK && sha256(&bytes) == *hash {
                    return Ok(Some(bytes));
                }
            }
        }
        let hex = to_hex(hash);
        let rel = format!("blobs/{}/{}/{}", &hex[..2], &hex[2..4], &hex[4..]);
        let outer = HashTree::new(HashTreeConfig::new(self.store.clone()).public());
        let entry = match outer
            .resolve_path(&self.payload_root, &rel)
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?
        {
            Some(cid) => cid,
            None => return Ok(None),
        };
        if entry.key.is_none() && entry.hash == *hash {
            if let Some(bytes) = self.store.get(hash).await? {
                if bytes.len() <= MAX_HAPS_BLOCK && sha256(&bytes) == *hash {
                    return Ok(Some(bytes));
                }
            }
        }
        let data = match outer
            .get(&entry, Some(MAX_HAPS_BLOCK as u64))
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?
        {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        if data.len() > MAX_HAPS_BLOCK || sha256(&data) != *hash {
            return Err(StoreError::Other(
                "Haps payload block hash mismatch or oversized".to_string(),
            ));
        }
        Ok(Some(data))
    }

    async fn has(&self, hash: &Hash) -> Result<bool, StoreError> {
        Ok(self.get(hash).await?.is_some())
    }

    async fn put(&self, _hash: Hash, _data: Vec<u8>) -> Result<bool, StoreError> {
        Err(StoreError::Other("Haps payload store is read-only".into()))
    }

    async fn delete(&self, _hash: &Hash) -> Result<bool, StoreError> {
        Err(StoreError::Other("Haps payload store is read-only".into()))
    }
}

#[cfg(feature = "nostr-pubsub")]
pub(crate) async fn read_haps_blob<S: Store>(
    store: Arc<S>,
    payload_root: &Cid,
    cid: &Cid,
    max_size: Option<u64>,
) -> Result<Option<Vec<u8>>, UpdateError> {
    let payload_tree = Arc::new(HapsPayloadStore::new(store, payload_root.clone())).tree();
    Ok(payload_tree.get(cid, max_size).await?)
}

pub(crate) async fn download_haps_cid<S: Store>(
    store: Arc<S>,
    payload_root: &Cid,
    cid: &Cid,
    max_size: Option<u64>,
    progress_chunk: Option<u64>,
    on_event: &Option<DownloadCallback>,
) -> Result<Vec<u8>, UpdateError> {
    let payload_tree = Arc::new(HapsPayloadStore::new(store, payload_root.clone())).tree();
    let total = payload_tree.get_size_cid(cid).await.ok();
    if let (Some(limit), Some(size)) = (max_size, total) {
        if size > limit {
            return Err(UpdateError::Install(format!(
                "asset size {size} exceeds max_size {limit}"
            )));
        }
    }
    emit(
        on_event,
        DownloadEvent::Started {
            content_length: total,
        },
    );
    let bytes = match total {
        Some(size) if size > 0 => {
            let chunk = progress_chunk.unwrap_or(DEFAULT_PROGRESS_CHUNK).max(1);
            let mut buf = Vec::with_capacity(size.min(64 * 1024 * 1024) as usize);
            let mut offset = 0u64;
            while offset < size {
                let end = (offset + chunk).min(size);
                let part = payload_tree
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
            buf
        }
        _ => {
            let bytes = payload_tree
                .get(cid, max_size)
                .await?
                .ok_or_else(|| UpdateError::AssetPathNotFound(cid.to_string()))?;
            emit(
                on_event,
                DownloadEvent::Progress {
                    chunk_len: bytes.len() as u64,
                    downloaded: bytes.len() as u64,
                },
            );
            bytes
        }
    };
    emit(
        on_event,
        DownloadEvent::Finished {
            total: bytes.len() as u64,
        },
    );
    Ok(bytes)
}

/// Download all verified files declared in a `haps.files.v1` manifest and pack
/// them into an in-memory `.tar.gz` or `.zip` matching `asset_name`, so callers
/// expecting an archive path receive exact verified bytes with chunk-level
/// deduplication on the wire and zero server-side duplicate archive upload.
pub(crate) async fn download_haps_files_as_archive<S: Store>(
    store: Arc<S>,
    payload_root: &Cid,
    manifest_cid: &Cid,
    asset_name: &str,
    max_size: Option<u64>,
    on_event: &Option<DownloadCallback>,
) -> Result<Vec<u8>, UpdateError> {
    let payload_tree = Arc::new(HapsPayloadStore::new(store, payload_root.clone())).tree();
    let manifest_bytes = payload_tree
        .get(manifest_cid, Some(MAX_HAPS_METADATA))
        .await?
        .ok_or_else(|| UpdateError::ManifestNotFound(manifest_cid.to_string()))?;
    let manifest = parse_haps_files_manifest(&manifest_bytes)?;
    let total: u64 = manifest
        .files
        .iter()
        .try_fold(0u64, |acc, f| acc.checked_add(f.size))
        .ok_or_else(|| UpdateError::InvalidManifest("Haps manifest size overflow".to_string()))?;
    if let Some(limit) = max_size {
        if total > limit {
            return Err(UpdateError::Install(format!(
                "package files size {total} exceeds max_size {limit}"
            )));
        }
    }
    emit(
        on_event,
        DownloadEvent::Started {
            content_length: Some(total),
        },
    );

    let mut fetched = Vec::with_capacity(manifest.files.len());
    let mut downloaded = 0u64;
    for file in &manifest.files {
        let file_cid = Cid::parse(&file.cid)
            .map_err(|e| UpdateError::InvalidManifest(format!("invalid file CID: {e}")))?;
        let bytes = if file.size == 0 {
            Vec::new()
        } else {
            payload_tree
                .get(&file_cid, Some(file.size))
                .await?
                .ok_or_else(|| UpdateError::AssetPathNotFound(file.path.clone()))?
        };
        if bytes.len() as u64 != file.size {
            return Err(UpdateError::Install(format!(
                "file {} length {} did not match signed size {}",
                file.path,
                bytes.len(),
                file.size
            )));
        }
        downloaded = downloaded.saturating_add(file.size);
        emit(
            on_event,
            DownloadEvent::Progress {
                chunk_len: file.size,
                downloaded,
            },
        );
        fetched.push((file.path.clone(), file.executable, bytes));
    }

    let archive_bytes = if asset_name.to_ascii_lowercase().ends_with(".zip") {
        build_stored_zip(&fetched)?
    } else {
        build_tar_gz(&fetched)?
    };
    emit(
        on_event,
        DownloadEvent::Finished {
            total: archive_bytes.len() as u64,
        },
    );
    Ok(archive_bytes)
}

/// Materialize all verified files from a `haps.files.v1` manifest directly into
/// `destination_dir` with zero archive packing overhead.
pub(crate) async fn materialize_haps_files<S: Store>(
    store: Arc<S>,
    payload_root: &Cid,
    manifest_cid: &Cid,
    destination_dir: &Path,
    max_size: Option<u64>,
    on_event: &Option<DownloadCallback>,
) -> Result<HapsFilesManifest, UpdateError> {
    let payload_tree = Arc::new(HapsPayloadStore::new(store, payload_root.clone())).tree();
    let manifest_bytes = payload_tree
        .get(manifest_cid, Some(MAX_HAPS_METADATA))
        .await?
        .ok_or_else(|| UpdateError::ManifestNotFound(manifest_cid.to_string()))?;
    let manifest = parse_haps_files_manifest(&manifest_bytes)?;
    let total: u64 = manifest
        .files
        .iter()
        .try_fold(0u64, |acc, f| acc.checked_add(f.size))
        .ok_or_else(|| UpdateError::InvalidManifest("Haps manifest size overflow".to_string()))?;
    if let Some(limit) = max_size {
        if total > limit {
            return Err(UpdateError::Install(format!(
                "package files size {total} exceeds max_size {limit}"
            )));
        }
    }
    std::fs::create_dir_all(destination_dir)?;
    emit(
        on_event,
        DownloadEvent::Started {
            content_length: Some(total),
        },
    );
    let mut downloaded = 0u64;
    for file in &manifest.files {
        let file_cid = Cid::parse(&file.cid)
            .map_err(|e| UpdateError::InvalidManifest(format!("invalid file CID: {e}")))?;
        let bytes = if file.size == 0 {
            Vec::new()
        } else {
            payload_tree
                .get(&file_cid, Some(file.size))
                .await?
                .ok_or_else(|| UpdateError::AssetPathNotFound(file.path.clone()))?
        };
        if bytes.len() as u64 != file.size {
            return Err(UpdateError::Install(format!(
                "file {} length {} did not match signed size {}",
                file.path,
                bytes.len(),
                file.size
            )));
        }
        let target = destination_dir.join(&file.path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        out.write_all(&bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if file.executable { 0o755 } else { 0o644 };
            out.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        downloaded = downloaded.saturating_add(file.size);
        emit(
            on_event,
            DownloadEvent::Progress {
                chunk_len: file.size,
                downloaded,
            },
        );
    }
    emit(on_event, DownloadEvent::Finished { total: downloaded });
    Ok(manifest)
}

fn build_tar_gz(files: &[(String, bool, Vec<u8>)]) -> Result<Vec<u8>, UpdateError> {
    let encoder = GzEncoder::new(Vec::new(), Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for (path, executable, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(if *executable { 0o755 } else { 0o644 });
        header.set_mtime(0);
        header.set_cksum();
        builder
            .append_data(&mut header, path, bytes.as_slice())
            .map_err(|e| UpdateError::Install(format!("failed to assemble tar entry: {e}")))?;
    }
    let encoder = builder
        .into_inner()
        .map_err(|e| UpdateError::Install(format!("failed to finalize tar archive: {e}")))?;
    encoder
        .finish()
        .map_err(|e| UpdateError::Install(format!("failed to finalize gzip stream: {e}")))
}

/// Assemble a standard store-mode ZIP archive in memory (no extra crate deps).
fn build_stored_zip(files: &[(String, bool, Vec<u8>)]) -> Result<Vec<u8>, UpdateError> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (path, executable, bytes) in files {
        let name = path.as_bytes();
        let name_len = u16::try_from(name.len())
            .map_err(|_| UpdateError::Install("zip entry path too long".to_string()))?;
        let size = u32::try_from(bytes.len())
            .map_err(|_| UpdateError::Install("zip entry exceeds 4 GiB".to_string()))?;
        let offset = u32::try_from(out.len())
            .map_err(|_| UpdateError::Install("zip archive exceeds 4 GiB".to_string()))?;
        let mut crc = Crc::new();
        crc.update(bytes);
        let checksum = crc.sum();

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        out.extend_from_slice(&0u16.to_le_bytes()); // store method
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name);
        out.extend_from_slice(bytes);

        // Central directory header
        let unix_mode: u32 = if *executable { 0o100755 } else { 0o100644 };
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // unix + v2.0
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&checksum.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk number
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        central.extend_from_slice(&(unix_mode << 16).to_le_bytes()); // external attr
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let cd_offset = u32::try_from(out.len())
        .map_err(|_| UpdateError::Install("zip central directory offset overflow".to_string()))?;
    let cd_size = u32::try_from(central.len())
        .map_err(|_| UpdateError::Install("zip central directory size overflow".to_string()))?;
    let count = u16::try_from(files.len())
        .map_err(|_| UpdateError::Install("too many zip entries".to_string()))?;
    out.extend_from_slice(&central);
    // End of central directory record
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

fn emit(cb: &Option<DownloadCallback>, event: DownloadEvent) {
    if let Some(cb) = cb {
        cb(event);
    }
}

#[cfg(feature = "nostr-pubsub")]
mod nostr_support {
    use super::*;
    use crate::manifest::parse_version;
    use hashtree_resolver::Event;
    use nostr::{FromBech32, Kind, PublicKey};
    use nostr_pubsub::{Filter, VerifiedEvent};

    use crate::reference::HAPS_TREE_PREFIX;

    pub fn is_haps_resolver_key(key: &str) -> bool {
        key.split_once('/')
            .map(|(_, rest)| rest.starts_with(HAPS_TREE_PREFIX))
            .unwrap_or(false)
    }

    pub fn event_resolver_key(event: &Event) -> Result<String, UpdateError> {
        use nostr::ToBech32;
        let identifier = event
            .tags
            .iter()
            .find_map(|tag| {
                let values = tag.as_slice();
                (values.first().is_some_and(|name| name == "d"))
                    .then(|| values.get(1))
                    .flatten()
            })
            .ok_or_else(|| UpdateError::InvalidManifest("event has no d identifier".into()))?;
        let npub = event
            .pubkey
            .to_bech32()
            .map_err(|e| UpdateError::InvalidReference(e.to_string()))?;
        Ok(if event.kind == Kind::Custom(HAPS_PACKAGE_HEAD_KIND) {
            format!("{npub}/{HAPS_TREE_PREFIX}{identifier}")
        } else {
            format!("{npub}/{identifier}")
        })
    }

    pub fn parse_haps_resolver_key(key: &str) -> Result<(PublicKey, String), UpdateError> {
        let (npub, rest) = key.split_once('/').ok_or_else(|| {
            UpdateError::InvalidReference(format!("invalid Haps resolver key: {key}"))
        })?;
        let package = rest.strip_prefix(HAPS_TREE_PREFIX).ok_or_else(|| {
            UpdateError::InvalidReference(format!("not a Haps resolver key: {key}"))
        })?;
        if !is_safe_haps_name(package) {
            return Err(UpdateError::InvalidReference(format!(
                "invalid Haps package name: {package}"
            )));
        }
        let pubkey = PublicKey::from_bech32(npub)
            .or_else(|_| PublicKey::from_hex(npub))
            .map_err(|e| UpdateError::InvalidReference(format!("invalid publisher key: {e}")))?;
        Ok((pubkey, package.to_string()))
    }

    pub fn haps_filter_for_key(key: &str) -> Result<Filter, UpdateError> {
        let (pubkey, package) = parse_haps_resolver_key(key)?;
        Ok(Filter::new()
            .author(pubkey)
            .kind(Kind::Custom(HAPS_PACKAGE_HEAD_KIND))
            .identifier(package))
    }

    fn single_tag_value<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
        let mut iter = event
            .tags
            .iter()
            .filter(|t| t.as_slice().first().map(String::as_str) == Some(name));
        let first = iter.next()?;
        if iter.next().is_some() || first.as_slice().len() != 2 {
            return None;
        }
        Some(first.as_slice()[1].as_str())
    }

    pub fn verify_haps_package_head_event(
        event: &Event,
        expected_key: &str,
    ) -> Result<HapsPackageHead, UpdateError> {
        let (expected_pubkey, expected_package) = parse_haps_resolver_key(expected_key)?;
        if event.kind != Kind::Custom(HAPS_PACKAGE_HEAD_KIND) {
            return Err(UpdateError::InvalidManifest(
                "unexpected event kind for Haps package head".to_string(),
            ));
        }
        if event.pubkey != expected_pubkey {
            return Err(UpdateError::InvalidManifest(
                "Haps package head pubkey mismatch".to_string(),
            ));
        }
        if single_tag_value(event, "d") != Some(expected_package.as_str()) {
            return Err(UpdateError::InvalidManifest(
                "Haps package head identifier mismatch".to_string(),
            ));
        }
        if single_tag_value(event, "haps_head") != Some("1") {
            return Err(UpdateError::InvalidManifest(
                "missing or unsupported haps_head tag".to_string(),
            ));
        }
        parse_haps_package_head(&event.content)
    }

    pub fn parse_release_meta_tag(event: &Event) -> Result<Option<HapsReleaseMeta>, UpdateError> {
        let matching: Vec<_> = event
            .tags
            .iter()
            .filter(|t| t.as_slice().first().map(String::as_str) == Some(HAPS_RELEASE_META_TAG))
            .collect();
        if matching.len() > 1 {
            return Err(UpdateError::InvalidManifest(
                "duplicate haps/release-meta-v1 tag".to_string(),
            ));
        }
        let Some(tag) = matching.first() else {
            return Ok(None);
        };
        let fields = tag.as_slice();
        if fields.len() != 2 || fields[1].len() > MAX_HAPS_META_TAG_BYTES {
            return Err(UpdateError::InvalidManifest(
                "malformed haps/release-meta-v1 tag".to_string(),
            ));
        }
        let meta: HapsReleaseMeta = serde_json::from_str(&fields[1])?;
        if meta.assets.len() > MAX_HAPS_ASSETS {
            return Err(UpdateError::InvalidManifest(
                "too many haps/release-meta-v1 assets".to_string(),
            ));
        }
        if let Some(ref version_tag) = meta.tag {
            parse_version(version_tag)?;
        }
        if let Some(ref min_ver) = meta.min_version {
            parse_version(min_ver)?;
        }
        for asset in &meta.assets {
            Cid::parse(&asset.cid).map_err(|e| {
                UpdateError::InvalidManifest(format!("invalid release asset CID: {e}"))
            })?;
        }
        Ok(Some(meta))
    }

    pub fn verify_haps_release_event(
        event: Event,
        expected_pubkey: &PublicKey,
        expected_package: &str,
        pointer: &HapsReleasePointer,
    ) -> Result<(HapsReleaseData, Option<HapsReleaseMeta>), UpdateError> {
        let verified = VerifiedEvent::try_from(event)
            .map_err(|e| UpdateError::InvalidManifest(format!("invalid release signature: {e}")))?;
        let event = verified.as_event();
        if event.kind != Kind::Custom(HAPS_RELEASE_KIND) {
            return Err(UpdateError::InvalidManifest(
                "unexpected event kind for Haps release".to_string(),
            ));
        }
        if event.id.to_hex() != pointer.id {
            return Err(UpdateError::InvalidManifest(
                "Haps release event ID does not match package head pointer".to_string(),
            ));
        }
        if event.pubkey != *expected_pubkey {
            return Err(UpdateError::InvalidManifest(
                "Haps release publisher does not match package head".to_string(),
            ));
        }
        let data: HapsReleaseData = serde_json::from_str(&event.content)?;
        if data.schema != "haps.release.v1" {
            return Err(UpdateError::InvalidManifest(format!(
                "unsupported Haps release schema: {}",
                data.schema
            )));
        }
        if data.package.name != expected_package
            || data.package.version != pointer.version
            || data.package.target != pointer.target
        {
            return Err(UpdateError::InvalidManifest(
                "Haps release metadata disagrees with package head pointer".to_string(),
            ));
        }
        let expected_d = format!(
            "haps/release/{}/{}/{}",
            data.package.name, data.package.version, data.package.target
        );
        if single_tag_value(event, "d") != Some(expected_d.as_str()) {
            return Err(UpdateError::InvalidManifest(
                "Haps release d tag does not match package coordinate".to_string(),
            ));
        }
        Cid::parse(&data.manifest).map_err(|e| {
            UpdateError::InvalidManifest(format!("invalid Haps release manifest CID: {e}"))
        })?;
        let meta = parse_release_meta_tag(event)?;
        Ok((data, meta))
    }
}

#[cfg(feature = "nostr-pubsub")]
pub use nostr_support::{event_resolver_key, is_haps_resolver_key};
#[cfg(feature = "nostr-pubsub")]
pub(crate) use nostr_support::{
    haps_filter_for_key, parse_haps_resolver_key, verify_haps_package_head_event,
    verify_haps_release_event,
};
