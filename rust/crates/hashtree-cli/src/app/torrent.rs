use std::{
    collections::HashMap,
    io::{Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use hashtree_bittorrent::{
    create_torrent_from_snapshot, is_magnet_or_infohash, parse_torrent_bytes, PureEngineOptions,
    PureFormat, PureMetadata, PureTorrentEngine, Snapshot, MAX_TORRENT_FILE_BYTES,
};
#[cfg(feature = "bittorrent")]
use hashtree_bittorrent::{Format, Metadata, Seed, Torrent, MAX_METADATA_BYTES};
use hashtree_cli::{
    cashu_helper::DurableCashuHelperClient,
    config::{ensure_keys, Config},
    HashtreeStore, NostrResolverConfig, NostrRootResolver, NostrToBech32, RootResolver,
    PRIORITY_OTHER,
};
use hashtree_core::{from_hex, nhash_decode, Cid, HashTreeConfig};
use hashtree_nvpn_exit::{
    discover_paid_exit_market, fetch_mint_active_sat_keyset, inverse_value_after_fees,
    normalize_mint_url, rank_automatic_exit_offers, reclaim_pending_spilman_channels, CashuFunder,
    DirectNetTransport, ExitError, ExitSessionOptions, ExitSessionPool, FileReclaimStore,
    NetTransport, PaidExitOffer, StaticTokenFunder,
};
use hashtree_paid_retrieval::DurableCashuClient;

#[cfg(feature = "bittorrent")]
use super::torrent_args::{PaidClientArgs, PaidSeedArgs};
#[cfg(feature = "bittorrent")]
use super::torrent_paid::{
    build_client_config, build_seed_config, format_payment_summary, PaidClientHandle,
};
use super::{
    paid::{run_paid_share_session, PaidShareOptions},
    run::format_cid_for_display,
    torrent_args::{
        NetworkArgs, NvpnExitArgs, SharePaidArgs, SnapshotArgs, TorrentCommand, TorrentFormat,
    },
    torrent_bridge::{
        index_bridge_after_import, publish_nip35_announcement, try_hashtree_get,
        try_hashtree_import, try_hashtree_inspect,
    },
};

/// Bridges `hashtree-nvpn-exit::CashuFunder` to `htree-cashu` (`DurableCashuHelperClient`).
struct HtreeCashuFunder {
    helper: DurableCashuHelperClient,
    allowed_mints: Vec<String>,
}

impl HtreeCashuFunder {
    fn discover(data_dir: &Path, config: &Config) -> Result<Self> {
        let helper = DurableCashuHelperClient::discover(data_dir).context(
            "Nostr VPN paid exits need the htree-cashu wallet helper (or pass --cashu-token)",
        )?;
        let allowed_mints: Vec<String> = config
            .cashu
            .accepted_mints
            .iter()
            .filter_map(|m| normalize_mint_url(m))
            .collect();
        Ok(Self {
            helper,
            allowed_mints,
        })
    }
}

#[async_trait]
impl CashuFunder for HtreeCashuFunder {
    async fn fund_exit_channel(
        &self,
        offer: &PaidExitOffer,
        amount_sat: u64,
    ) -> hashtree_nvpn_exit::Result<String> {
        // Intersect offer mints with wallet accepted mints (or try offer mints if wallet list empty).
        let candidates: Vec<&String> = if self.allowed_mints.is_empty() {
            offer.accepted_mints.iter().collect()
        } else {
            offer
                .accepted_mints
                .iter()
                .filter(|m| self.allowed_mints.contains(*m))
                .collect()
        };
        if candidates.is_empty() {
            return Err(ExitError::Funding(format!(
                "none of exit {}'s accepted mints ({:?}) match configured Cashu mints ({:?}); add a mint with `htree cashu mint add <url>` or pass --cashu-token",
                offer.seller_npub, offer.accepted_mints, self.allowed_mints
            )));
        }

        let mut last_err = None;
        for mint in candidates {
            let bal = match self.helper.mint_balance(mint).await {
                Ok(b) => b.balance_sat,
                Err(_) => continue,
            };
            if bal == 0 {
                continue;
            }
            // Account for two-stage Spilman mint swap fees when requesting funds.
            let target_sat = match fetch_mint_active_sat_keyset(mint).await {
                Ok(ks) => {
                    let s1 = inverse_value_after_fees(amount_sat, &ks, 0).unwrap_or(amount_sat);
                    let raw = inverse_value_after_fees(s1, &ks, 0).unwrap_or(s1);
                    raw.min(bal)
                }
                Err(_) => amount_sat.min(bal),
            };
            if target_sat == 0 {
                continue;
            }
            let req_id = format!("nvpn-exit-{}", uuid::Uuid::new_v4());
            match self
                .helper
                .send_request(&req_id, mint, target_sat, 2, "nvpn-exit")
                .await
            {
                Ok(sent) => return Ok(sent.token),
                Err(err) => {
                    last_err = Some(ExitError::Funding(format!(
                        "htree-cashu send from {mint} failed: {err}"
                    )));
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            ExitError::Funding(format!(
                "no funded Cashu balance on any mint accepted by exit {} ({:?}); fund wallet with `htree cashu` or pass --cashu-token",
                offer.seller_npub, offer.accepted_mints
            ))
        }))
    }

    async fn available_balance_sat(&self, offer: &PaidExitOffer) -> Option<u64> {
        let candidates: Vec<&String> = if self.allowed_mints.is_empty() {
            offer.accepted_mints.iter().collect()
        } else {
            offer
                .accepted_mints
                .iter()
                .filter(|m| self.allowed_mints.contains(*m))
                .collect()
        };
        let mut best: u64 = 0;
        for mint in candidates {
            if let Ok(b) = self.helper.mint_balance(mint).await {
                best = best.max(b.balance_sat);
            }
        }
        (best > 0).then_some(best)
    }

    async fn deposit_token(
        &self,
        mint_url: &str,
        token: &str,
        _amount_sat: u64,
    ) -> hashtree_nvpn_exit::Result<()> {
        if mint_url.is_empty() || token.is_empty() {
            return Ok(());
        }
        self.helper
            .receive_reconcile(mint_url, token, "nvpn-exit-reclaim")
            .await
            .map(|_| ())
            .map_err(|e| ExitError::Funding(format!("failed depositing reclaimed token: {e}")))
    }
}

pub(crate) async fn run(data_dir: PathBuf, command: TorrentCommand) -> Result<()> {
    match command {
        TorrentCommand::Exits {
            relay,
            max_price_msat_per_gb,
            timeout,
            json,
        } => run_exits(relay, max_price_msat_per_gb, timeout, json).await,

        TorrentCommand::Reclaim {
            min_close_age_secs,
            print_tokens,
        } => run_reclaim(&data_dir, min_close_age_secs, print_tokens).await,

        TorrentCommand::Inspect {
            torrent,
            network,
            nvpn,
        } => {
            if !is_magnet_or_infohash(&torrent) && !nvpn.enabled() {
                let metadata = read_pure_metadata(Path::new(&torrent))?;
                print_pure_metadata_json(&metadata)?;
                return Ok(());
            }
            if !network.no_hashtree {
                if let Ok(Some(meta)) = try_hashtree_inspect(&data_dir, &torrent, true).await {
                    print_pure_metadata_json(&meta)?;
                    return Ok(());
                }
            }
            let (engine, pool, static_funder) =
                open_pure_engine(&data_dir, &torrent, &network, &nvpn).await?;
            let meta = engine
                .wait_for_metadata(Duration::from_secs(network.timeout))
                .await?;
            print_pure_metadata_json(&meta)?;
            teardown_pure_session(&data_dir, engine, pool, static_funder).await;
            Ok(())
        }

        TorrentCommand::Export {
            snapshot,
            output,
            announce,
        } => {
            let allow_plaintext = snapshot.allow_plaintext;
            let (metadata, store, cid) = prepare_pure_export(&data_dir, snapshot).await?;
            write_new(&output, metadata.torrent_bytes()?)?;
            if let Ok(indexed) =
                index_bridge_after_import(store, &metadata, &cid, None, None, allow_plaintext).await
            {
                if announce {
                    match publish_nip35_announcement(&metadata, &cid, None, &indexed).await {
                        Ok(n) => eprintln!("Published NIP-35 listing to {n} relay(s)."),
                        Err(err) => eprintln!("Warning: NIP-35 announce failed: {err}"),
                    }
                }
            }
            println!("{}", metadata.magnet());
            Ok(())
        }

        #[cfg(feature = "bittorrent")]
        TorrentCommand::Seed {
            snapshot,
            output,
            network,
            paid,
        } => run_libtorrent_seed(data_dir, snapshot, output, network, paid).await,

        TorrentCommand::Get {
            source,
            file,
            offset,
            length,
            output,
            network,
            nvpn,
            #[cfg(feature = "bittorrent")]
            paid,
        } => {
            #[cfg(feature = "bittorrent")]
            let native = !nvpn.enabled() && should_use_libtorrent(&network, &paid);
            let lookup = !network.no_hashtree;
            // A bare hybrid/v2 magnet has a deterministic Hashtree lookup even
            // when the native client has no peers or discovery configured.
            #[cfg(feature = "bittorrent")]
            let lookup = lookup
                && (!native
                    || (!paid.pay
                        && network.peer.is_empty()
                        && !network.dht
                        && !network.trackers
                        && hashtree_bittorrent::parse_magnet(&source)
                            .is_ok_and(|m| m.info_hash_v2.is_some() && m.peers.is_empty())));
            if lookup {
                if try_hashtree_get(
                    &data_dir,
                    &source,
                    &file,
                    offset,
                    length,
                    output.as_deref(),
                    true,
                )
                .await?
                {
                    return Ok(());
                }
            }
            #[cfg(feature = "bittorrent")]
            if native {
                return run_libtorrent_get(
                    data_dir, source, file, offset, length, output, network, paid,
                )
                .await;
            }
            run_pure_get(
                &data_dir, &source, &file, offset, length, output, &network, &nvpn,
            )
            .await
        }

        TorrentCommand::Import {
            source,
            file,
            unencrypted,
            publish,
            announce,
            share_paid,
            share,
            network,
            nvpn,
            #[cfg(feature = "bittorrent")]
            paid,
        } => {
            #[cfg(feature = "bittorrent")]
            if !nvpn.enabled()
                && file.is_some()
                && publish.is_none()
                && !announce
                && !share_paid
                && should_use_libtorrent(&network, &paid)
            {
                return run_libtorrent_import(
                    data_dir,
                    source,
                    file.unwrap(),
                    unencrypted,
                    network,
                    paid,
                )
                .await;
            }
            let (cid, size) = run_pure_import(
                &data_dir,
                &source,
                file.as_deref(),
                unencrypted,
                publish.as_deref(),
                announce,
                &network,
                &nvpn,
            )
            .await?;
            let display = format_cid_for_display(&cid);
            println!("{display}");
            eprintln!("Imported and pinned {size} bytes.");
            if share_paid {
                let config = Config::load()?;
                run_paid_share_session(&config, &data_dir, share_opts(share, Some(display)))
                    .await?;
            }
            Ok(())
        }

        TorrentCommand::Share {
            source,
            file,
            unencrypted,
            publish,
            announce,
            share,
            network,
            nvpn,
        } => {
            let store = Arc::new(HashtreeStore::new(&data_dir)?);
            let label = if let Ok(cid) = immutable_cid(&source) {
                if store.blob_size(&cid.hash)?.is_none() {
                    bail!(
                        "content {} is not in local hashtree storage; import or fetch it first",
                        format_cid_for_display(&cid)
                    );
                }
                pin(&store, &cid)?;
                if let Some(ref_name) = publish.as_deref() {
                    publish_root_ref(ref_name, &cid).await?;
                }
                format_cid_for_display(&cid)
            } else {
                let (cid, size) = run_pure_import(
                    &data_dir,
                    &source,
                    file.as_deref(),
                    unencrypted,
                    publish.as_deref(),
                    announce,
                    &network,
                    &nvpn,
                )
                .await?;
                let display = format_cid_for_display(&cid);
                println!("{display}");
                eprintln!("Imported and pinned {size} bytes.");
                display
            };
            drop(store);
            let config = Config::load()?;
            run_paid_share_session(&config, &data_dir, share_opts(share, Some(label))).await
        }

        TorrentCommand::Watch { path, once, json } => {
            let store = Arc::new(HashtreeStore::new(&data_dir)?);
            let fs_seeds = Arc::new(hashtree_cli::fs_seed::FsSeedStore::open(&data_dir)?);
            store.set_fs_seed_store(Some(Arc::clone(&fs_seeds)));
            if path.is_dir() && !once {
                fs_seeds.add_watch_dir(path.clone())?;
                let added = fs_seeds.scan_watch_dirs(&store, None).await?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "watchDir": path,
                            "newlyIndexed": added,
                            "totalTorrents": fs_seeds.list_sources().len(),
                            "totalIndexedBytes": fs_seeds.total_indexed_bytes(),
                        }))?
                    );
                } else {
                    println!(
                        "Registered watch dir {} ({added} newly indexed, {} total seeded).",
                        path.display(),
                        fs_seeds.list_sources().len()
                    );
                }
            } else {
                let rec = fs_seeds
                    .index_path_zero_copy(
                        &store,
                        &path,
                        hashtree_cli::fs_seed::SeedSourceKind::Manual,
                        None,
                    )
                    .await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&rec)?);
                } else {
                    println!(
                        "Indexed {} zero-copy ({} bytes, {} chunks) -> {}",
                        rec.name,
                        rec.size_bytes,
                        rec.chunk_count,
                        rec.nhash.as_deref().unwrap_or("-")
                    );
                }
            }
            Ok(())
        }

        TorrentCommand::Seedbox { action } => {
            use super::torrent_args::SeedboxCommand;
            let fs_seeds = Arc::new(hashtree_cli::fs_seed::FsSeedStore::open(&data_dir)?);
            match action {
                SeedboxCommand::List { json } => {
                    let list = fs_seeds.list_sources();
                    if json {
                        println!("{}", serde_json::to_string_pretty(&list)?);
                    } else if list.is_empty() {
                        println!(
                            "No seeded torrents indexed yet. Run `htree torrent watch <dir>`."
                        );
                    } else {
                        for item in list {
                            println!(
                                "{}  {:12}  {:>10} B  served {:>10} B  {}  {}",
                                item.id,
                                item.status,
                                item.size_bytes,
                                item.bytes_served,
                                item.name,
                                item.nhash.as_deref().unwrap_or("")
                            );
                        }
                    }
                    Ok(())
                }
                SeedboxCommand::Scan { json } => {
                    let store = Arc::new(HashtreeStore::new(&data_dir)?);
                    store.set_fs_seed_store(Some(Arc::clone(&fs_seeds)));
                    let added = fs_seeds.scan_watch_dirs(&store, None).await?;
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "newlyIndexed": added,
                                "totalTorrents": fs_seeds.list_sources().len(),
                            }))?
                        );
                    } else {
                        println!("Scanned watch dirs: {added} newly indexed.");
                    }
                    Ok(())
                }
                SeedboxCommand::Remove { id } => {
                    if fs_seeds.remove_source(&id, None)? {
                        println!("Removed {id} from seedbox index (disk files untouched).");
                    } else {
                        bail!("no seeded torrent found with id {id}");
                    }
                    Ok(())
                }
            }
        }
    }
}

