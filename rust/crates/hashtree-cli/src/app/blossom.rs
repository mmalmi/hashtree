use anyhow::{bail, Context, Result};
use git_remote_htree::nostr_client::resolve_identity;
#[cfg(feature = "fuse")]
pub(crate) use hashtree_cli::blossom_push::background_blossom_push;
pub(crate) use hashtree_cli::blossom_push::{
    background_blossom_push_incremental_with_store, background_blossom_push_with_store,
    push_to_blossom,
};
use hashtree_cli::config::ensure_keys;
use hashtree_cli::{Config, NostrResolverConfig, NostrRootResolver, NostrToBech32, RootResolver};
use hashtree_resolver::nostr::merge_blossom_server_list_for_publish;
use nostr::PublicKey;
use std::time::Duration;

fn resolve_relays(config: &Config, relays_override: Option<&str>) -> Result<Vec<String>> {
    let relays: Vec<String> = match relays_override {
        Some(raw) => raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        None => config.nostr.relays.clone(),
    };
    if relays.is_empty() {
        bail!("No Nostr relays configured; pass --relays or configure nostr.relays");
    }
    Ok(relays)
}

pub(crate) fn select_publish_server_inputs(
    explicit_servers: &[String],
    config: &Config,
) -> Vec<String> {
    if !explicit_servers.is_empty() {
        explicit_servers.to_vec()
    } else {
        config.blossom.all_write_servers()
    }
}

pub(crate) async fn list_blossom_servers(
    author: Option<&str>,
    relays_override: Option<&str>,
    timeout_secs: u64,
) -> Result<()> {
    let target = author
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("self");
    let (pubkey_hex, _) = resolve_identity(target)
        .with_context(|| format!("Failed to resolve author identity '{target}'"))?;
    let pubkey = PublicKey::from_hex(&pubkey_hex).context("Invalid author pubkey")?;
    let author_display = pubkey.to_bech32().unwrap_or_else(|_| pubkey_hex.clone());

    let config = Config::load()?;
    let relays = resolve_relays(&config, relays_override)?;
    let timeout = Duration::from_secs(timeout_secs.max(1));

    let resolver = NostrRootResolver::new(NostrResolverConfig {
        relays,
        resolve_timeout: timeout,
        ..Default::default()
    })
    .await
    .context("Failed to connect to Nostr relays")?;

    let result = resolver
        .observe_author_blossom_servers_uncapped(&pubkey_hex, timeout)
        .await;
    let _ = resolver.stop().await;
    let servers = result.context("Failed to query BUD-03 (kind 10063) Blossom server list")?;

    if servers.is_empty() {
        println!(
            "No published BUD-03 (kind 10063) Blossom servers found for {}.",
            author_display
        );
        return Ok(());
    }

    println!(
        "Published Blossom servers (kind 10063) for {}:",
        author_display
    );
    for server in servers {
        println!("  {}", server);
    }
    Ok(())
}

pub(crate) async fn publish_blossom_servers(
    explicit_servers: &[String],
    replace: bool,
    dry_run: bool,
    relays_override: Option<&str>,
    timeout_secs: u64,
) -> Result<()> {
    let config = Config::load()?;
    let relays = resolve_relays(&config, relays_override)?;
    let timeout = Duration::from_secs(timeout_secs.max(1));
    let candidate_servers = select_publish_server_inputs(explicit_servers, &config);

    let (keys, _generated) = ensure_keys().context("Failed to load Nostr signing keys")?;
    let pubkey_hex = keys.public_key().to_hex();
    let author_display = keys
        .public_key()
        .to_bech32()
        .unwrap_or_else(|_| pubkey_hex.clone());

    let resolver = NostrRootResolver::new(NostrResolverConfig {
        relays,
        resolve_timeout: timeout,
        secret_key: Some(keys),
        ..Default::default()
    })
    .await
    .context("Failed to connect to Nostr relays")?;

    if dry_run {
        let existing = if replace {
            Vec::new()
        } else {
            let res = resolver
                .observe_author_blossom_servers_uncapped(&pubkey_hex, timeout)
                .await;
            match res {
                Ok(urls) => urls,
                Err(err) => {
                    let _ = resolver.stop().await;
                    return Err(err).context(
                        "Failed to read existing BUD-03 (kind 10063) Blossom server list",
                    );
                }
            }
        };
        let _ = resolver.stop().await;

        let merged =
            merge_blossom_server_list_for_publish(&existing, &candidate_servers, replace, false);
        if merged.is_empty() && !replace {
            bail!("No public HTTPS Blossom servers to publish");
        }
        println!(
            "Dry run — would publish BUD-03 (kind 10063) for {} ({} server(s), mode: {}):",
            author_display,
            merged.len(),
            if replace { "replace" } else { "merge" }
        );
        for server in merged {
            println!("  {}", server);
        }
        return Ok(());
    }

    let result = resolver
        .publish_blossom_servers(&candidate_servers, replace, timeout)
        .await;
    let _ = resolver.stop().await;
    let published = result.context("Failed to publish BUD-03 (kind 10063) Blossom server list")?;

    if !published.published {
        bail!(
            "Signed kind 10063 event {} was not accepted by any relay",
            published.event_id
        );
    }

    hashtree_cli::blossom_push::record_own_blossom_list_cache(
        &pubkey_hex,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        &published.event_id.to_hex(),
        &published.servers,
    );

    println!(
        "Published BUD-03 (kind 10063) for {} (event {}, {} server(s), preserved {} existing):",
        author_display,
        published.event_id,
        published.servers.len(),
        published.merged_existing_count
    );
    for server in published.servers {
        println!("  {}", server);
    }
    Ok(())
}
