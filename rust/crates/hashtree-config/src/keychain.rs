//! Opt-in OS keychain and one-shot secret-file helpers shared by `htree` and
//! `git-remote-htree`.
//!
//! Normal CLI usage stays file-based (`~/.hashtree/keys`) and never queries the
//! OS keychain unless an identity explicitly opts into `keychain:<npub>` or the
//! caller invokes an explicit keychain command.

use anyhow::{bail, ensure, Context, Result};
use std::path::Path;
use zeroize::Zeroizing;

/// Shared OS keychain service name used by Nostr tools (matching `ngit`).
pub const KEYCHAIN_SERVICE: &str = "nostr";
/// Prefix used in `~/.hashtree/keys` to reference an opt-in OS keychain entry.
pub const KEYCHAIN_PREFIX: &str = "keychain:";
/// Environment variable pointing to a one-shot file containing an `nsec1...` or 64-hex secret.
pub const NSEC_FILE_ENV: &str = "HTREE_NSEC_FILE";

const MAX_NSEC_FILE_BYTES: u64 = 4096;

#[cfg(any(test, debug_assertions))]
const TEST_KEYCHAIN_FILE_ENV: &str = "HTREE_KEYCHAIN_FILE";

/// Returns the `<npub>` portion of a `keychain:<npub>` reference, if present.
pub fn parse_keychain_ref(raw: &str) -> Option<&str> {
    raw.strip_prefix(KEYCHAIN_PREFIX)
        .filter(|npub| npub.starts_with("npub1") && npub.len() > 10)
}

/// Reads a single Nostr secret (`nsec1...` or 64-char hex) from a regular file.
pub fn read_nsec_file(path: &Path) -> Result<Zeroizing<String>> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("Failed to inspect secret file {}", path.display()))?;
    ensure!(
        meta.is_file(),
        "Secret file {} must be a regular file",
        path.display()
    );
    ensure!(
        meta.len() <= MAX_NSEC_FILE_BYTES,
        "Secret file {} exceeds maximum size ({MAX_NSEC_FILE_BYTES} bytes)",
        path.display()
    );
    let raw = Zeroizing::new(
        std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read secret file {}", path.display()))?,
    );
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && !trimmed.contains('\n') && !trimmed.contains('\r'),
        "Secret file {} must contain a single Nostr secret key",
        path.display()
    );
    Ok(Zeroizing::new(trimmed.to_string()))
}

/// Reads a one-shot secret from `HTREE_NSEC_FILE` when set and non-empty.
pub fn read_env_nsec_file() -> Result<Option<Zeroizing<String>>> {
    let Some(path) = std::env::var_os(NSEC_FILE_ENV).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    read_nsec_file(Path::new(&path)).map(Some)
}

fn validate_bech32_token(value: &str, prefix: &str, label: &str) -> Result<()> {
    ensure!(
        value.starts_with(prefix)
            && value.len() > prefix.len() + 6
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
        "Invalid {label} token"
    );
    Ok(())
}

/// Looks up `npub` in the OS keychain under service `"nostr"`.
///
/// Only call this when the user explicitly opted into a `keychain:<npub>`
/// identity or ran an explicit keychain subcommand.
pub fn keychain_get(npub: &str) -> Result<Option<Zeroizing<String>>> {
    validate_bech32_token(npub, "npub1", "npub")?;

    #[cfg(any(test, debug_assertions))]
    if let Some(file) = std::env::var_os(TEST_KEYCHAIN_FILE_ENV).filter(|v| !v.is_empty()) {
        return file_keychain_get(Path::new(&file), npub);
    }

    os_keychain_get(npub)
}

/// Stores `nsec` in the OS keychain under service `"nostr"` and account `npub`.
pub fn keychain_set(npub: &str, nsec: &str) -> Result<()> {
    validate_bech32_token(npub, "npub1", "npub")?;
    validate_bech32_token(nsec, "nsec1", "nsec")?;

    #[cfg(any(test, debug_assertions))]
    if let Some(file) = std::env::var_os(TEST_KEYCHAIN_FILE_ENV).filter(|v| !v.is_empty()) {
        return file_keychain_set(Path::new(&file), npub, nsec);
    }

    os_keychain_set(npub, nsec)
}

#[cfg(any(test, debug_assertions))]
fn file_keychain_get(path: &Path, npub: &str) -> Result<Option<Zeroizing<String>>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => Zeroizing::new(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("Failed to read test keychain store"),
    };
    let map: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&content).context("Invalid test keychain store JSON")?;
    let key = format!("{KEYCHAIN_SERVICE}/{npub}");
    Ok(map.get(&key).cloned().map(Zeroizing::new))
}