fn share_opts(args: SharePaidArgs, label: Option<String>) -> PaidShareOptions {
    PaidShareOptions {
        paying_only: args.paying_only,
        mints: args.share_mint,
        price_msat: args.share_price_msat,
        price_per_bytes: args.share_price_per_bytes,
        min_price_msat: args.share_min_price_msat,
        min_topup_sat: args.share_min_topup_sat,
        grace_msat: args.share_grace_msat,
        label,
    }
}

async fn run_exits(
    relays: Vec<String>,
    max_price_msat_per_gb: u64,
    timeout_secs: u64,
    json_out: bool,
) -> Result<()> {
    let market =
        discover_paid_exit_market(&relays, Duration::from_secs(timeout_secs.max(1))).await?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let ranked = rank_automatic_exit_offers(
        &market.offers,
        &market.ratings,
        &[],
        &HashMap::new(),
        now_ms,
        max_price_msat_per_gb,
    );
    if json_out {
        let rows: Vec<serde_json::Value> = ranked
            .iter()
            .map(|o| {
                let r = market.ratings.get(&o.seller_pubkey);
                serde_json::json!({
                    "seller_npub": o.seller_npub,
                    "seller_pubkey": o.seller_pubkey,
                    "offer_id": o.offer_id,
                    "country": o.country,
                    "price_msat_per_gb": o.price_msat_per_gb,
                    "price_sat_per_gb": (o.price_msat_per_gb as f64) / 1000.0,
                    "max_channel_capacity_sat": o.max_channel_capacity_sat,
                    "free_probe_units": o.free_probe_units,
                    "rating_score": r.map(|x| x.score),
                    "rater_count": r.map(|x| x.rater_count).unwrap_or(0),
                    "accepted_mints": o.accepted_mints,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if ranked.is_empty() {
        eprintln!("No live Nostr VPN paid exit offers (kind 37196) found.");
        return Ok(());
    }
    for o in &ranked {
        let country = o.country.as_deref().unwrap_or("--");
        let rating = market
            .ratings
            .get(&o.seller_pubkey)
            .map(|r| format!("{:+} ({})", r.score, r.rater_count))
            .unwrap_or_else(|| "unrated".into());
        println!(
            "{}  {:>2}  {:>6.1} sat/GB  rating {:<10}  mints: {}",
            o.seller_npub,
            country,
            (o.price_msat_per_gb as f64) / 1000.0,
            rating,
            o.accepted_mints.join(", ")
        );
    }
    Ok(())
}

async fn run_reclaim(data_dir: &Path, min_close_age_secs: u64, print_tokens: bool) -> Result<()> {
    let store = FileReclaimStore::in_data_dir(data_dir);
    let helper =
        if print_tokens {
            None
        } else {
            Some(DurableCashuHelperClient::discover(data_dir).context(
                "Depositing reclaimed tokens needs htree-cashu (or pass --print-tokens)",
            )?)
        };
    let reclaimed = reclaim_pending_spilman_channels(
        &store,
        min_close_age_secs,
        |token, amount_sat, mint_url| {
            let helper = helper.clone();
            async move {
                if let Some(h) = helper {
                    h.receive_reconcile(&mint_url, &token, "nvpn-exit-reclaim")
                        .await
                        .map_err(|e| ExitError::Funding(e.to_string()))?;
                    eprintln!("Deposited {amount_sat} sat from {mint_url} into htree-cashu.");
                } else {
                    println!("{token}");
                    eprintln!("Reclaimed {amount_sat} sat from {mint_url}.");
                }
                Ok(())
            }
        },
    )
    .await?;
    let remaining = store.load()?.len();
    eprintln!(
        "Total reclaimed: {reclaimed} sat ({remaining} pending channel record(s) remaining)."
    );
    Ok(())
}

async fn open_pure_engine(
    data_dir: &Path,
    source: &str,
    network: &NetworkArgs,
    nvpn: &NvpnExitArgs,
) -> Result<(
    PureTorrentEngine,
    Option<Arc<ExitSessionPool>>,
    Option<Arc<StaticTokenFunder>>,
)> {
    let options = network.options();
    options.validate()?;

    let (transport, pool, static_funder): (
        Arc<dyn NetTransport>,
        Option<Arc<ExitSessionPool>>,
        Option<Arc<StaticTokenFunder>>,
    ) = if nvpn.enabled() {
        let config = Config::load().unwrap_or_default();
        let reclaim_store = FileReclaimStore::in_data_dir(data_dir);
        let (funder, static_ref): (Arc<dyn CashuFunder>, Option<Arc<StaticTokenFunder>>) =
            if let Some(tok) = &nvpn.cashu_token {
                let sf = Arc::new(StaticTokenFunder::new(tok.clone()));
                (sf.clone(), Some(sf))
            } else {
                let hf = Arc::new(HtreeCashuFunder::discover(data_dir, &config)?);
                (hf, None)
            };

        let mut relays = nvpn.exit_relays.clone();
        if relays.is_empty() && !config.nostr.relays.is_empty() {
            relays = config.nostr.relays.clone();
        }
        let session_opts = ExitSessionOptions {
            relays,
            fips_ws_seeds: nvpn.fips_seeds.clone(),
            preferred_sellers: nvpn.exits_preferred.clone(),
            desired_exits: nvpn.exits,
            max_price_msat_per_gb: nvpn.max_exit_price_msat_per_gb,
            max_capacity_sat: nvpn.exit_capacity_sat,
            discovery_timeout: Duration::from_secs(6),
            reclaim_store: Some(reclaim_store),
        };
        let pool = match ExitSessionPool::connect(funder, session_opts).await {
            Ok(pool) => pool,
            Err(err) => {
                if let Some(sf) = &static_ref {
                    for change in sf.take_change_tokens() {
                        eprintln!("Unused Cashu token/change (save it!): {change}");
                    }
                }
                return Err(err.into());
            }
        };
        let st = pool.stats();
        eprintln!(
            "Connected to Nostr VPN exit {} ({}, {:.1} sat/GB, cap {} sat)",
            st.seller_npub,
            st.country.as_deref().unwrap_or("--"),
            (st.price_msat_per_gb as f64) / 1000.0,
            st.capacity_sat
        );
        (pool.transport(), Some(pool), static_ref)
    } else {
        if network.peer.is_empty()
            && !network.dht
            && !network.trackers
            && network.web_seed.is_empty()
        {
            bail!(
                "no network discovery enabled: pass --via-nvpn (recommended for IP privacy) or explicit --peer / --dht / --trackers / --web-seed"
            );
        }
        let allow_private = network
            .peer
            .iter()
            .chain(&network.bootstrap)
            .any(|sa| match sa {
                SocketAddr::V4(v4) => !hashtree_bittorrent::is_routable_ipv4(*v4.ip(), false),
                SocketAddr::V6(_) => false,
            })
            || network
                .web_seed
                .iter()
                .any(|u| u.contains("127.0.0.1") || u.contains("localhost"));
        (DirectNetTransport::new(allow_private), None, None)
    };

    let initial_peers = network
        .peer
        .iter()
        .filter_map(|sa| match sa {
            SocketAddr::V4(v4) => Some(*v4),
            SocketAddr::V6(_) => None,
        })
        .collect();
    let bootstrap_nodes = network
        .bootstrap
        .iter()
        .filter_map(|sa| match sa {
            SocketAddr::V4(v4) => Some((v4.ip().to_string(), v4.port())),
            SocketAddr::V6(_) => None,
        })
        .collect();

    let via_nvpn = pool.is_some();
    let engine_opts = PureEngineOptions {
        extra_trackers: Vec::new(),
        web_seeds: network.web_seed.clone(),
        initial_peers,
        allow_private_peers: !via_nvpn,
        enable_dht: via_nvpn || network.dht,
        enable_trackers: via_nvpn || network.trackers,
        use_fallback_trackers: via_nvpn,
        dht_bootstrap_nodes: bootstrap_nodes,
        cache_bytes: network.cache_bytes,
        timeout: Duration::from_secs(network.timeout),
        max_peers: (network.connections as usize).clamp(1, 24),
    };

    let engine = if is_magnet_or_infohash(source) {
        PureTorrentEngine::open_magnet(source, transport, engine_opts)?
    } else {
        let meta = read_pure_metadata(Path::new(source))?;
        PureTorrentEngine::open_metadata(meta, transport, engine_opts)?
    };
    Ok((engine, pool, static_funder))
}

async fn teardown_pure_session(
    data_dir: &Path,
    engine: PureTorrentEngine,
    pool: Option<Arc<ExitSessionPool>>,
    static_funder: Option<Arc<StaticTokenFunder>>,
) {
    engine.close().await;
    if let Some(pool) = pool {
        let st = pool.stats();
        pool.close().await;
        eprintln!(
            "Closed Nostr VPN exit session ({} exit(s), {}, tx {} B, rx {} B, paid {} / {} sat).",
            st.exit_count.max(1),
            st.country.as_deref().unwrap_or("--"),
            st.tx_bytes,
            st.rx_bytes,
            st.paid_sat,
            st.capacity_sat
        );
        if let Some(sf) = static_funder {
            for change in sf.take_change_tokens() {
                eprintln!("Unused Cashu change token (save it!): {change}");
            }
        }
        let store = FileReclaimStore::in_data_dir(data_dir);
        if let Ok(list) = store.load() {
            if !list.is_empty() {
                eprintln!(
                    "{} closed Spilman channel(s) have unspent change pending; run `htree torrent reclaim` after a few seconds to reclaim.",
                    list.len()
                );
            }
        }
    }
}

async fn run_pure_get(
    data_dir: &Path,
    source: &str,
    file: &str,
    offset: u64,
    length: Option<u64>,
    output: Option<PathBuf>,
    network: &NetworkArgs,
    nvpn: &NvpnExitArgs,
) -> Result<()> {
    let (engine, pool, static_funder) = open_pure_engine(data_dir, source, network, nvpn).await?;
    let res = async {
        let meta = engine
            .wait_for_metadata(Duration::from_secs(network.timeout))
            .await?;
        let index = pure_file_index(&meta, file)?;
        let size = meta.file(index)?.length;
        let length = length.unwrap_or_else(|| size.saturating_sub(offset));
        if offset > size || length > size - offset {
            bail!("range exceeds file size");
        }
        if let Some(output) = output {
            let parent = output
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let mut temp = tempfile::NamedTempFile::new_in(parent)?;
            copy_pure(&engine, index, offset, length, temp.as_file_mut()).await?;
            temp.as_file().sync_all()?;
            temp.persist_noclobber(&output)
                .map_err(|e| e.error)
                .context("output already exists or could not be saved")?;
        } else {
            let mut stdout = std::io::stdout().lock();
            copy_pure(&engine, index, offset, length, &mut stdout).await?;
            stdout.flush()?;
        }
        Ok(())
    }
    .await;
    teardown_pure_session(data_dir, engine, pool, static_funder).await;
    res
}

#[allow(clippy::too_many_arguments)]
async fn run_pure_import(
    data_dir: &Path,
    source: &str,
    file: Option<&str>,
    unencrypted: bool,
    publish: Option<&str>,
    announce: bool,
    network: &NetworkArgs,
    nvpn: &NvpnExitArgs,
) -> Result<(Cid, u64)> {
    if !network.no_hashtree {
        if let Some((cid, size, meta)) =
            try_hashtree_import(data_dir, source, file, unencrypted, true).await?
        {
            let store = Arc::new(HashtreeStore::new(data_dir)?);
            pin(&store, &cid)?;
            let single_idx = file.and_then(|f| pure_file_index(&meta, f).ok());
            if let Ok(indexed) =
                index_bridge_after_import(store, &meta, &cid, single_idx, None, !unencrypted).await
            {
                if announce {
                    match publish_nip35_announcement(&meta, &cid, single_idx, &indexed).await {
                        Ok(n) => eprintln!("Published NIP-35 mirror hint to {n} relay(s)."),
                        Err(err) => eprintln!("Warning: NIP-35 announce failed: {err}"),
                    }
                }
            }
            if let Some(ref_name) = publish {
                publish_root_ref(ref_name, &cid).await?;
            }
            return Ok((cid, size));
        }
    }

    let (engine, pool, static_funder) = open_pure_engine(data_dir, source, network, nvpn).await?;
    let res = async {
        let meta = engine
            .wait_for_metadata(Duration::from_secs(network.timeout))
            .await?;
        let store = Arc::new(HashtreeStore::new(data_dir)?);
        let mut config = HashTreeConfig::new(store.store_arc());
        if unencrypted {
            config = config.public();
        }
        let mut single_idx = None;
        let mut v1_edge_bytes = None;
        let (cid, size) = match file {
            Some(f) => {
                let index = pure_file_index(&meta, f)?;
                single_idx = Some(index);
                let out = engine.materialize_file(index, config).await?;
                if !meta.is_v2_or_hybrid() {
                    if let Ok(edges) = engine.read_v1_file_edge_bytes(index).await {
                        v1_edge_bytes = Some(edges);
                    }
                }
                out
            }
            None => engine.materialize_all(config).await?,
        };
        pin(&store, &cid)?;
        match index_bridge_after_import(store, &meta, &cid, single_idx, v1_edge_bytes, !unencrypted)
            .await
        {
            Ok(indexed) => {
                if announce {
                    match publish_nip35_announcement(&meta, &cid, single_idx, &indexed).await {
                        Ok(n) => eprintln!("Published NIP-35 mirror hint to {n} relay(s)."),
                        Err(err) => eprintln!("Warning: NIP-35 announce failed: {err}"),
                    }
                }
            }
            Err(err) => eprintln!("Warning: bridge blob indexing skipped: {err}"),
        }
        if let Some(ref_name) = publish {
            publish_root_ref(ref_name, &cid).await?;
        }
        Ok((cid, size))
    }
    .await;
    teardown_pure_session(data_dir, engine, pool, static_funder).await;
    res
}

async fn publish_root_ref(ref_name: &str, cid: &Cid) -> Result<()> {
    let config = Config::load()?;
    let (keys, _) = ensure_keys()?;
    let npub = keys
        .public_key()
        .to_bech32()
        .context("Failed to encode npub")?;
    let resolver_config = NostrResolverConfig {
        relays: config.nostr.relays.clone(),
        resolve_timeout: Duration::from_secs(5),
        secret_key: Some(keys),
    };
    let resolver = NostrRootResolver::new(resolver_config)
        .await
        .context("Failed to create Nostr resolver")?;
    let nostr_key = format!("{npub}/{ref_name}");
    let publish_res = RootResolver::publish(&resolver, &nostr_key, cid).await;
    let _ = RootResolver::stop(&resolver).await;
    if !publish_res.context("Failed to publish Nostr root")? {
        bail!("No configured Nostr relay accepted published root {nostr_key}");
    }
    eprintln!("Published mutable ref: htree://{nostr_key}");
    Ok(())
}

fn read_pure_metadata(path: &Path) -> Result<PureMetadata> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_TORRENT_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(parse_torrent_bytes(&bytes)?)
}

fn print_pure_metadata_json(metadata: &PureMetadata) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "magnet": metadata.magnet(),
            "piece_length": metadata.piece_length,
            "files": metadata.files_public(),
        }))?
    );
    Ok(())
}

