//! `htree paid`: the client's paid-retrieval accounts, for an operator.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use hashtree_cli::cashu_helper::CashuHelperClient;
use hashtree_cli::config::{ensure_keys, Config};
use hashtree_cli::fips_transport::start_daemon_fips_transport;
use hashtree_cli::paid_retrieval::{
    clear_block, ensure_accounts_free, format_paid_status, offline_status, settle,
    start_daemon_with_keys, PaidProviderConfig, PaidRetrievalSettings, PaidTariffConfig,
};
use hashtree_cli::HashtreeStore;
use hashtree_paid_retrieval::CashuWallet;

use super::args::{CreditCommands, PaidCommands};
mod credit;

pub(crate) async fn run(command: PaidCommands, cli_data_dir: Option<PathBuf>) -> Result<()> {
    let config = Config::load()?;
    // As `htree start` resolves it, so that both use the same accounts.
    let data_dir = cli_data_dir.unwrap_or_else(|| PathBuf::from(&config.storage.data_dir));
    match command {
        PaidCommands::Credit { command } => credit::run(command, &config, &data_dir).await,
        PaidCommands::Status { addr } => {
            let addr = addr.unwrap_or_else(|| config.server.bind_address.clone());
            print_status(&config, &data_dir, &addr).await
        }
        PaidCommands::ClearBlock { provider } => {
            let cleared = clear_block(&config, &data_dir, &provider)?;
            println!(
                "{provider} is paid again; {:.3} sat written off.\nIt was blocked because: {}",
                cleared.written_off_msat as f64 / 1_000.0,
                cleared.reason
            );
            Ok(())
        }
        PaidCommands::Settle => run_settle(&config, &data_dir).await,
        PaidCommands::Serve {
            paying_only,
            mint,
            price_msat,
            price_per_bytes,
            min_price_msat,
            min_topup_sat,
            grace_msat,
        } => {
            run_paid_share_session(
                &config,
                &data_dir,
                PaidShareOptions {
                    paying_only,
                    mints: mint,
                    price_msat,
                    price_per_bytes,
                    min_price_msat,
                    min_topup_sat,
                    grace_msat,
                    label: None,
                },
            )
            .await
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PaidShareOptions {
    pub paying_only: bool,
    pub mints: Vec<String>,
    pub price_msat: Option<u64>,
    pub price_per_bytes: Option<u64>,
    pub min_price_msat: Option<u64>,
    pub min_topup_sat: Option<u64>,
    pub grace_msat: Option<u64>,
    pub label: Option<String>,
}

/// Start an embedded FIPS + `hashtree.paid-blob/1` pay-to-retrieve sharing session over
/// `data_dir` until Ctrl-C, crediting redeemed Cashu tokens into `htree-cashu`.
pub(crate) async fn run_paid_share_session(
    base_config: &Config,
    data_dir: &Path,
    opts: PaidShareOptions,
) -> Result<()> {
    let mut cfg = base_config.clone();
    cfg.server.enable_fips = true;

    let existing = cfg.paid_retrieval.provider.clone();
    let existing_tariff = existing.as_ref().and_then(|p| p.tariff.clone());
    let tariff = Some(PaidTariffConfig {
        msat: opts
            .price_msat
            .or_else(|| existing_tariff.as_ref().and_then(|t| t.msat)),
        per_bytes: opts
            .price_per_bytes
            .or_else(|| existing_tariff.as_ref().and_then(|t| t.per_bytes)),
        min_msat: opts
            .min_price_msat
            .or_else(|| existing_tariff.as_ref().and_then(|t| t.min_msat)),
    });
    let mints = if !opts.mints.is_empty() {
        opts.mints
    } else if let Some(prev) = existing.as_ref().filter(|p| !p.mints.is_empty()) {
        prev.mints.clone()
    } else {
        cfg.cashu.accepted_mints.clone()
    };
    cfg.paid_retrieval.provider = Some(PaidProviderConfig {
        tariff,
        mints,
        min_topup_sat: opts
            .min_topup_sat
            .or_else(|| existing.as_ref().map(|p| p.min_topup_sat))
            .unwrap_or(1),
        grace_msat: opts
            .grace_msat
            .or_else(|| existing.as_ref().map(|p| p.grace_msat))
            .unwrap_or(0),
        ledger_dir: existing.as_ref().and_then(|p| p.ledger_dir.clone()),
        paying_only: opts.paying_only || existing.as_ref().is_some_and(|p| p.paying_only),
        http: false,
        lock: existing.as_ref().and_then(|p| p.lock.clone()),
        forward: existing.as_ref().is_some_and(|p| p.forward),
        forward_markup_msat: existing
            .as_ref()
            .map_or(0, |p| p.forward_markup_msat),
        forward_max_htl: existing.as_ref().map_or(6, |p| p.forward_max_htl),
    });

    let (keys, _) = ensure_keys()?;
    let store = Arc::new(HashtreeStore::new(data_dir)?);
    let fips = start_daemon_fips_transport(&cfg, &keys, Arc::clone(&store), Vec::new())
        .await?
        .context("Failed to start embedded FIPS endpoint for paid sharing")?;

    let paid = match start_daemon_with_keys(
        &cfg,
        data_dir,
        &cfg.server.bind_address,
        Some(&fips),
        &store,
        Some(&keys),
    )
    .await?
    {
        Some(paid) => paid,
        None => {
            fips.shutdown().await;
            bail!("Paid retrieval provider could not be initialized");
        }
    };

    let status = paid.status();
    let tariff_json = &status["provider"]["tariff"];
    let mode = if status["provider"]["paying_only"].as_bool() == Some(true) {
        "paid-only (hashtree.paid-blob/1)"
    } else {
        "free + paid (hashtree.blob/1 + hashtree.paid-blob/1)"
    };
    if let Some(label) = &opts.label {
        eprintln!("Sharing {label} on Hashtree FIPS network ({mode})");
    } else {
        eprintln!("Sharing local Hashtree store on FIPS network ({mode})");
    }
    eprintln!("FIPS identity: {}", fips.endpoint_npub);
    eprintln!(
        "Tariff: {} msat / {} bytes (min {} msat/blob). Press Ctrl-C to stop.",
        tariff_json["msat"].as_u64().unwrap_or(1),
        tariff_json["per_bytes"].as_u64().unwrap_or(10_240),
        tariff_json["min_msat"].as_u64().unwrap_or(10),
    );

    let mut tick = tokio::time::interval(Duration::from_secs(10));
    tick.tick().await;
    let mut last_held = 0i64;
    let mut last_accounts = 0u64;
    loop {
        tokio::select! {
            sig = tokio::signal::ctrl_c() => {
                sig?;
                break;
            }
            _ = tick.tick() => {
                let st = paid.status();
                let accounts = st["provider"]["accounts"].as_u64().unwrap_or(0);
                let held_msat = st["provider"]["held_msat"].as_i64().unwrap_or(0);
                if accounts != last_accounts || held_msat != last_held {
                    eprintln!(
                        "Paid sharing status: {accounts} buyer account(s), {:.3} sat held",
                        held_msat as f64 / 1_000.0
                    );
                    last_accounts = accounts;
                    last_held = held_msat;
                }
            }
        }
    }

    paid.shutdown().await;
    fips.shutdown().await;
    Ok(())
}

async fn print_status(config: &Config, data_dir: &std::path::Path, addr: &str) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .context("Failed to build HTTP client")?;
    let url = format!("http://{addr}/api/status");
    let running = match client.get(&url).send().await {
        Ok(response) if response.status().is_success() => {
            Some(response.json::<serde_json::Value>().await?)
        }
        _ => None,
    };
    let (heading, paid) = match running {
        Some(status) => (
            format!("Paid retrieval (daemon at {addr}):"),
            status["paid_retrieval"].clone(),
        ),
        None => (
            "Paid retrieval (daemon not running; from the account files):".to_string(),
            offline_status(config, data_dir)?,
        ),
    };
    if paid.is_null() {
        println!("Paid retrieval is not configured ([paid_retrieval] in config.toml).");
        return Ok(());
    }
    println!("{heading}");
    for line in format_paid_status(&paid) {
        println!("{line}");
    }
    Ok(())
}

async fn run_settle(config: &Config, data_dir: &std::path::Path) -> Result<()> {
    // Before anything binds: the daemon may hold the accounts and its identity.
    ensure_accounts_free(config, data_dir)?;
    let wallet_mints = &config.cashu.accepted_mints;
    let settings =
        PaidRetrievalSettings::from_config(&config.paid_retrieval, wallet_mints, data_dir)?;
    let Some(client) = settings.and_then(|settings| settings.client) else {
        bail!("no provider is configured in [paid_retrieval.client]");
    };
    let helper = CashuHelperClient::discover(data_dir)
        .context("Paid retrieval needs the htree-cashu wallet helper")?;
    let wallet = Arc::new(CashuWallet::new(helper, client.policy.mints.clone()));
    let over_fips = client.discover_fips_peers
        || config
            .paid_retrieval
            .client_provider_npubs()
            .next()
            .is_some();
    let fips = if over_fips {
        // The daemon's identity: over FIPS the account is that identity.
        let (keys, _) = ensure_keys()?;
        let store = Arc::new(HashtreeStore::new(data_dir)?);
        start_daemon_fips_transport(config, &keys, store, Vec::new()).await?
    } else {
        None
    };
    let settled = settle(config, data_dir, fips.as_ref(), wallet).await;
    if let Some(fips) = &fips {
        fips.shutdown().await;
    }
    let mut failed = 0;
    for (provider, result) in settled? {
        match result {
            Ok(()) => println!("{provider}: settled"),
            Err(error) => {
                failed += 1;
                println!("{provider}: {error}");
            }
        }
    }
    if failed > 0 {
        bail!("{failed} provider(s) could not be settled");
    }
    Ok(())
}
