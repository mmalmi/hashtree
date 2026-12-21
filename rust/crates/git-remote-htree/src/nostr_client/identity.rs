use anyhow::{ensure, Context, Result};
use nostr_sdk::prelude::{Keys, PublicKey, SecretKey, ToBech32};
use tracing::info;
use zeroize::Zeroizing;

/// A stored key with optional petname
#[derive(Debug, Clone)]
pub struct StoredKey {
    /// Secret key in hex format, when loaded directly from `~/.hashtree/keys`
    pub secret_hex: Option<String>,
    /// Public key in hex format
    pub pubkey_hex: String,
    /// Optional petname (e.g., "default", "work")
    pub petname: Option<String>,
    /// Opt-in OS keychain account (`npub1...`) when backed by `keychain:<npub>`
    pub keychain_npub: Option<String>,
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
            keychain_npub: None,
        })
    }

    /// Create from nsec bech32 format
    pub fn from_nsec(nsec: &str, petname: Option<String>) -> Result<Self> {
        let secret_key =
            SecretKey::parse(nsec).map_err(|e| anyhow::anyhow!("Invalid nsec format: {}", e))?;
        let secret_hex = hex::encode(secret_key.to_secret_bytes());
        Self::from_secret_hex(&secret_hex, petname)
    }

    /// Create an opt-in OS keychain reference (`keychain:npub1...`) without touching the keychain.
    pub fn from_keychain_npub(npub: &str, petname: Option<String>) -> Result<Self> {
        let pubkey =
            PublicKey::parse(npub).map_err(|e| anyhow::anyhow!("Invalid npub format: {}", e))?;
        let canonical = pubkey.to_bech32()?;
        Ok(Self {
            secret_hex: None,
            pubkey_hex: hex::encode(pubkey.to_bytes()),
            petname,
            keychain_npub: Some(canonical),
        })
    }

    /// Create from pubkey hex without a signing key
    pub fn from_pubkey_hex(pubkey_hex: &str, petname: Option<String>) -> Result<Self> {
        let pubkey = PublicKey::from_hex(pubkey_hex)
            .map_err(|e| anyhow::anyhow!("Invalid pubkey hex: {}", e))?;

        Ok(Self {
            secret_hex: None,
            pubkey_hex: hex::encode(pubkey.to_bytes()),
            petname,
            keychain_npub: None,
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
            keychain_npub: None,
        })
    }

    /// Returns true if this entry can sign (file secret or opt-in keychain reference).
    pub fn can_sign(&self) -> bool {
        self.secret_hex.is_some() || self.keychain_npub.is_some()
    }

    /// Lazily resolves the secret key hex. Only queries the OS keychain if this
    /// specific entry is backed by `keychain:<npub>`.
    pub fn resolve_secret_hex(&self) -> Result<Option<String>> {
        if let Some(ref secret_hex) = self.secret_hex {
            return Ok(Some(secret_hex.clone()));
        }
        let Some(ref npub) = self.keychain_npub else {
            return Ok(None);
        };
        let raw = hashtree_config::keychain_get(npub)?
            .with_context(|| format!("No signing key found in OS keychain for {npub}"))?;
        let keys = parse_secret_to_keys(raw.trim())
            .with_context(|| format!("Invalid secret stored in OS keychain for {npub}"))?;
        ensure!(
            keys.public_key().to_hex() == self.pubkey_hex,
            "OS keychain secret for {npub} does not match its public key"
        );
        Ok(Some(hex::encode(keys.secret_key().to_secret_bytes())))
    }
}