fn pure_file_index(metadata: &PureMetadata, input: &str) -> Result<usize> {
    if let Some(file) = metadata.files.iter().find(|f| f.path == input) {
        return Ok(file.index);
    }
    let index: usize = input
        .parse()
        .context("file must be an exact torrent path or index")?;
    metadata.file(index)?;
    Ok(index)
}

async fn copy_pure(
    engine: &PureTorrentEngine,
    file: usize,
    mut offset: u64,
    mut length: u64,
    out: &mut impl Write,
) -> Result<()> {
    while length > 0 {
        let len = length.min(2 * 1024 * 1024) as usize;
        let bytes = engine.read_range(file, offset, len).await?;
        out.write_all(&bytes)?;
        offset += len as u64;
        length -= len as u64;
    }
    Ok(())
}

async fn prepare_pure_export(
    data_dir: &Path,
    args: SnapshotArgs,
) -> Result<(PureMetadata, Arc<HashtreeStore>, Cid)> {
    let cid = immutable_cid(&args.cid)?;
    let store = Arc::new(HashtreeStore::new(data_dir)?);
    let snapshot = Snapshot::new(
        store.store_arc(),
        cid.clone(),
        &args.root_name(),
        args.allow_plaintext,
    )
    .await?;
    let format = match args.format {
        TorrentFormat::V1 => PureFormat::V1,
        TorrentFormat::V2 => PureFormat::V2,
        TorrentFormat::Hybrid => PureFormat::Hybrid,
    };
    let meta = create_torrent_from_snapshot(&snapshot, format, args.piece_size).await?;
    Ok((meta, store, cid))
}

