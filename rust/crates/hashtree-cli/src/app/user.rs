use super::args::{
    BlossomCommands, CiCommands, Cli, Commands, IssueCommands, LeaseCommands, NostrIndexCommands,
    PrCommands, SocialGraphCommands, StorageCommands, UserCommands,
};
use super::torrent_args::TorrentCommand;
use anyhow::{bail, ensure, Context, Result};
use git_remote_htree::nostr_client::{
    read_key_lists, resolve_identity, resolve_self_identity, save_signing_key, StoredKey,
    StoredKeyLists,
};
use git_remote_htree::read_git_config_publisher;
use hashtree_cli::config::{command_signer, set_command_signer};
use nostr::{
    nips::nip19::{FromBech32, ToBech32},
    Keys, PublicKey, SecretKey,
};
use std::io::{IsTerminal, Read};
use zeroize::Zeroizing;

fn entries(lists: &StoredKeyLists) -> impl Iterator<Item = &StoredKey> {
    lists
        .keys_file_entries
        .iter()
        .chain(&lists.alias_file_entries)
}

fn signing_key<'a>(lists: &'a StoredKeyLists, pubkey: &str) -> Option<&'a str> {
    lists
        .keys_file_entries
        .iter()
        .filter(|key| key.pubkey_hex == pubkey)
        .find_map(|key| key.secret_hex.as_deref())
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
    let secret = signing_key(lists, pubkey).context("No local signing key for this identity")?;
    Keys::parse(secret).context("Invalid stored signing key")
}

fn uses_saved_signer(cli: &Cli) -> Result<bool> {
    let name = cli.signer.as_deref();
    if name.is_none() && matches!(cli.command, Commands::User { .. }) {
        return Ok(false);
    }
    let supported = match &cli.command {
        Commands::User {
            command: None,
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
            // Validate after parsing so global --as works on either side of the subcommand.
            let explicit = |has_file: bool| -> Result<bool> {
                ensure!(
                    name.is_some() != has_file,
                    "Specify exactly one of --as and --identity-key-file"
                );
                Ok(name.is_some())
            };
            match &command.0 {
                SocialGraphCommands::PublishProfileIndexes | SocialGraphCommands::Index { .. } => {
                    true
                }
                SocialGraphCommands::SyncPostSearch { options } => {
                    explicit(options.identity_key_file.is_some())?
                }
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
                _ if name.is_none() => return Ok(false),
                _ => bail!("This command does not support --as"),
            };
            if file.is_some() {
                ensure!(name.is_none(), "Choose either --as or --keys-file");
                return Ok(false);
            }
            true
        }
        _ => false,
    };
    if !supported {
        ensure!(name.is_none(), "This command does not support --as");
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
    let keys = match name {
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
            Some(owner) => {
                saved_signer(&lists, &owner).context("No saved key for local htree.publisher")?
            }
            None if lists
                .keys_file_entries
                .iter()
                .any(|k| k.secret_hex.is_some()) =>
            {
                resolve_signer(&lists, "self")?
            }
            // Only implicit selection with no pin may bootstrap a new key.
            None => return Ok(()),
        },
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
        .position(|k| k.secret_hex.is_some() && Some(&k.pubkey_hex) == default.as_ref())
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
                "can_sign": signing_key(&lists, &key.pubkey_hex).is_some(),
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

fn add(alias: Option<String>, stdin: bool) -> Result<()> {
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
    save_signing_key(&keys, alias.as_deref())?;
    println!("{}", keys.public_key().to_bech32()?);
    Ok(())
}

pub(super) fn run(command: Option<UserCommands>, identity: Option<String>) -> Result<()> {
    ensure!(
        identity.is_none(),
        "Use 'htree user add' for a hidden prompt or 'htree user add --stdin' for a pipe"
    );
    match command {
        Some(UserCommands::List { json }) => list(read_key_lists()?, json),
        Some(UserCommands::Add { alias, stdin }) => add(alias, stdin),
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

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
}
