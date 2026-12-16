//! Paid BitTorrent (`ht_pay`) configuration, seller identity management, and
//! wallet/ledger wiring for `htree torrent`.

use std::collections::HashSet;
use std::fs::{self, File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use cashu_service::CashuHelperClient;
use hashtree_bittorrent::{
    PaidClientConfig, PaidPeerStats, PaidSeedConfig, SellerIdentity, SellerPublicKey,
};
use hashtree_cli::{
    config::Config,
    paid_retrieval::{
        FileSpendStore, DEFAULT_MAX_LOSS_MSAT, DEFAULT_MAX_PREPAID_MSAT,
        DEFAULT_MAX_REDEEM_FEE_MSAT, DEFAULT_MAX_TARIFF, DEFAULT_MAX_TOKEN_FEE_SAT,
        DEFAULT_SPENDING_LIMIT_SAT, DEFAULT_TARIFF, DEFAULT_TOPUP_SAT, PAID_RETRIEVAL_DIR,
    },
};
use hashtree_paid_retrieval::{
    BytePrice, CashuReceiver, CashuWallet, ClientPolicy, FileLedgerStore, LimitedWallet,
    PaidSeller, PaymentReceiver, ProviderConfig, RetrievalWallet, SpendingLimit, Tariff,
};

use super::torrent_args::{PaidClientArgs, PaidSeedArgs};

pub(crate) struct PaidClientHandle {
    pub config: PaidClientConfig,
    _lock: File,
}

pub(crate) fn build_seed_config(data_dir: &Path, args: &PaidSeedArgs) -> Result<PaidSeedConfig> {
    let config = Config::load()?;
    let helper = CashuHelperClient::discover(data_dir)
        .context("Paid BitTorrent seeding needs the htree-cashu wallet helper")?;
    build_seed_config_with_receiver(
        data_dir,
        &config,
        args,
        Arc::new(CashuReceiver::new(helper)),
    )
}

pub(crate) fn build_seed_config_with_receiver(
    data_dir: &Path,
    config: &Config,
    args: &PaidSeedArgs,
    receiver: Arc<dyn PaymentReceiver>,
) -> Result<PaidSeedConfig> {
    let section = config.paid_retrieval.provider.as_ref();
    let cfg_tariff = section.and_then(|p| p.tariff.as_ref());
    let tariff = Tariff {
        rate: BytePrice::new(
            args.price_msat
                .or_else(|| cfg_tariff.and_then(|t| t.msat))
                .unwrap_or(DEFAULT_TARIFF.rate.msat),
            args.price_per_bytes
                .or_else(|| cfg_tariff.and_then(|t| t.per_bytes))
                .unwrap_or(DEFAULT_TARIFF.rate.per_bytes),
        ),
        min_msat: args
            .min_price_msat
            .or_else(|| cfg_tariff.and_then(|t| t.min_msat))
            .unwrap_or(DEFAULT_TARIFF.min_msat),
    };
    if tariff.rate.per_bytes == 0 {
        bail!("--price-per-bytes must be at least 1");
    }
    let min_topup_sat = args
        .min_topup_sat
        .or_else(|| section.map(|p| p.min_topup_sat))
        .unwrap_or(1);
    if min_topup_sat == 0 {
        bail!("--min-topup-sat must be at least 1");
    }

    let mints = choose_mints(
        &args.mint,
        section.map_or(&[][..], |p| p.mints.as_slice()),
        &config.cashu.accepted_mints,
    )?;

    let state_dir = data_dir.join(PAID_RETRIEVAL_DIR);
    fs::create_dir_all(&state_dir).context("failed to create paid-retrieval state directory")?;
    keep_dir_private(&state_dir)?;

    let key_path = args
        .seller_key_file
        .clone()
        .unwrap_or_else(|| state_dir.join("bittorrent-seller.key"));
    let identity = load_or_create_seller_identity(&key_path)?;

    let ledger_dir = args
        .ledger_dir
        .clone()
        .unwrap_or_else(|| state_dir.join("bittorrent-ledger"));
    fs::create_dir_all(&ledger_dir).context("failed to create paid BitTorrent ledger directory")?;
    keep_dir_private(&ledger_dir)?;
    let ledger = FileLedgerStore::open(&ledger_dir).context(
        "failed to open paid BitTorrent ledger (is another paid seeder using this directory?)",
    )?;

    let mut provider_cfg = ProviderConfig::new(tariff, mints);
    provider_cfg.min_topup_sat = min_topup_sat;
    // BitTorrent peers are unauthenticated strangers; always enforce zero grace.
    provider_cfg.grace_msat = 0;

    let seller = PaidSeller::open(receiver, provider_cfg, Arc::new(ledger))
        .context("failed to load paid BitTorrent seller ledger")?;
    Ok(PaidSeedConfig::new(seller, identity).with_paying_only(!args.allow_free_peers))
}

pub(crate) fn build_client_config(
    data_dir: &Path,
    args: &PaidClientArgs,
) -> Result<PaidClientHandle> {
    let config = Config::load()?;
    let mints = choose_mints(
        &args.mint,
        config
            .paid_retrieval
            .client
            .as_ref()
            .map_or(&[][..], |c| c.mints.as_slice()),
        &config.cashu.accepted_mints,
    )?;
    let helper = CashuHelperClient::discover(data_dir)
        .context("Paid BitTorrent downloads need the htree-cashu wallet helper")?;
    let wallet: Arc<dyn RetrievalWallet> = Arc::new(CashuWallet::new(helper, mints));
    build_client_config_with_wallet(data_dir, &config, args, wallet)
}

pub(crate) fn build_client_config_with_wallet(
    data_dir: &Path,
    config: &Config,
    args: &PaidClientArgs,
    wallet: Arc<dyn RetrievalWallet>,
) -> Result<PaidClientHandle> {
    let section = config.paid_retrieval.client.as_ref();
    let cfg_tariff = section.and_then(|c| c.max_tariff.as_ref());
    let mints = choose_mints(
        &args.mint,
        section.map_or(&[][..], |c| c.mints.as_slice()),
        &config.cashu.accepted_mints,
    )?;
    let policy = ClientPolicy {
        max_tariff: Tariff {
            rate: BytePrice::new(
                args.max_price_msat
                    .or_else(|| cfg_tariff.and_then(|t| t.msat))
                    .unwrap_or(DEFAULT_MAX_TARIFF.rate.msat),
                args.max_price_per_bytes
                    .or_else(|| cfg_tariff.and_then(|t| t.per_bytes))
                    .unwrap_or(DEFAULT_MAX_TARIFF.rate.per_bytes),
            ),
            min_msat: args
                .max_min_price_msat
                .or_else(|| cfg_tariff.and_then(|t| t.min_msat))
                .unwrap_or(DEFAULT_MAX_TARIFF.min_msat),
        },
        mints,
        topup_sat: args
            .topup_sat
            .or_else(|| section.and_then(|c| c.topup_sat))
            .unwrap_or(DEFAULT_TOPUP_SAT),
        max_prepaid_msat: args
            .max_prepaid_msat
            .or_else(|| section.and_then(|c| c.max_prepaid_msat))
            .unwrap_or(DEFAULT_MAX_PREPAID_MSAT),
        max_loss_msat: args
            .max_loss_msat
            .or_else(|| section.and_then(|c| c.max_loss_msat))
            .unwrap_or(DEFAULT_MAX_LOSS_MSAT),
        max_token_fee_sat: section
            .and_then(|c| c.max_token_fee_sat)
            .unwrap_or(DEFAULT_MAX_TOKEN_FEE_SAT),
        max_redeem_fee_msat: section
            .and_then(|c| c.max_redeem_fee_msat)
            .unwrap_or(DEFAULT_MAX_REDEEM_FEE_MSAT),
        request_timeout: ClientPolicy::default().request_timeout,
    };
    if policy.max_tariff.rate.per_bytes == 0 {
        bail!("--max-price-per-bytes must be at least 1");
    }
    if policy.topup_sat == 0 {
        bail!("--topup-sat must be at least 1");
    }
    if policy.topup_sat.saturating_mul(1_000) > policy.max_prepaid_msat {
        bail!("--topup-sat exceeds what --max-prepaid-msat allows one seller to hold");
    }
    let expected_seller = match args.seller_key.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(text) => Some(
            SellerPublicKey::from_hex(text).context("invalid --seller-key (expected 64 hex)")?,
        ),
    };
    let spending_limit_sat = args
        .spending_limit_sat
        .or_else(|| section.and_then(|c| c.spending_limit_sat))
        .unwrap_or(DEFAULT_SPENDING_LIMIT_SAT);

    let state_dir = data_dir.join(PAID_RETRIEVAL_DIR);
    let (accounts_dir, lock) = lock_bittorrent_accounts(&state_dir)?;
    let spend_store = Arc::new(FileSpendStore::new(state_dir.join("bittorrent-spent")));
    let spent_sat = spend_store
        .load()
        .context("failed to read paid BitTorrent spending record")?;
    let limit = SpendingLimit::with_store(spending_limit_sat, spent_sat, spend_store);
    let limited_wallet: Arc<dyn RetrievalWallet> = Arc::new(LimitedWallet::new(wallet, limit));

    let mut client = PaidClientConfig::new(limited_wallet, policy)
        .with_account_dir(accounts_dir)
        .with_prefer_v2_blocks(args.prefer_v2_blocks);
    if let Some(seller) = expected_seller {
        client = client.with_expected_seller(seller);
    }
    Ok(PaidClientHandle {
        config: client,
        _lock: lock,
    })
}