#[cfg(any(test, debug_assertions))]
fn file_keychain_set(path: &Path, npub: &str, nsec: &str) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut map: std::collections::BTreeMap<String, String> = match std::fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(e) => return Err(e).context("Failed to read test keychain store"),
    };
    map.insert(format!("{KEYCHAIN_SERVICE}/{npub}"), nsec.to_string());
    let serialized = Zeroizing::new(serde_json::to_string_pretty(&map)?);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(serialized.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn os_keychain_get(npub: &str) -> Result<Option<Zeroizing<String>>> {
    let output = std::process::Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            npub,
            "-w",
        ])
        .output()
        .context("Failed to invoke macOS security keychain CLI")?;
    if output.status.success() {
        let value = Zeroizing::new(
            String::from_utf8(output.stdout)
                .context("Keychain entry is not valid UTF-8")?
                .trim()
                .to_string(),
        );
        if value.is_empty() {
            return Ok(None);
        }
        return Ok(Some(value));
    }
    if output.status.code() == Some(44) {
        return Ok(None);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("could not be found") {
        return Ok(None);
    }
    bail!("macOS Keychain lookup failed for {npub}: {}", stderr.trim())
}

#[cfg(target_os = "macos")]
fn os_keychain_set(npub: &str, nsec: &str) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;

    // Pass the secret over stdin via `security -i` so it never appears in argv/ps.
    let mut child = std::process::Command::new("/usr/bin/security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to invoke macOS security keychain CLI")?;
    {
        let mut stdin = child
            .stdin
            .take()
            .context("Failed to open stdin for macOS security CLI")?;
        let line = Zeroizing::new(format!(
            "add-generic-password -U -s {KEYCHAIN_SERVICE} -a {npub} -w {nsec}\n"
        ));
        stdin.write_all(line.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("macOS Keychain write failed for {npub}: {}", stderr.trim());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn os_keychain_get(npub: &str) -> Result<Option<Zeroizing<String>>> {
    let output = std::process::Command::new("secret-tool")
        .args(["lookup", "service", KEYCHAIN_SERVICE, "username", npub])
        .output()
        .context(
            "Failed to invoke Linux secret-tool (install libsecret-tools or use file storage)",
        )?;
    if output.status.success() {
        let value = Zeroizing::new(
            String::from_utf8(output.stdout)
                .context("Keychain entry is not valid UTF-8")?
                .trim()
                .to_string(),
        );
        if value.is_empty() {
            return Ok(None);
        }
        return Ok(Some(value));
    }
    if output.status.code() == Some(1) && output.stderr.is_empty() {
        return Ok(None);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    bail!("Secret Service lookup failed for {npub}: {}", stderr.trim())
}

#[cfg(target_os = "linux")]
fn os_keychain_set(npub: &str, nsec: &str) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;

    let label = format!("{KEYCHAIN_SERVICE} ({npub})");
    let mut child = std::process::Command::new("secret-tool")
        .args([
            "store",
            "--label",
            &label,
            "service",
            KEYCHAIN_SERVICE,
            "username",
            npub,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context(
            "Failed to invoke Linux secret-tool (install libsecret-tools or use file storage)",
        )?;
    {
        let mut stdin = child
            .stdin
            .take()
            .context("Failed to open stdin for secret-tool")?;
        stdin.write_all(nsec.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Secret Service write failed for {npub}: {}", stderr.trim());
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn os_keychain_get(_npub: &str) -> Result<Option<Zeroizing<String>>> {
    bail!("OS keychain backend is not supported on this platform; use ~/.hashtree/keys or --nsec-file")
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn os_keychain_set(_npub: &str, _nsec: &str) -> Result<()> {
    bail!("OS keychain backend is not supported on this platform; use ~/.hashtree/keys or --nsec-file")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parses_keychain_refs_strictly() {
        let npub = "npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm";
        assert_eq!(parse_keychain_ref(&format!("keychain:{npub}")), Some(npub));
        assert_eq!(parse_keychain_ref(npub), None);
        assert_eq!(parse_keychain_ref("keychain:short"), None);
        assert_eq!(parse_keychain_ref("nsec1abc"), None);
    }

    #[test]
    fn reads_and_validates_nsec_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.nsec");
        std::fs::write(&path, "  nsec1testkeyvalue1234567890  \n").unwrap();
        assert_eq!(
            read_nsec_file(&path).unwrap().as_str(),
            "nsec1testkeyvalue1234567890"
        );

        let multiline = dir.path().join("multi.nsec");
        std::fs::write(&multiline, "nsec1one\nnsec1two\n").unwrap();
        assert!(read_nsec_file(&multiline).is_err());

        let empty = dir.path().join("empty.nsec");
        std::fs::write(&empty, "   \n").unwrap();
        assert!(read_nsec_file(&empty).is_err());
    }

    #[test]
    fn file_override_keychain_roundtrip_never_touches_os_keychain() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("keychain.json");
        std::env::set_var(TEST_KEYCHAIN_FILE_ENV, &store_path);

        let npub = "npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm";
        let nsec = "nsec1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqs5z7s7e";
        assert_eq!(keychain_get(npub).unwrap().map(|v| v.to_string()), None);
        keychain_set(npub, nsec).unwrap();
        assert_eq!(
            keychain_get(npub).unwrap().map(|v| v.to_string()),
            Some(nsec.to_string())
        );

        std::env::remove_var(TEST_KEYCHAIN_FILE_ENV);
    }
}
