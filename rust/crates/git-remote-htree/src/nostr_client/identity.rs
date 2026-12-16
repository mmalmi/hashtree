use anyhow::{ensure, Context, Result};
use nostr_sdk::prelude::{Keys, PublicKey, SecretKey, ToBech32};
use tracing::info;
use zeroize::Zeroizing;

/// A stored key with optional petname
#[derive(Debug, Clone)]
pub struct StoredKey {
    /// Secret key in hex format, when this identity can sign
    pub secret_hex: Option<String>,
    /// Public key in hex format
    pub pubkey_hex: String,
    /// Optional petname (e.g., "default", "work")
    pub petname: Option<String>,
}

/// Identities grouped by their source file.
#[derive(Debug, Clone, Default)]
pub struct StoredKeyLists {
    /// Identities loaded from `~/.hashtree/keys`.
    pub keys_file_entries: Vec<StoredKey>,
    /// Public read-only identities loaded from `~/.hashtree/aliases`.
    pub alias_file_entries: Vec<StoredKey>,
}

impl StoredKey {
    /// Create from secret key hex, deriving pubkey
    pub fn from_secret_hex(secret_hex: &str, petname: Option<String>) -> Result<Self> {
        let sk_bytes = hex::decode(secret_hex).context("Invalid hex in secret key")?;
        let sk = SecretKey::from_slice(&sk_bytes).context("Invalid secret key")?;
        let pubkey_hex = Keys::new(sk).public_key().to_hex();

        Ok(Self {
            secret_hex: Some(secret_hex.to_string()),
            pubkey_hex,
            petname,
        })
    }

    /// Create from nsec bech32 format
    pub fn from_nsec(nsec: &str, petname: Option<String>) -> Result<Self> {
        let secret_key =
            SecretKey::parse(nsec).map_err(|e| anyhow::anyhow!("Invalid nsec format: {}", e))?;
        let secret_hex = hex::encode(secret_key.to_secret_bytes());
        Self::from_secret_hex(&secret_hex, petname)
    }

    /// Create from pubkey hex without a signing key
    pub fn from_pubkey_hex(pubkey_hex: &str, petname: Option<String>) -> Result<Self> {
        let pubkey = PublicKey::from_hex(pubkey_hex)
            .map_err(|e| anyhow::anyhow!("Invalid pubkey hex: {}", e))?;

        Ok(Self {
            secret_hex: None,
            pubkey_hex: hex::encode(pubkey.to_bytes()),
            petname,
        })
    }

    /// Create from npub bech32 format without a signing key
    pub fn from_npub(npub: &str, petname: Option<String>) -> Result<Self> {
        let pubkey =
            PublicKey::parse(npub).map_err(|e| anyhow::anyhow!("Invalid npub format: {}", e))?;

        Ok(Self {
            secret_hex: None,
            pubkey_hex: hex::encode(pubkey.to_bytes()),
            petname,
        })
    }
}

#[derive(Clone, Copy)]
enum IdentityFileKind {
    Keys,
    Aliases,
}

fn ensure_aliases_file_hint() {
    let aliases_path = hashtree_config::get_aliases_path();
    if aliases_path.exists() {
        return;
    }

    let Some(parent) = aliases_path.parent() else {
        return;
    };

    if !parent.exists() {
        return;
    }

    let template = format!(
        "# Public read-only aliases for repos you clone or fetch.\n# Format: npub1... alias\n{} {}\n",
        hashtree_config::DEFAULT_SOCIALGRAPH_ENTRYPOINT_NPUB,
        hashtree_config::DEFAULT_SOCIALGRAPH_ENTRYPOINT_ALIAS
    );

    let _ = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&aliases_path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, template.as_bytes()));
}

fn parse_identity_entry(
    raw: &str,
    petname: Option<String>,
    kind: IdentityFileKind,
) -> Option<StoredKey> {
    let key = match kind {
        IdentityFileKind::Keys => {
            if raw.starts_with("nsec1") {
                StoredKey::from_nsec(raw, petname)
            } else if raw.starts_with("npub1") {
                StoredKey::from_npub(raw, petname)
            } else if raw.len() == 64 {
                StoredKey::from_secret_hex(raw, petname)
            } else {
                return None;
            }
        }
        IdentityFileKind::Aliases => {
            if raw.starts_with("npub1") {
                StoredKey::from_npub(raw, petname)
            } else if raw.len() == 64 {
                StoredKey::from_pubkey_hex(raw, petname)
            } else {
                return None;
            }
        }
    };

    key.ok()
}