fn immutable_cid(input: &str) -> Result<Cid> {
    let input = input.strip_prefix("htree://").unwrap_or(input);
    if input.starts_with("nhash1") {
        let data = nhash_decode(input)?;
        Ok(Cid {
            hash: data.hash,
            key: data.decrypt_key,
        })
    } else {
        Ok(Cid {
            hash: from_hex(input).context("use an immutable nhash or 64-character hash")?,
            key: None,
        })
    }
}

fn pin(store: &HashtreeStore, cid: &Cid) -> Result<()> {
    if store.is_pinned(&cid.hash)? {
        return Ok(());
    }
    let existing = store.get_tree_meta(&cid.hash)?;
    store.pin_and_index_tree(
        cid,
        existing.as_ref().map_or("local", |m| &m.owner),
        existing.as_ref().and_then(|m| m.name.as_deref()),
        existing.as_ref().map_or(PRIORITY_OTHER, |m| m.priority),
        store.tree_index_limits(),
    )?;
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .map_err(|e| e.error)
        .context("output already exists or could not be saved")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Optional native libtorrent paths (`--features bittorrent`)
// ---------------------------------------------------------------------------

#[cfg(feature = "bittorrent")]
fn should_use_libtorrent(network: &NetworkArgs, paid: &PaidClientArgs) -> bool {
    paid.pay || network.web_seed.is_empty()
}

#[cfg(feature = "bittorrent")]
async fn run_libtorrent_seed(
    data_dir: PathBuf,
    snapshot: SnapshotArgs,
    output: Option<PathBuf>,
    network: NetworkArgs,
    paid: PaidSeedArgs,
) -> Result<()> {
    let options = network.options();
    options.validate()?;
    let paid_config = if paid.paid {
        Some(build_seed_config(&data_dir, &paid)?)
    } else {
        None
    };
    let (metadata, store, cid) = prepare_libtorrent(&data_dir, snapshot).await?;
    if let Some(output) = output {
        write_new(&output, &metadata.torrent_bytes()?)?;
    }
    pin(&store, &cid)?;
    let seed = if let Some(paid_cfg) = paid_config {
        Seed::start_paid(metadata, options, paid_cfg).await?
    } else {
        Seed::start(metadata, options).await?
    };
    let ready = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let stats = seed.stats().await?;
            if stats.port != 0 {
                return Ok::<_, hashtree_bittorrent::Error>(stats);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("torrent listener did not become ready")??;
    println!("{}", seed.metadata().magnet()?);
    if let Some(seller_key) = seed.seller_public_key() {
        let mode = if paid.allow_free_peers {
            "mixed free + ht_pay"
        } else {
            "ht_pay paying-only"
        };
        eprintln!("Seller key: {seller_key}");
        eprintln!(
            "Seeding on port {} ({mode}). Snapshot pinned. Press Ctrl-C to stop.",
            ready.port
        );
    } else {
        eprintln!(
            "Seeding on port {}. Snapshot pinned. Press Ctrl-C to stop.",
            ready.port
        );
    }
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            signal = tokio::signal::ctrl_c() => { signal?; break; }
            _ = interval.tick() => { seed.stats().await?; }
        }
    }
    if let Some(seller) = seed.paid_seller() {
        if let Err(err) = seller.flush() {
            eprintln!("Warning: failed to flush paid BitTorrent ledger: {err}");
        }
    }
    Ok(())
}