pub(crate) fn format_payment_summary(stats: &[PaidPeerStats]) -> Option<String> {
    let mut units = 0u64;
    let mut charged_msat = 0u64;
    let mut sellers = 0usize;
    for peer in stats {
        if peer.stats.blobs > 0 || peer.charged_msat > 0 {
            units = units.saturating_add(peer.stats.blobs);
            charged_msat = charged_msat.saturating_add(peer.charged_msat);
            sellers += 1;
        }
    }
    if sellers == 0 {
        return None;
    }
    Some(format!(
        "Paid BitTorrent: {units} verified unit(s), {charged_msat} msat charged across {sellers} seller(s)."
    ))
}

fn choose_mints(
    cli_mints: &[String],
    section_mints: &[String],
    wallet_mints: &[String],
) -> Result<Vec<String>> {
    let normalize = |list: &[String]| -> Vec<String> {
        let mut seen = HashSet::new();
        list.iter()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty() && seen.insert(m.clone()))
            .collect()
    };
    for candidate in [cli_mints, section_mints, wallet_mints] {
        let chosen = normalize(candidate);
        if !chosen.is_empty() {
            return Ok(chosen);
        }
    }
    bail!(
        "no Cashu mint configured; pass --mint <url> or add one with `htree cashu mint add <url>`"
    );
}

