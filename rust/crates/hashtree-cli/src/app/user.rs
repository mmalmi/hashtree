use super::args::{
    BlossomCommands, CiCommands, Cli, Commands, IssueCommands, LeaseCommands, NostrIndexCommands,
    PrCommands, SocialGraphCommands, StorageCommands, UserCommands,
};
use super::signer_socket::{self, SignerKeyring};
use super::torrent_args::TorrentCommand;
use anyhow::{bail, ensure, Context, Result};
use git_remote_htree::nostr_client::{
    link_keychain_identity, parse_secret_to_keys, read_key_lists, resolve_identity,
    resolve_self_identity, resolve_signing_secret_for_pubkey, save_keychain_signing_key,
    save_signing_key, StoredKey, StoredKeyLists,
};
use git_remote_htree::read_git_config_publisher;
use hashtree_cli::config::{command_signer, set_command_signer};
use nostr::{
    nips::nip19::{FromBech32, ToBech32},
    Keys, PublicKey, SecretKey,
};
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::sync::Arc;
use zeroize::Zeroizing;

fn entries(lists: &StoredKeyLists) -> impl Iterator<Item = &StoredKey> {
    lists
        .keys_file_entries
        .iter()
        .chain(&lists.alias_file_entries)
}

fn can_sign_pubkey(lists: &StoredKeyLists, pubkey: &str) -> bool {
    lists
        .keys_file_entries
        .iter()
        .any(|key| key.pubkey_hex == pubkey && key.can_sign())
}

// A public alias can identify an existing local key. It cannot provide a
// signing secret, shadow a literal npub, or silently pick one of two authors.
fn resolve_signer(lists: &StoredKeyLists, name: &str) -> Result<Keys> {
    let pubkey = if name == "self" {
        resolve_self_identity(&lists.keys_file_entries)
            .context("No saved default signer. Run 'htree user add' first.")?
            .0
    } else if name.starts_with("npub1") {
        PublicKey::from_bech32(name)
            .context("Invalid signer npub")?
            .to_hex()
    } else {
        ensure!(
            !name.trim().is_empty() && !name.starts_with("nsec1"),
            "Use a saved alias or npub with --as"
        );
        let mut matches = entries(lists).filter(|k| k.petname.as_deref() == Some(name));
        let key = matches
            .next()
            .context("Unknown signer. Check 'htree user list'.")?;
        ensure!(
            matches.all(|k| k.pubkey_hex == key.pubkey_hex),
            "Ambiguous signer alias. Use an npub."
        );
        key.pubkey_hex.clone()
    };
    saved_signer(lists, &pubkey)
}

fn saved_signer(lists: &StoredKeyLists, pubkey: &str) -> Result<Keys> {
    let secret = resolve_signing_secret_for_pubkey(&lists.keys_file_entries, pubkey)?
        .context("No local signing key for this identity")?;
    Keys::parse(&secret).context("Invalid stored signing key")
}