fn load_identities_from_path(
    path: &std::path::Path,
    kind: IdentityFileKind,
) -> std::io::Result<Vec<StoredKey>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(parse_identities(&Zeroizing::new(content), kind)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

fn parse_identities(content: &str, kind: IdentityFileKind) -> Vec<StoredKey> {
    hashtree_config::parse_keys_file(content)
        .into_iter()
        .filter_map(|entry| parse_identity_entry(&entry.secret, entry.alias, kind))
        .collect()
}

pub fn resolve_self_identity(keys: &[StoredKey]) -> Option<(String, Option<String>)> {
    keys.iter()
        .find(|k| k.petname.as_deref() == Some("self") && k.secret_hex.is_some())
        .or_else(|| {
            keys.iter()
                .find(|k| k.petname.as_deref() == Some("default") && k.secret_hex.is_some())
        })
        .or_else(|| keys.iter().find(|k| k.secret_hex.is_some()))
        .map(|key| (key.pubkey_hex.clone(), key.secret_hex.clone()))
}

/// Read saved identities without creating a key or seeding aliases.
pub fn read_key_lists() -> Result<StoredKeyLists> {
    Ok(StoredKeyLists {
        keys_file_entries: load_identities_from_path(
            &hashtree_config::get_keys_path(),
            IdentityFileKind::Keys,
        )
        .context("Failed to read saved keys")?,
        alias_file_entries: load_identities_from_path(
            &hashtree_config::get_aliases_path(),
            IdentityFileKind::Aliases,
        )
        .context("Failed to read saved aliases")?,
    })
}

/// Load identities from config files, grouped by source.
pub fn load_key_lists() -> StoredKeyLists {
    ensure_aliases_file_hint();

    StoredKeyLists {
        keys_file_entries: load_identities_from_path(
            &hashtree_config::get_keys_path(),
            IdentityFileKind::Keys,
        )
        .unwrap_or_default(),
        alias_file_entries: load_identities_from_path(
            &hashtree_config::get_aliases_path(),
            IdentityFileKind::Aliases,
        )
        .unwrap_or_default(),
    }
}

/// Load all keys from config files
pub fn load_keys() -> Vec<StoredKey> {
    let lists = load_key_lists();
    let mut keys = lists.keys_file_entries;
    keys.extend(lists.alias_file_entries);
    keys
}

/// Resolve an identifier to (pubkey_hex, secret_hex)
/// Identifier can be:
/// - "self" (uses default key, auto-generates if needed)
/// - petname (e.g., "work", "default")
/// - pubkey hex (64 chars)
/// - npub bech32
pub fn resolve_identity(identifier: &str) -> Result<(String, Option<String>)> {
    let keys = load_keys();

    if identifier == "self" {
        if let Some(resolved) = resolve_self_identity(&keys) {
            return Ok(resolved);
        }
        let new_key = generate_and_save_key("self")?;
        info!("Generated new identity: npub1{}", &new_key.pubkey_hex[..12]);
        return Ok((new_key.pubkey_hex, new_key.secret_hex));
    }

    for key in &keys {
        if key.petname.as_deref() == Some(identifier) {
            return Ok((key.pubkey_hex.clone(), key.secret_hex.clone()));
        }
    }

    if identifier.starts_with("npub1") {
        let pk = PublicKey::parse(identifier)
            .map_err(|e| anyhow::anyhow!("Invalid npub format: {}", e))?;
        let pubkey_hex = hex::encode(pk.to_bytes());

        let secret = keys
            .iter()
            .find(|k| k.pubkey_hex == pubkey_hex)
            .and_then(|k| k.secret_hex.clone());

        return Ok((pubkey_hex, secret));
    }

    if identifier.len() == 64 && hex::decode(identifier).is_ok() {
        let secret = keys
            .iter()
            .find(|k| k.pubkey_hex == identifier)
            .and_then(|k| k.secret_hex.clone());

        return Ok((identifier.to_string(), secret));
    }

    anyhow::bail!(
        "Unknown identity '{}'. Add it to ~/.hashtree/aliases (preferred) or ~/.hashtree/keys, or use a pubkey/npub.",
        identifier
    )
}

/// Append a signing identity without rewriting existing keys or comments.
pub fn save_signing_key(keys: &Keys, alias: Option<&str>) -> Result<()> {
    if let Some(name) = alias {
        ensure!(
            !name.trim().is_empty()
                && name == name.trim()
                && !name.contains(char::is_control)
                && !matches!(name, "self" | "default" | "project")
                && !name.to_ascii_lowercase().contains("nsec1")
                && !name.starts_with("npub1"),
            "Choose a non-reserved alias"
        );
    }
    append_key(keys, alias)
}

fn append_key(keys: &Keys, alias: Option<&str>) -> Result<()> {
    use std::io::{Read, Write};

    let path = hashtree_config::get_keys_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&path)?;
    file.lock()?;
    let mut original = Zeroizing::new(String::new());
    file.read_to_string(&mut original)?;
    let saved = parse_identities(&original, IdentityFileKind::Keys);
    let pubkey = keys.public_key().to_hex();
    ensure!(
        !saved
            .iter()
            .any(|k| k.secret_hex.is_some() && k.pubkey_hex == pubkey),
        "Identity already saved"
    );
    if let Some(name) = alias {
        let aliases = load_identities_from_path(
            &hashtree_config::get_aliases_path(),
            IdentityFileKind::Aliases,
        )?;
        ensure!(
            !saved
                .iter()
                .chain(&aliases)
                .any(|k| k.petname.as_deref() == Some(name)),
            "Alias already in use"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    let mut line = Zeroizing::new(keys.secret_key().to_bech32()?);
    if !original.is_empty() && !original.ends_with('\n') {
        line.insert(0, '\n');
    }
    if let Some(name) = alias {
        line.push(' ');
        line.push_str(name);
    }
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn generate_and_save_key(petname: &str) -> Result<StoredKey> {
    let keys = Keys::generate();
    append_key(&keys, Some(petname))?;
    ensure_aliases_file_hint();
    Ok(StoredKey {
        secret_hex: Some(hex::encode(keys.secret_key().to_secret_bytes())),
        pubkey_hex: keys.public_key().to_hex(),
        petname: Some(petname.to_string()),
    })
}