fn load_or_create_seller_identity(path: &Path) -> Result<SellerIdentity> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing to read seller key through symlink {}",
                    path.display()
                );
            }
            let text = fs::read_to_string(path)
                .with_context(|| format!("failed to read seller key {}", path.display()))?;
            let bytes = hex::decode(text.trim())
                .with_context(|| format!("seller key {} is not valid hex", path.display()))?;
            let key: [u8; 32] = bytes.try_into().map_err(|_| {
                anyhow::anyhow!("seller key {} must be 32 bytes (64 hex)", path.display())
            })?;
            Ok(SellerIdentity::from_bytes(key))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            fs::create_dir_all(parent)?;
            keep_dir_private(parent)?;
            let identity = SellerIdentity::generate();
            let mut temp = tempfile::Builder::new()
                .prefix(".bittorrent-seller-")
                .tempfile_in(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                temp.as_file()
                    .set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            writeln!(temp.as_file_mut(), "{}", hex::encode(identity.to_bytes()))?;
            temp.as_file().sync_all()?;
            match temp.persist_noclobber(path) {
                Ok(_) => Ok(identity),
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    load_or_create_seller_identity(path)
                }
                Err(e) => Err(e.error)
                    .with_context(|| format!("failed to save seller key {}", path.display())),
            }
        }
        Err(err) => Err(err).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

fn lock_bittorrent_accounts(state_dir: &Path) -> Result<(PathBuf, File)> {
    let accounts_dir = state_dir.join("bittorrent-accounts");
    fs::create_dir_all(&accounts_dir)
        .context("failed to create paid BitTorrent account directory")?;
    keep_dir_private(state_dir)?;
    keep_dir_private(&accounts_dir)?;
    let lock = File::create(state_dir.join("bittorrent-accounts.lock"))
        .context("failed to open paid BitTorrent account lock")?;
    match lock.try_lock() {
        Ok(()) => Ok((accounts_dir, lock)),
        Err(TryLockError::WouldBlock) => bail!(
            "paid BitTorrent accounts in {} are in use by another htree process",
            accounts_dir.display()
        ),
        Err(err) => Err(err).context("failed to lock paid BitTorrent account directory"),
    }
}