/// Parses a Nostr secret (`nsec1...` or 64-char hex) into [`Keys`].
pub fn parse_secret_to_keys(raw: &str) -> Result<Keys> {
    let trimmed = raw.trim();
    let secret_key =
        SecretKey::parse(trimmed).map_err(|e| anyhow::anyhow!("Invalid Nostr secret key: {e}"))?;
    Ok(Keys::new(secret_key))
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
            if let Some(npub) = hashtree_config::parse_keychain_ref(raw) {
                StoredKey::from_keychain_npub(npub, petname)
            } else if raw.starts_with("nsec1") {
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

pub fn resolve_self_stored_key(keys: &[StoredKey]) -> Option<&StoredKey> {
    keys.iter()
        .find(|k| k.petname.as_deref() == Some("self") && k.can_sign())
        .or_else(|| {
            keys.iter()
                .find(|k| k.petname.as_deref() == Some("default") && k.can_sign())
        })
        .or_else(|| keys.iter().find(|k| k.can_sign()))
}

pub fn resolve_self_identity(keys: &[StoredKey]) -> Option<(String, Option<String>)> {
    resolve_self_stored_key(keys).map(|key| (key.pubkey_hex.clone(), key.secret_hex.clone()))
}

/// Resolves the signing secret for a specific public key from `keys`, preferring
/// file-backed entries so the OS keychain is never queried unless opted in.
pub fn resolve_signing_secret_for_pubkey(
    keys: &[StoredKey],
    pubkey_hex: &str,
) -> Result<Option<String>> {
    if let Some(secret) = keys
        .iter()
        .filter(|k| k.pubkey_hex == pubkey_hex)
        .find_map(|k| k.secret_hex.as_ref())
    {
        return Ok(Some(secret.clone()));
    }
    if let Some(keychain_entry) = keys
        .iter()
        .find(|k| k.pubkey_hex == pubkey_hex && k.keychain_npub.is_some())
    {
        return keychain_entry.resolve_secret_hex();
    }
    Ok(None)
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
    let env_keys = hashtree_config::read_env_nsec_file()?
        .map(|raw| parse_secret_to_keys(raw.trim()))
        .transpose()?;
    let keys = load_keys();

    if identifier == "self" {
        if let Some(env_k) = env_keys {
            return Ok((
                env_k.public_key().to_hex(),
                Some(hex::encode(env_k.secret_key().to_secret_bytes())),
            ));
        }
        if let Some(key) = resolve_self_stored_key(&keys) {
            return Ok((key.pubkey_hex.clone(), key.resolve_secret_hex()?));
        }
        let new_key = generate_and_save_key("self")?;
        info!("Generated new identity: npub1{}", &new_key.pubkey_hex[..12]);
        return Ok((new_key.pubkey_hex, new_key.secret_hex));
    }

    for key in &keys {
        if key.petname.as_deref() == Some(identifier) {
            let secret = if let Some(ref env_k) = env_keys {
                if env_k.public_key().to_hex() == key.pubkey_hex {
                    Some(hex::encode(env_k.secret_key().to_secret_bytes()))
                } else {
                    resolve_signing_secret_for_pubkey(&keys, &key.pubkey_hex)?
                }
            } else {
                resolve_signing_secret_for_pubkey(&keys, &key.pubkey_hex)?
            };
            return Ok((key.pubkey_hex.clone(), secret));
        }
    }

    if identifier.starts_with("npub1") {
        let pk = PublicKey::parse(identifier)
            .map_err(|e| anyhow::anyhow!("Invalid npub format: {}", e))?;
        let pubkey_hex = hex::encode(pk.to_bytes());

        let secret = if let Some(ref env_k) = env_keys {
            if env_k.public_key().to_hex() == pubkey_hex {
                Some(hex::encode(env_k.secret_key().to_secret_bytes()))
            } else {
                resolve_signing_secret_for_pubkey(&keys, &pubkey_hex)?
            }
        } else {
            resolve_signing_secret_for_pubkey(&keys, &pubkey_hex)?
        };

        return Ok((pubkey_hex, secret));
    }

    if identifier.len() == 64 && hex::decode(identifier).is_ok() {
        let secret = if let Some(ref env_k) = env_keys {
            if env_k.public_key().to_hex() == identifier {
                Some(hex::encode(env_k.secret_key().to_secret_bytes()))
            } else {
                resolve_signing_secret_for_pubkey(&keys, identifier)?
            }
        } else {
            resolve_signing_secret_for_pubkey(&keys, identifier)?
        };

        return Ok((identifier.to_string(), secret));
    }

    anyhow::bail!(
        "Unknown identity '{}'. Add it to ~/.hashtree/aliases (preferred) or ~/.hashtree/keys, or use a pubkey/npub.",
        identifier
    )
}

fn validate_alias(alias: Option<&str>) -> Result<()> {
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
    Ok(())
}

/// Append a signing identity without rewriting existing keys or comments.
pub fn save_signing_key(keys: &Keys, alias: Option<&str>) -> Result<()> {
    validate_alias(alias)?;
    append_key_entry(
        &keys.public_key().to_hex(),
        &Zeroizing::new(keys.secret_key().to_bech32()?),
        alias,
        None,
    )
}

/// Store a signing key in the OS keychain (`service = "nostr"`, `account = <npub>`)
/// and record a lazy `keychain:<npub>` reference in `~/.hashtree/keys`.
pub fn save_keychain_signing_key(keys: &Keys, alias: Option<&str>) -> Result<()> {
    validate_alias(alias)?;
    let npub = keys.public_key().to_bech32()?;
    let nsec = Zeroizing::new(keys.secret_key().to_bech32()?);
    let token = Zeroizing::new(format!("{}{npub}", hashtree_config::KEYCHAIN_PREFIX));
    append_key_entry(
        &keys.public_key().to_hex(),
        &token,
        alias,
        Some((&npub, &nsec)),
    )
}

/// Link an existing OS keychain entry (`service = "nostr"`, `account = <npub>`)
/// into `~/.hashtree/keys` as `keychain:<npub> [alias]`.
pub fn link_keychain_identity(npub: &str, alias: Option<&str>) -> Result<Keys> {
    validate_alias(alias)?;
    let pubkey = PublicKey::parse(npub).context("Invalid npub")?;
    let canonical_npub = pubkey.to_bech32()?;
    let raw = hashtree_config::keychain_get(&canonical_npub)?.with_context(|| {
        format!("No key found in OS keychain (service 'nostr') for {canonical_npub}")
    })?;
    let keys = parse_secret_to_keys(raw.trim())
        .with_context(|| format!("Invalid secret stored in OS keychain for {canonical_npub}"))?;
    ensure!(
        keys.public_key() == pubkey,
        "OS keychain secret for {canonical_npub} does not match its public key"
    );
    let token = Zeroizing::new(format!(
        "{}{canonical_npub}",
        hashtree_config::KEYCHAIN_PREFIX
    ));
    append_key_entry(&pubkey.to_hex(), &token, alias, None)?;
    Ok(keys)
}

fn append_key_entry(
    pubkey: &str,
    entry_token: &Zeroizing<String>,
    alias: Option<&str>,
    write_keychain: Option<(&str, &Zeroizing<String>)>,
) -> Result<()> {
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
    ensure!(
        !saved.iter().any(|k| k.can_sign() && k.pubkey_hex == pubkey),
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
    if let Some((npub, nsec)) = write_keychain {
        hashtree_config::keychain_set(npub, nsec)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    let mut line = Zeroizing::new(entry_token.to_string());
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
    let nsec = Zeroizing::new(keys.secret_key().to_bech32()?);
    append_key_entry(&keys.public_key().to_hex(), &nsec, Some(petname), None)?;
    ensure_aliases_file_hint();
    Ok(StoredKey {
        secret_hex: Some(hex::encode(keys.secret_key().to_secret_bytes())),
        pubkey_hex: keys.public_key().to_hex(),
        petname: Some(petname.to_string()),
        keychain_npub: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static IDENTITY_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn keychain_entry_is_parsed_lazily_and_resolves_only_on_demand() {
        let _guard = IDENTITY_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let keychain_file = dir.path().join("keychain.json");
        std::env::set_var("HTREE_CONFIG_DIR", &config_dir);
        std::env::set_var("HTREE_KEYCHAIN_FILE", &keychain_file);

        let keys = Keys::generate();
        let npub = keys.public_key().to_bech32().unwrap();
        let pubkey_hex = keys.public_key().to_hex();

        save_keychain_signing_key(&keys, Some("work")).unwrap();

        // Reading key lists parses `keychain:<npub>` without reading secret_hex.
        let lists = read_key_lists().unwrap();
        assert_eq!(lists.keys_file_entries.len(), 1);
        let entry = &lists.keys_file_entries[0];
        assert_eq!(entry.pubkey_hex, pubkey_hex);
        assert!(entry.secret_hex.is_none());
        assert_eq!(entry.keychain_npub.as_deref(), Some(npub.as_str()));
        assert!(entry.can_sign());

        // Lazy resolution fetches the secret from the test keychain store and verifies pubkey.
        let resolved = resolve_signing_secret_for_pubkey(&lists.keys_file_entries, &pubkey_hex)
            .unwrap()
            .expect("keychain secret should resolve");
        assert_eq!(resolved, hex::encode(keys.secret_key().to_secret_bytes()));

        // Linking an existing keychain entry into a fresh config dir works.
        let config_dir_2 = dir.path().join("config2");
        std::env::set_var("HTREE_CONFIG_DIR", &config_dir_2);
        let linked = link_keychain_identity(&npub, Some("linked")).unwrap();
        assert_eq!(linked.public_key(), keys.public_key());

        std::env::remove_var("HTREE_CONFIG_DIR");
        std::env::remove_var("HTREE_KEYCHAIN_FILE");
    }

    #[test]
    fn env_nsec_file_overrides_self_identity() {
        let _guard = IDENTITY_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let nsec_path = dir.path().join("one-shot.nsec");
        let keys = Keys::generate();
        std::fs::write(
            &nsec_path,
            format!("{}\n", keys.secret_key().to_bech32().unwrap()),
        )
        .unwrap();

        std::env::set_var("HTREE_CONFIG_DIR", &config_dir);
        std::env::set_var(hashtree_config::NSEC_FILE_ENV, &nsec_path);

        let (pubkey, secret) = resolve_identity("self").unwrap();
        assert_eq!(pubkey, keys.public_key().to_hex());
        assert_eq!(
            secret.as_deref(),
            Some(hex::encode(keys.secret_key().to_secret_bytes()).as_str())
        );
        // Should not have written ~/.hashtree/keys.
        assert!(!config_dir.join("keys").exists());

        std::env::remove_var(hashtree_config::NSEC_FILE_ENV);
        std::env::remove_var("HTREE_CONFIG_DIR");
    }
}