fn env_nsec_file_path() -> Option<PathBuf> {
    std::env::var_os(hashtree_config::NSEC_FILE_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn uses_saved_signer(cli: &Cli) -> Result<bool> {
    ensure!(
        !(cli.signer.is_some() && cli.nsec_file.is_some()),
        "Use either --as or --nsec-file, not both"
    );
    let has_explicit = cli.signer.is_some() || cli.nsec_file.is_some();
    let has_env_nsec = !has_explicit && env_nsec_file_path().is_some();
    if !has_explicit && matches!(cli.command, Commands::User { .. }) {
        return Ok(has_env_nsec
            && matches!(
                cli.command,
                Commands::User {
                    command: None | Some(UserCommands::SignerSocket { .. }),
                    identity: None,
                }
            ));
    }
    let supported = match &cli.command {
        Commands::User {
            command: None | Some(UserCommands::SignerSocket { .. }),
            identity: None,
        }
        | Commands::Add { .. }
        | Commands::Publish { .. }
        | Commands::Release { .. }
        | Commands::Push { .. }
        | Commands::Blossom {
            command: BlossomCommands::Publish { .. },
        }
        | Commands::Profile { .. }
        | Commands::Follow { .. }
        | Commands::Unfollow { .. }
        | Commands::Mute { .. }
        | Commands::Unmute { .. }
        | Commands::Following
        | Commands::Muted => true,
        Commands::Torrent { command } => match command {
            TorrentCommand::Export { announce, .. } => *announce,
            TorrentCommand::Import {
                publish, announce, ..
            }
            | TorrentCommand::Share {
                publish, announce, ..
            } => *announce || publish.is_some(),
            _ => false,
        },
        Commands::Pr { command } => {
            !matches!(command, PrCommands::List { .. } | PrCommands::View { .. })
        }
        Commands::Issue { command } => !matches!(
            command,
            IssueCommands::List { .. } | IssueCommands::View { .. }
        ),
        Commands::Ci { command } => matches!(command, CiCommands::Trigger { .. }),
        Commands::Storage { command } => matches!(
            command.0,
            StorageCommands::Lease {
                command: LeaseCommands::Buy { .. }
                    | LeaseCommands::Renew { .. }
                    | LeaseCommands::Status { .. }
            }
        ),
        Commands::Socialgraph { command } => {
            #[cfg(feature = "ops")]
            // Validate after parsing so global --as/--nsec-file works on either side of the subcommand.
            let explicit = |has_file: bool| -> Result<bool> {
                ensure!(
                    has_explicit != has_file,
                    "Specify exactly one of --as/--nsec-file and --identity-key-file"
                );
                Ok(has_explicit)
            };
            match &command.0 {
                SocialGraphCommands::PublishProfileIndexes | SocialGraphCommands::Index { .. } => {
                    true
                }
                #[cfg(feature = "ops")]
                SocialGraphCommands::SyncPostSearch { options } => {
                    explicit(options.identity_key_file.is_some())?
                }
                #[cfg(feature = "ops")]
                SocialGraphCommands::PrunePostSearch { options } => {
                    explicit(options.identity_key_file.is_some())?
                }
                _ => false,
            }
        }
        Commands::NostrIndex { command } => {
            let file = match command.0.as_ref() {
                NostrIndexCommands::Sync { options } => &options.keys_file,
                NostrIndexCommands::PruneAuthors { options } => &options.keys_file,
                NostrIndexCommands::CatchUp { options } => &options.continuous.keys_file,
                _ if !has_explicit => return Ok(false),
                _ => bail!("This command does not support --as or --nsec-file"),
            };
            if file.is_some() {
                ensure!(
                    !has_explicit,
                    "Choose either --as/--nsec-file or --keys-file"
                );
                return Ok(false);
            }
            true
        }
        _ => false,
    };
    if !supported {
        ensure!(
            !has_explicit,
            "This command does not support --as or --nsec-file"
        );
        return Ok(false);
    }

    Ok(true)
}

// Resolve before background checks, local mutations or relay connections.
// Project publication uses a repository pin. Social actions remain personal.
pub(super) fn select_signer(cli: &mut Cli) -> Result<()> {
    if !uses_saved_signer(cli)? {
        return Ok(());
    }
    let name = cli.signer.as_deref();
    let publishing = matches!(
        cli.command,
        Commands::Add {
            publish: Some(_),
            ..
        } | Commands::Publish { .. }
            | Commands::Release { .. }
            | Commands::Push { .. }
    );
    let project = if publishing || name == Some("project") {
        read_git_config_publisher()?
    } else {
        None
    };

    let lists = read_key_lists()?;
    let effective_nsec_file = cli.nsec_file.clone().or_else(|| {
        if name.is_none() {
            env_nsec_file_path()
        } else {
            None
        }
    });
    let keys = if let Some(nsec_file) = effective_nsec_file.as_deref() {
        let raw = hashtree_config::read_nsec_file(nsec_file)?;
        let keys = parse_secret_to_keys(raw.trim())?;
        if let Some(owner) = project {
            ensure!(
                keys.public_key().to_hex() == owner,
                "Signer from --nsec-file differs from local htree.publisher."
            );
        }
        keys
    } else {
        match name {
            Some("project") => saved_signer(
                &lists,
                project
                    .as_deref()
                    .context("Set git config --local htree.publisher <npub> first")?,
            )?,
            Some(name) => {
                let keys = resolve_signer(&lists, name)?;
                if let Some(owner) = project {
                    ensure!(
                        keys.public_key().to_hex() == owner,
                        "Signer differs from local htree.publisher. Check 'htree user --as project'."
                    );
                }
                keys
            }
            None => match project {
                Some(owner) => saved_signer(&lists, &owner)
                    .context("No saved key for local htree.publisher")?,
                None if lists.keys_file_entries.iter().any(|k| k.can_sign()) => {
                    resolve_signer(&lists, "self")?
                }
                // Only implicit selection with no pin may bootstrap a new key.
                None => return Ok(()),
            },
        }
    };
    if matches!(
        cli.command,
        Commands::Follow { .. }
            | Commands::Unfollow { .. }
            | Commands::Mute { .. }
            | Commands::Unmute { .. }
            | Commands::Following
            | Commands::Muted
    ) {
        // Original CLI lists belonged to the first key on disk. A second
        // signer must never publish that account's contacts or mute reasons.
        let pubkey = keys.public_key().to_hex();
        if lists
            .keys_file_entries
            .first()
            .is_none_or(|first| first.pubkey_hex != pubkey)
        {
            cli.data_dir = Some(cli.data_dir().join("identities").join(pubkey));
        }
    }
    set_command_signer(keys)
}

fn list(mut lists: StoredKeyLists, json: bool) -> Result<()> {
    let default = resolve_self_identity(&lists.keys_file_entries).map(|p| p.0);
    if let Some(index) = lists
        .keys_file_entries
        .iter()
        .position(|k| k.can_sign() && Some(&k.pubkey_hex) == default.as_ref())
    {
        lists.keys_file_entries[..=index].rotate_right(1);
    }
    let mut rows = Vec::new();
    for (index, key) in entries(&lists).enumerate() {
        let npub = PublicKey::from_hex(&key.pubkey_hex)?.to_bech32()?;
        let alias = key
            .petname
            .as_deref()
            .filter(|a| !a.to_ascii_lowercase().contains("nsec1"));
        if json {
            rows.push(serde_json::json!({
                "npub": npub,
                "alias": alias,
                "default": index == 0 && default.is_some(),
                "can_sign": can_sign_pubkey(&lists, &key.pubkey_hex),
            }));
        } else {
            if index == lists.keys_file_entries.len() {
                if index > 0 {
                    println!();
                }
                println!("Aliases:");
            }
            if let Some(alias) = alias {
                println!("{npub} ({alias})");
            } else {
                println!("{npub}");
            }
        }
    }
    if json {
        println!("{}", serde_json::to_string(&rows)?);
    }
    Ok(())
}

fn add(
    alias: Option<String>,
    stdin: bool,
    keychain: bool,
    from_keychain: Option<String>,
) -> Result<()> {
    if let Some(npub) = from_keychain {
        ensure!(
            !stdin && !keychain,
            "Do not combine --from-keychain with --stdin or --keychain"
        );
        let keys = link_keychain_identity(&npub, alias.as_deref())?;
        println!("{}", keys.public_key().to_bech32()?);
        return Ok(());
    }
    let secret = if stdin {
        ensure!(
            !std::io::stdin().is_terminal(),
            "Omit --stdin for a hidden prompt"
        );
        let mut input = Zeroizing::new(String::new());
        std::io::stdin().take(256).read_to_string(&mut input)?;
        ensure!(input.len() < 256, "Expected one nsec on stdin");
        input
    } else {
        Zeroizing::new(rpassword::prompt_password("Nostr secret key (hidden): ")?)
    };
    let keys = Keys::new(SecretKey::from_bech32(secret.trim()).context("Invalid nsec")?);
    if keychain {
        save_keychain_signing_key(&keys, alias.as_deref())?;
    } else {
        save_signing_key(&keys, alias.as_deref())?;
    }
    println!("{}", keys.public_key().to_bech32()?);
    Ok(())
}

async fn run_signer_socket(socket: Option<PathBuf>) -> Result<()> {
    let path = match socket {
        Some(p) => p,
        None => signer_socket::default_socket_path()?,
    };
    let keyring = if let Some(keys) = command_signer() {
        SignerKeyring::new(keys.clone(), Vec::new())
    } else {
        let lists = read_key_lists()?;
        // Serve only file-backed keys by default so starting the socket never
        // triggers OS keychain prompts; pass `--as <alias>` to serve a keychain key.
        let mut file_keys: Vec<Keys> = Vec::new();
        for entry in &lists.keys_file_entries {
            if let Some(ref secret_hex) = entry.secret_hex {
                if let Ok(keys) = Keys::parse(secret_hex) {
                    file_keys.push(keys);
                }
            }
        }
        let default_hex = resolve_self_identity(&lists.keys_file_entries)
            .and_then(|(pk, secret)| secret.map(|_| pk));
        let default_pos = default_hex
            .as_deref()
            .and_then(|pk| file_keys.iter().position(|k| k.public_key().to_hex() == pk))
            .unwrap_or(0);
        ensure!(
            !file_keys.is_empty(),
            "No file-backed signing keys in ~/.hashtree/keys (pass --as <alias> or --nsec-file to serve a specific key)"
        );
        let default_keys = file_keys.remove(default_pos);
        SignerKeyring::new(default_keys, file_keys)
    };
    signer_socket::serve(&path, Arc::new(keyring)).await
}

pub(super) fn run_sync(command: Option<UserCommands>, identity: Option<String>) -> Result<()> {
    ensure!(
        identity.is_none(),
        "Use 'htree user add' for a hidden prompt or 'htree user add --stdin' for a pipe"
    );
    match command {
        Some(UserCommands::List { json }) => list(read_key_lists()?, json),
        Some(UserCommands::Add {
            alias,
            stdin,
            keychain,
            from_keychain,
        }) => add(alias, stdin, keychain, from_keychain),
        Some(UserCommands::SignerSocket { .. }) => {
            bail!("signer-socket requires an async runtime")
        }
        None => {
            if let Some(keys) = command_signer() {
                println!("{}", keys.public_key().to_bech32()?);
                return Ok(());
            }
            let mut lists = read_key_lists()?;
            if resolve_self_identity(&lists.keys_file_entries).is_none() {
                resolve_identity("self")?;
                eprintln!("Generated new identity");
                lists = read_key_lists()?;
            }
            list(lists, false)
        }
    }
}

pub(super) async fn run(command: Option<UserCommands>, identity: Option<String>) -> Result<()> {
    if let Some(UserCommands::SignerSocket { socket }) = command {
        ensure!(
            identity.is_none(),
            "Use 'htree user add' for a hidden prompt or 'htree user add --stdin' for a pipe"
        );
        return run_signer_socket(socket).await;
    }
    run_sync(command, identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[cfg(feature = "ops")]
    #[test]
    fn post_search_requires_one_explicit_signer_source() {
        let args = [
            "htree",
            "socialgraph",
            "sync-post-search",
            "--work-dir",
            "work",
            "--daemon-auth-file",
            "cookie",
            "--checkpoint-file",
            "checkpoint",
        ];
        let check = |prefix: &[&str], suffix: &[&str]| {
            let input = [&args[..1], prefix, &args[1..], suffix].concat();
            uses_saved_signer(&Cli::try_parse_from(input).unwrap())
        };
        let key = ["--identity-key-file", "keys"];
        let signer = ["--as", "work"];
        assert!(check(&[], &[]).is_err());
        assert!(!check(&[], &key).unwrap());
        assert!(check(&[], &signer).unwrap());
        assert!(check(&signer, &[]).unwrap());
        assert!(check(&signer, &key).is_err());
        assert!(check(&[], &[key, signer].concat()).is_err());
    }

    #[test]
    fn nsec_file_and_as_are_mutually_exclusive_and_signer_socket_is_supported() {
        let both =
            Cli::try_parse_from(["htree", "--as", "work", "--nsec-file", "k", "user"]).unwrap();
        assert!(uses_saved_signer(&both).is_err());

        let sock_default = Cli::try_parse_from(["htree", "user", "signer-socket"]).unwrap();
        assert!(!uses_saved_signer(&sock_default).unwrap());

        let sock_as =
            Cli::try_parse_from(["htree", "--as", "work", "user", "signer-socket"]).unwrap();
        assert!(uses_saved_signer(&sock_as).unwrap());

        let sock_nsec =
            Cli::try_parse_from(["htree", "--nsec-file", "key.nsec", "user", "signer-socket"])
                .unwrap();
        assert!(uses_saved_signer(&sock_nsec).unwrap());

        std::env::set_var(hashtree_config::NSEC_FILE_ENV, "env.nsec");
        let list_with_env = Cli::try_parse_from(["htree", "user", "list"]).unwrap();
        assert!(!uses_saved_signer(&list_with_env).unwrap());
        let user_with_env = Cli::try_parse_from(["htree", "user"]).unwrap();
        assert!(uses_saved_signer(&user_with_env).unwrap());
        let sock_with_env = Cli::try_parse_from(["htree", "user", "signer-socket"]).unwrap();
        assert!(uses_saved_signer(&sock_with_env).unwrap());
        std::env::remove_var(hashtree_config::NSEC_FILE_ENV);
    }
}