fn keep_dir_private(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set private permissions on {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashtree_bittorrent::{Format, Metadata, NetworkOptions, Seed, Snapshot, Torrent};
    use hashtree_cli::paid_retrieval::PaidProviderConfig;
    use hashtree_core::{HashTree, HashTreeConfig, MemoryStore};
    use hashtree_paid_retrieval::test_support::{FakeMint, FakeReceiver, FakeWallet, MINT};
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread")]
    async fn torrent_paid_cli_builders_enforce_zero_grace_persist_key_and_complete_transfer() {
        let dir = tempfile::tempdir().unwrap();
        let seed_dir = dir.path().join("seed-data");
        let buyer_dir = dir.path().join("buyer-data");

        // Even if the daemon provider config sets grace_msat > 0 for FIPS peers,
        // BitTorrent seeding MUST still enforce zero grace for strangers.
        let mut cfg = Config::default();
        cfg.cashu.accepted_mints = vec![MINT.into()];
        cfg.paid_retrieval.provider = Some(PaidProviderConfig {
            tariff: None,
            mints: vec![],
            min_topup_sat: 1,
            grace_msat: 5_000,
            ledger_dir: None,
            paying_only: true,
            http: false,
            lock: None,
            forward: false,
            forward_markup_msat: 0,
            forward_max_htl: 6,
        });

        let mint = Arc::new(FakeMint::default());
        let seed_args = PaidSeedArgs {
            paid: true,
            price_msat: Some(1),
            price_per_bytes: Some(1024),
            min_price_msat: Some(25),
            ..Default::default()
        };
        let seed_cfg =
            build_seed_config_with_receiver(&seed_dir, &cfg, &seed_args, FakeReceiver::new(&mint))
                .unwrap();
        assert_eq!(seed_cfg.seller.config().grace_msat, 0);
        let seller_key = seed_cfg.identity.public_key();
        // Reloading seller identity returns the exact same static key.
        let key_path = seed_dir
            .join(PAID_RETRIEVAL_DIR)
            .join("bittorrent-seller.key");
        assert_eq!(
            load_or_create_seller_identity(&key_path)
                .unwrap()
                .public_key(),
            seller_key
        );

        let payload: Vec<u8> = (0..65_536).map(|i| ((i * 29 + 7) % 256) as u8).collect();
        let store = Arc::new(MemoryStore::new());
        let tree = HashTree::new(HashTreeConfig::new(store.clone()).with_chunk_size(4096));
        let (cid, _) = tree.put(&payload).await.unwrap();
        let snap = Snapshot::new(store, cid, "cli-paid.bin", true)
            .await
            .unwrap();
        let meta = Metadata::create(snap, Format::Hybrid, 32768).await.unwrap();
        let torrent_bytes = meta.torrent_bytes().unwrap();

        let seed = Seed::start_paid(meta, NetworkOptions::default(), seed_cfg)
            .await
            .unwrap();
        let port = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let p = seed.stats().await.unwrap().port;
                if p != 0 {
                    return p;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        let client_args = PaidClientArgs {
            pay: true,
            seller_key: Some(seller_key.to_hex()),
            topup_sat: Some(5),
            max_prepaid_msat: Some(10_000),
            spending_limit_sat: Some(50),
            ..Default::default()
        };
        let wallet = FakeWallet::funded(&mint, 20);
        let client_handle =
            build_client_config_with_wallet(&buyer_dir, &cfg, &client_args, wallet.clone())
                .unwrap();

        let torrent = Torrent::open_paid(
            Metadata::parse(&torrent_bytes).unwrap(),
            NetworkOptions {
                peers: vec![format!("127.0.0.1:{port}").parse().unwrap()],
                timeout: Duration::from_secs(15),
                ..Default::default()
            },
            client_handle.config,
        )
        .await
        .unwrap();

        let got = torrent.read_range(0, 1000, 4000).await.unwrap();
        assert_eq!(got, payload[1000..5000]);
        let stats = torrent.paid_stats();
        let summary = format_payment_summary(&stats).expect("summary present after payment");
        assert!(summary.contains("1 verified unit(s)"));
        assert!(summary.contains("32 msat charged"));
        assert_eq!(wallet.payments(), 1);
        let spent =
            FileSpendStore::new(buyer_dir.join(PAID_RETRIEVAL_DIR).join("bittorrent-spent"))
                .load()
                .unwrap();
        assert_eq!(spent, 5);
    }
}