#[cfg(feature = "bittorrent")]
async fn run_libtorrent_get(
    data_dir: PathBuf,
    source: String,
    file: String,
    offset: u64,
    length: Option<u64>,
    output: Option<PathBuf>,
    network: NetworkArgs,
    paid: PaidClientArgs,
) -> Result<()> {
    let (torrent, _paid_guard) = open_libtorrent(&data_dir, &source, network, &paid).await?;
    let index = libtorrent_file_index(&torrent, &file)?;
    let size = torrent.metadata().file(index)?.size;
    let length = length.unwrap_or_else(|| size.saturating_sub(offset));
    if offset > size || length > size - offset {
        bail!("range exceeds file size");
    }
    if let Some(output) = output {
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        copy_libtorrent(&torrent, index, offset, length, temp.as_file_mut()).await?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&output)
            .map_err(|e| e.error)
            .context("output already exists or could not be saved")?;
    } else {
        let mut stdout = std::io::stdout().lock();
        copy_libtorrent(&torrent, index, offset, length, &mut stdout).await?;
        stdout.flush()?;
    }
    if let Some(summary) = format_payment_summary(&torrent.paid_stats()) {
        eprintln!("{summary}");
    }
    Ok(())
}

#[cfg(feature = "bittorrent")]
async fn run_libtorrent_import(
    data_dir: PathBuf,
    source: String,
    file: String,
    unencrypted: bool,
    network: NetworkArgs,
    paid: PaidClientArgs,
) -> Result<()> {
    let (torrent, _paid_guard) = open_libtorrent(&data_dir, &source, network, &paid).await?;
    let index = libtorrent_file_index(&torrent, &file)?;
    let store = Arc::new(HashtreeStore::new(&data_dir)?);
    let mut config = HashTreeConfig::new(store.store_arc());
    if unencrypted {
        config = config.public();
    }
    let (cid, size) = torrent.materialize(index, config).await?;
    pin(&store, &cid)?;
    println!("{}", format_cid_for_display(&cid));
    eprintln!("Imported and pinned {size} bytes.");
    if let Some(summary) = format_payment_summary(&torrent.paid_stats()) {
        eprintln!("{summary}");
    }
    Ok(())
}

#[cfg(feature = "bittorrent")]
fn read_libtorrent_metadata(path: &Path) -> Result<Metadata> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_METADATA_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(Metadata::parse(&bytes)?)
}

#[cfg(feature = "bittorrent")]
async fn prepare_libtorrent(
    data_dir: &Path,
    args: SnapshotArgs,
) -> Result<(Metadata, Arc<HashtreeStore>, Cid)> {
    let cid = immutable_cid(&args.cid)?;
    let store = Arc::new(HashtreeStore::new(data_dir)?);
    let snapshot = Snapshot::new(
        store.store_arc(),
        cid.clone(),
        &args.root_name(),
        args.allow_plaintext,
    )
    .await?;
    let format = match args.format {
        TorrentFormat::V1 => Format::V1,
        TorrentFormat::V2 => Format::V2,
        TorrentFormat::Hybrid => Format::Hybrid,
    };
    let metadata = Metadata::create(snapshot, format, args.piece_size).await?;
    Ok((metadata, store, cid))
}

#[cfg(feature = "bittorrent")]
async fn open_libtorrent(
    data_dir: &Path,
    source: &str,
    network: NetworkArgs,
    paid: &PaidClientArgs,
) -> Result<(Torrent, Option<PaidClientHandle>)> {
    let options = network.options();
    if paid.pay {
        let handle = build_client_config(data_dir, paid)?;
        let cfg = handle.config.clone();
        let torrent = if source.starts_with("magnet:?") {
            Torrent::magnet_paid(source, options, cfg).await?
        } else {
            Torrent::open_paid(read_libtorrent_metadata(Path::new(source))?, options, cfg).await?
        };
        Ok((torrent, Some(handle)))
    } else {
        let torrent = if source.starts_with("magnet:?") {
            Torrent::magnet(source, options).await?
        } else {
            Torrent::open(read_libtorrent_metadata(Path::new(source))?, options).await?
        };
        Ok((torrent, None))
    }
}

#[cfg(feature = "bittorrent")]
fn libtorrent_file_index(torrent: &Torrent, input: &str) -> Result<usize> {
    if let Some(file) = torrent.metadata().files().iter().find(|f| f.path == input) {
        return Ok(file.index);
    }
    let index: usize = input
        .parse()
        .context("file must be an exact torrent path or index")?;
    torrent.metadata().file(index)?;
    Ok(index)
}

#[cfg(feature = "bittorrent")]
async fn copy_libtorrent(
    torrent: &Torrent,
    file: usize,
    mut offset: u64,
    mut length: u64,
    out: &mut impl Write,
) -> Result<()> {
    while length > 0 {
        let len = length.min(2 * 1024 * 1024) as usize;
        let bytes = torrent.read_range(file, offset, len).await?;
        out.write_all(&bytes)?;
        offset += len as u64;
        length -= len as u64;
    }
    Ok(())
}
