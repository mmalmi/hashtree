//! Full end-to-end acceptance tests for fixed-term prepaid storage leases:
//! - Real SQLite-backed CDK `LocalMint` + real compiled `htree-cashu` binary
//! - Real `HashtreeServer` + `HashtreeStore` + `BucketManager` + `ManualClock`
//! - Two strangers buying fixed-term quota on one physical store
//! - Physical capacity enforcement BEFORE consuming Cashu funds
//! - Lost-reply retry (`1 purchase_id -> 1 grant -> 1 debit`)
//! - Crash after mint redemption before grant activation -> restart + retry activates cleanly
//! - Shared encrypted ciphertext deduplication + independent logical quotas + quota race/retry
//! - Renewal preserving existing claims
//! - Downtime expiry obeying grace, preserving other buyer + local pins, and cold restore
//! - Purpose separation verifying lease debits never touch paid-retrieval accounting.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use cashu_service::load_mint_balance;
use cashu_service::simulation::{IssuerMode, LocalMint, PaymentNetwork, VirtualClock};
use hashtree_blossom::BlossomClient;
use hashtree_buckets::{
    BucketConfig, BucketManager, GrantState, LeaseOfferConfig, LeasePlan, ManualClock,
    PhysicalStoreConfig, PurchaseRequest, RestoreTerms, DEFAULT_BUCKET_HOSTED, DEFAULT_STORE_ID,
};
use hashtree_config::StorageBackend;
use hashtree_core::{sha256, DirEntry, HashTree, HashTreeConfig, MemoryStore, Store};
use nostr::Keys;

use crate::cashu_helper::{CashuLeaseReceiver, DurableCashuHelperClient};
use crate::paid_retrieval::durable_tests::{
    find_htree_cashu_binary, fund_local_wallet, TestDurableCashuClient,
};
use crate::storage_lease_client::StorageLeaseClient;
use crate::{HashtreeServer, HashtreeStore};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_to_end_paid_storage_leases_on_local_mint_with_crash_capacity_dedup_and_cold_restore(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let provider_dir = dir.path().join("provider");
    let alice_dir = dir.path().join("alice");
    let bob_dir = dir.path().join("bob");
    let charlie_dir = dir.path().join("charlie");

    let t0 = 1_700_000_000u64;
    let clock = Arc::new(ManualClock::new(t0));
    let sim_clock = Arc::new(VirtualClock::new(t0));
    let network = PaymentNetwork::new(2026, 0, sim_clock);
    let mint = LocalMint::start(
        dir.path(),
        network.clone(),
        "lease-acceptance-mint",
        IssuerMode::Withdrawable,
    )
    .await?;

    // Fund Alice (64 sat), Bob (64 sat), and Charlie (32 sat) on the real LocalMint.
    fund_local_wallet(&alice_dir, &mint, &network, 64).await;
    fund_local_wallet(&bob_dir, &mint, &network, 64).await;
    fund_local_wallet(&charlie_dir, &mint, &network, 32).await;

    let alice_cashu = TestDurableCashuClient::for_dir(&alice_dir);
    let bob_cashu = TestDurableCashuClient::for_dir(&bob_dir);
    let charlie_cashu = TestDurableCashuClient::for_dir(&charlie_dir);
    let provider_cashu = TestDurableCashuClient::for_dir(&provider_dir);
    let lease_receiver = Arc::new(CashuLeaseReceiver::new(provider_cashu.clone()));

    let alice = Keys::generate();
    let bob = Keys::generate();
    let charlie = Keys::generate();

    // Prepare shared encrypted backup tree + unique/pinned/overflow blobs.
    let source = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(source.clone()));
    let secret_plaintext = b"consumer-encrypted backup payload owned by both alice and bob";
    let (file_cid, size) = tree.put(secret_plaintext).await?;
    let root = tree
        .put_directory(vec![
            DirEntry::from_cid("vault.bin", &file_cid).with_size(size)
        ])
        .await?;
    let shared_hashes: HashSet<_> = source.keys().into_iter().collect();
    let mut shared_total_bytes = 0u64;
    for h in &shared_hashes {
        shared_total_bytes += source.get(h).await?.unwrap().len() as u64;
    }
    let alice_unique: Vec<u8> = (0..2048).map(|i| ((i * 71 + 13) & 0xff) as u8).collect();
    let alice_pinned: Vec<u8> = (0..2048).map(|i| ((i * 109 + 29) & 0xff) as u8).collect();
    let alice_overflow: Vec<u8> = (0..2048).map(|i| ((i * 151 + 7) & 0xff) as u8).collect();
    let alice_unique_hash = sha256(&alice_unique);
    let alice_pinned_hash = sha256(&alice_pinned);

    // Each plan grants exact quota = shared_total_bytes + 4096 bytes for 100s + 50s grace, 12 sat.
    let plan_quota = shared_total_bytes + 4096;
    // Physical store holds 2 plans + 4096 bytes reserved for non-hosted data (CANNOT fit 3 plans!).
    let reserved_non_hosted = 4096u64;
    let store_capacity = plan_quota * 2 + reserved_non_hosted;

    let offer = Arc::new(LeaseOfferConfig {
        provider_id: "node-lease-acceptance".into(),
        accepted_mints: vec![mint.url().to_string()],
        quote_ttl_secs: 300,
        plans: vec![LeasePlan {
            plan_id: "backup-100s".into(),
            label: "Backup 100s".into(),
            bucket: DEFAULT_BUCKET_HOSTED.into(),
            quota_bytes: plan_quota,
            term_secs: 100,
            price_sat: 12,
            restore_terms: RestoreTerms {
                grace_secs: 50,
                ..RestoreTerms::default()
            },
        }],
    });

    let open_store = || {
        HashtreeStore::with_options_and_backend(
            &provider_dir,
            None,
            1024 * 1024,
            true,
            &StorageBackend::Fs,
        )
    };
    let open_buckets = |clock: Arc<ManualClock>| {
        let mut store_cfg = PhysicalStoreConfig::new(DEFAULT_STORE_ID, store_capacity);
        store_cfg.reserved_non_hosted_bytes = reserved_non_hosted;
        BucketManager::open_with_clock(
            provider_dir.join("buckets"),
            vec![store_cfg],
            BucketConfig::default_buckets(),
            clock,
        )
    };

    let alice_lease = StorageLeaseClient::new(&alice_dir);
    let bob_lease = StorageLeaseClient::new(&bob_dir);
    let charlie_lease = StorageLeaseClient::new(&charlie_dir);

    let alice_grant_id: String;
    let bob_grant_id: String;

    // --- Phase 1: Terms, Alice purchase + lost-reply retry, Bob crash-after-redemption recovery ---
    {
        let store = Arc::new(open_store()?);
        let buckets = Arc::new(open_buckets(clock.clone())?);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = HashtreeServer::new(store.clone(), addr.to_string())
            .with_public_writes(false)
            .with_buckets(buckets.clone())
            .with_lease_sales(offer.clone(), lease_receiver.clone())
            .with_optimistic_blossom_uploads(true);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_listener_until(listener, async {
            let _ = stopped.await;
        }));
        let url = format!("http://{addr}");

        // 1. Query GET /storage/terms and check sellable capacity.
        let terms = alice_lease.fetch_terms(&url).await?;
        assert_eq!(terms.plans.len(), 1);
        assert_eq!(terms.plans[0].available_bytes, plan_quota * 2);

        // 2. Alice buys a lease with explicit purchase_id; then retries (lost HTTP reply).
        let alice_purchase_id = "alice-buy-1";
        let alice_receipt = alice_lease
            .buy_or_renew(
                &url,
                &alice,
                &alice_cashu,
                "backup-100s",
                None,
                Some(mint.url()),
                1,
                Some(alice_purchase_id.into()),
            )
            .await?;
        assert!(!alice_receipt.replayed);
        assert_eq!(alice_receipt.paid_sat, 12);
        alice_grant_id = alice_receipt.grant.grant_id.clone();

        // Retry after lost reply -> exact same grant, replayed=true, NO second Cashu debit!
        let alice_retry = alice_lease
            .retry_purchase(&alice, &alice_cashu, alice_purchase_id)
            .await?;
        assert!(alice_retry.replayed);
        assert_eq!(alice_retry.grant.grant_id, alice_grant_id);
        assert_eq!(
            load_mint_balance(&alice_dir, mint.url()).await?.balance_sat,
            52
        );
        assert_eq!(
            load_mint_balance(&provider_dir, mint.url())
                .await?
                .balance_sat,
            12
        );

        // 3. Bob quotes and sends a token, then provider CRASHES right after real mint redemption
        //    BEFORE committing GrantUpsert/Activated!
        let bob_quote = bob_lease
            .request_quote(&url, &bob, "backup-100s", None)
            .await?;
        let bob_purchase_id = "bob-crash-buy-1";
        // Prepare token via Bob's durable Cashu helper (same path StorageLeaseClient uses).
        let bob_sent = hashtree_paid_retrieval::DurableCashuClient::send_request(
            &bob_cashu,
            &format!("lease:{bob_purchase_id}"),
            mint.url(),
            bob_quote.price_sat,
            1,
            "storage-lease",
        )
        .await?;
        // Stop HTTP server, simulate in-process crash hook right after real mint redemption.
        let _ = stop.send(());
        task.await??;

        let crash_res = buckets
            .settle_lease_purchase_with_hook(
                &PurchaseRequest {
                    purchase_id: bob_purchase_id.into(),
                    quote_id: bob_quote.quote_id.clone(),
                    owner_pubkey: bob.public_key().to_bytes(),
                    mint_url: mint.url().to_string(),
                    token: bob_sent.token.clone(),
                },
                lease_receiver.as_ref(),
                || {
                    Err(hashtree_buckets::BucketError::Io(std::io::Error::other(
                        "simulated crash after redeem",
                    )))
                },
            )
            .await;
        assert!(crash_res.is_err());
        // Mint ALREADY received Bob's 12 sats, yet Bob has no active grant yet!
        assert_eq!(
            load_mint_balance(&bob_dir, mint.url()).await?.balance_sat,
            52
        );
        assert_eq!(
            load_mint_balance(&provider_dir, mint.url())
                .await?
                .balance_sat,
            24
        );
        assert!(buckets
            .list_grants(Some(bob.public_key().to_bytes()))
            .is_empty());

        // Restart node from disk (reopen BucketManager & HashtreeStore)!
        drop(buckets);
        drop(store);
        let store = Arc::new(open_store()?);
        let buckets = Arc::new(open_buckets(clock.clone())?);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = HashtreeServer::new(store.clone(), addr.to_string())
            .with_public_writes(false)
            .with_buckets(buckets.clone())
            .with_lease_sales(offer.clone(), lease_receiver.clone())
            .with_optimistic_blossom_uploads(true);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_listener_until(listener, async {
            let _ = stopped.await;
        }));
        let url = format!("http://{addr}");

        // Bob settles the EXACT same purchase_id & quote after provider restart:
        // buyer client recovers exact token from Bob's wallet WAL, provider reconciles
        // via `already_received` and activates Bob's grant with ZERO extra debit!
        let bob_receipt = bob_lease
            .settle_quote_with_purchase_id(
                &url,
                &bob,
                &bob_cashu,
                "backup-100s",
                &bob_quote,
                mint.url(),
                1,
                bob_purchase_id,
            )
            .await?;
        bob_grant_id = bob_receipt.grant.grant_id.clone();
        assert_eq!(bob_receipt.paid_sat, 12);
        assert_eq!(
            load_mint_balance(&bob_dir, mint.url()).await?.balance_sat,
            52
        );
        assert_eq!(
            load_mint_balance(&provider_dir, mint.url())
                .await?
                .balance_sat,
            24
        );

        // 4. Charlie tries to buy a 3rd lease -> physical store is at capacity (2/2 sold),
        //    so POST /storage/quote rejects BEFORE touching Charlie's Cashu wallet!
        let charlie_err = charlie_lease
            .buy_or_renew(
                &url,
                &charlie,
                &charlie_cashu,
                "backup-100s",
                None,
                Some(mint.url()),
                1,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            charlie_err.to_string().contains("507"),
            "expected 507 Insufficient Storage, got: {charlie_err}"
        );
        assert_eq!(
            load_mint_balance(&charlie_dir, mint.url())
                .await?
                .balance_sat,
            32,
            "Charlie's wallet must not be debited when physical capacity is full"
        );

        // 5. Alice & Bob both upload identical encrypted tree over standard signed Blossom!
        let alice_blossom = BlossomClient::new_empty(alice.clone())
            .with_servers(vec![url.clone()])
            .with_confirmed_upload_receipts();
        let bob_blossom = BlossomClient::new_empty(bob.clone())
            .with_servers(vec![url.clone()])
            .with_confirmed_upload_receipts();
        for hash in &shared_hashes {
            let bytes = source.get(hash).await?.unwrap();
            tokio::try_join!(alice_blossom.upload(&bytes), bob_blossom.upload(&bytes))?;
        }
        // Only ONE physical copy of each shared hash exists on disk!
        assert_eq!(store.router().writable_stats()?.count, shared_hashes.len());

        // Alice fills her exact remaining quota with unique + locally pinned blob.
        alice_blossom.upload(&alice_unique).await?;
        alice_blossom.upload(&alice_pinned).await?;
        store.pin(&alice_pinned_hash)?;

        // Over-quota upload fails with 507 and stores nothing.
        let over = alice_blossom.upload(&alice_overflow).await;
        assert!(over.is_err());
        assert!(!store.blob_exists(&sha256(&alice_overflow))?);

        // 6. Bob renews his existing grant for +100s (without requiring new incremental physical space!).
        let bob_renew = bob_lease
            .buy_or_renew(
                &url,
                &bob,
                &bob_cashu,
                "backup-100s",
                Some(bob_grant_id.clone()),
                Some(mint.url()),
                1,
                Some("bob-renew-1".into()),
            )
            .await?;
        assert_eq!(bob_renew.grant.grant_id, bob_grant_id);
        assert_eq!(bob_renew.grant.expires_at, Some(t0 + 200));
        assert_eq!(
            load_mint_balance(&bob_dir, mint.url()).await?.balance_sat,
            40
        );
        assert_eq!(
            load_mint_balance(&provider_dir, mint.url())
                .await?
                .balance_sat,
            36
        );

        // GET /storage/grants reflects both live usage and renewal terms.
        let bob_grants = bob_lease.fetch_grants(&url, &bob).await?;
        assert_eq!(bob_grants.len(), 1);
        assert_eq!(bob_grants[0].used_bytes, shared_total_bytes);
        assert_eq!(bob_grants[0].expires_at, Some(t0 + 200));

        let _ = stop.send(());
        task.await??;
    }

    // --- Phase 2: Node stopped while Alice expires past grace (t0 + 160), Bob still active (< 200) ---
    clock.set(t0 + 160);
    {
        let store = Arc::new(open_store()?);
        let buckets = Arc::new(open_buckets(clock.clone())?);
        let sweep = crate::storage_buckets::run_bucket_expiry_sweep(&buckets, &store)?;
        assert_eq!(sweep.expired_grant_ids, vec![alice_grant_id.clone()]);
        assert_eq!(
            buckets.get_grant(&alice_grant_id).unwrap().state,
            GrantState::Purged
        );
        assert_eq!(
            buckets.get_grant(&bob_grant_id).unwrap().state,
            GrantState::Active
        );

        // Alice's unpinned unique blob was deleted, while the local pin and Bob's shared backup survived!
        assert!(!store.blob_exists(&alice_unique_hash)?);
        assert!(store.blob_exists(&alice_pinned_hash)?);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = HashtreeServer::new(store.clone(), addr.to_string())
            .with_public_writes(false)
            .with_buckets(buckets.clone())
            .with_lease_sales(offer.clone(), lease_receiver.clone());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_listener_until(listener, async {
            let _ = stopped.await;
        }));
        let url = format!("http://{addr}");

        // Independent cold restore by Bob into a brand-new empty MemoryStore!
        let bob_cold = BlossomClient::new_empty(bob.clone()).with_servers(vec![url.clone()]);
        assert!(bob_cold
            .unconfirmed_owners_on_server(&url, &shared_hashes)
            .await?
            .is_empty());
        let restored = Arc::new(MemoryStore::new());
        for hash in &shared_hashes {
            let bytes = bob_cold.download(&hex::encode(hash)).await?;
            assert_eq!(sha256(&bytes), *hash);
            restored.put(*hash, bytes).await?;
        }
        let reader = HashTree::new(HashTreeConfig::new(restored));
        let entry = reader.resolve(&root, "vault.bin").await?.unwrap();
        assert_eq!(reader.get(&entry, None).await?.unwrap(), secret_plaintext);

        // Verify Cashu purpose separation: retrieval debits are 0, storage-lease debits match exact payments!
        let alice_summary = alice_cashu.purpose_summary().await?;
        assert_eq!(alice_summary["sent"]["storage-lease"]["amount_sat"], 12);
        assert!(alice_summary["sent"].get("retrieval").is_none());

        let bob_summary = bob_cashu.purpose_summary().await?;
        assert_eq!(bob_summary["sent"]["storage-lease"]["amount_sat"], 24);
        assert!(bob_summary["sent"].get("retrieval").is_none());

        let provider_summary = provider_cashu.purpose_summary().await?;
        assert_eq!(
            provider_summary["received"]["storage-lease"]["amount_sat"],
            36
        );
        assert!(provider_summary["received"].get("retrieval").is_none());

        // Paid retrieval state directory was never even created by storage lease purchases.
        assert!(!alice_dir.join("paid-retrieval").exists());
        assert!(!bob_dir.join("paid-retrieval").exists());

        let _ = stop.send(());
        task.await??;
    }

    Ok(())
}

/// Live cross-repo binary interoperability test exercising the real compiled
/// `idrive` CLI binary against a real `HashtreeServer`, real `htree-cashu`,
/// and real SQLite-backed `LocalMint`.
///
/// Runs automatically when `IDRIVE_BIN=/path/to/idrive` is provided in the
/// environment; skips cleanly in standalone `hashtree` test runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_repo_idrive_cli_purchases_syncs_audits_renews_and_cold_restores() -> Result<()> {
    let Ok(idrive_bin) = std::env::var("IDRIVE_BIN") else {
        return Ok(());
    };
    let idrive_bin = std::path::PathBuf::from(idrive_bin);
    assert!(
        idrive_bin.is_file(),
        "IDRIVE_BIN does not exist: {}",
        idrive_bin.display()
    );

    let helper_bin = find_htree_cashu_binary();
    let temp = tempfile::tempdir()?;
    let node_dir = temp.path().join("node");
    let drive_cfg = temp.path().join("drive-cfg");
    let fresh_restore_cfg = temp.path().join("fresh-restore-cfg");
    let src_dir = temp.path().join("src-files");
    let restored_dir = temp.path().join("restored-files");
    std::fs::create_dir_all(src_dir.join("notes"))?;
    std::fs::create_dir_all(src_dir.join("photos"))?;
    let note_bytes = b"Encrypted Iris Drive backup restored cold from paid htree Blossom lease!\n";
    let bin_bytes: Vec<u8> = (0..12_345).map(|i| ((i * 37 + 13) % 251) as u8).collect();
    std::fs::write(src_dir.join("notes/hello.txt"), note_bytes)?;
    std::fs::write(src_dir.join("photos/sample.bin"), &bin_bytes)?;

    // Start real loopback LocalMint and fund Drive's wallet directory (`drive_cfg`).
    let virtual_clock = Arc::new(VirtualClock::new(1_700_000_000));
    let network = PaymentNetwork::new(203, 0, virtual_clock);
    let mint = LocalMint::start(
        temp.path(),
        network.clone(),
        "cross-repo-lease-mint",
        IssuerMode::Withdrawable,
    )
    .await?;
    fund_local_wallet(&drive_cfg, &mint, &network, 100).await;

    let provider_cashu = DurableCashuHelperClient::new(&helper_bin, &node_dir);
    let lease_receiver = Arc::new(CashuLeaseReceiver::new(provider_cashu.clone()));

    let store = Arc::new(HashtreeStore::new(&node_dir)?);
    let buckets = Arc::new(BucketManager::open(
        node_dir.join("buckets"),
        vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 256 * 1024)
            .with_reserved_non_hosted(64 * 1024)],
        BucketConfig::default_buckets(),
    )?);
    let offer = LeaseOfferConfig {
        provider_id: "xrepo-htree-node".into(),
        accepted_mints: vec![mint.url().to_string()],
        quote_ttl_secs: 300,
        plans: vec![LeasePlan {
            plan_id: "starter".into(),
            label: "Starter 128 KiB / 1h".into(),
            bucket: DEFAULT_BUCKET_HOSTED.into(),
            quota_bytes: 128 * 1024,
            term_secs: 3_600,
            price_sat: 7,
            restore_terms: RestoreTerms {
                included_restore_bytes: None,
                egress_msat_per_mib: 0,
                grace_secs: 1_800,
            },
        }],
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_url = format!("http://{addr}");
    let server = HashtreeServer::new(store.clone(), addr.to_string())
        .with_public_writes(false)
        .with_buckets(buckets.clone())
        .with_lease_sales(Arc::new(offer), lease_receiver);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(server.run_with_listener_until(listener, async {
        let _ = stopped.await;
    }));

    let run_idrive = |cfg: &std::path::Path, args: &[&str]| -> Result<serde_json::Value> {
        let output = std::process::Command::new(&idrive_bin)
            .arg("--config-dir")
            .arg(cfg)
            .args(args)
            .env("CASHU_SERVICE_HELPER", &helper_bin)
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(
            output.status.success(),
            "idrive {:?} failed ({}):\nstdout: {}\nstderr: {}",
            args,
            output.status,
            stdout,
            stderr
        );
        Ok(serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("idrive {:?} non-JSON stdout ({e}): {stdout}", args)))
    };

    // 1. Init Drive profile and import source files into local encrypted Drive tree.
    let _init = run_idrive(&drive_cfg, &["init", "--label", "Cross-Repo Interop"])?;
    let imported = run_idrive(
        &drive_cfg,
        &["import", src_dir.to_str().expect("utf8 src_dir")],
    )?;
    let root_cid = imported["root_cid"]
        .as_str()
        .expect("import returned root_cid")
        .to_string();

    // 2. Fetch lease terms from live htree server.
    let terms = run_idrive(&drive_cfg, &["backups", "lease", "terms", &server_url])?;
    assert_eq!(terms["provider_id"], "xrepo-htree-node");
    assert_eq!(terms["plans"][0]["plan_id"], "starter");
    assert_eq!(terms["plans"][0]["price_sat"], 7);
    assert_eq!(terms["plans"][0]["available_bytes"], 192 * 1024);

    // 3. Purchase lease with explicit purchase_id, then replay same purchase_id (1 debit only).
    let bought = run_idrive(
        &drive_cfg,
        &[
            "backups",
            "lease",
            "buy",
            &server_url,
            "--plan",
            "starter",
            "--mint",
            mint.url(),
            "--max-fee-sat",
            "2",
            "--purchase-id",
            "xrepo-p1",
        ],
    )?;
    assert_eq!(bought["paid_sat"], 7);
    assert_eq!(bought["replayed"], false);
    let grant_id = bought["grant"]["grant_id"]
        .as_str()
        .expect("grant_id")
        .to_string();
    let initial_expiry = bought["grant"]["expires_at"].as_u64().expect("expires_at");

    let replayed = run_idrive(
        &drive_cfg,
        &[
            "backups",
            "lease",
            "buy",
            &server_url,
            "--plan",
            "starter",
            "--mint",
            mint.url(),
            "--max-fee-sat",
            "2",
            "--purchase-id",
            "xrepo-p1",
        ],
    )?;
    assert_eq!(replayed["replayed"], true);
    assert_eq!(replayed["grant"]["grant_id"], grant_id);

    // 4. Sync encrypted Drive files to the auto-registered leased htree Blossom server.
    let sync_out = run_idrive(&drive_cfg, &["backups", "sync", "--target", &server_url])?;
    let sync_report = &sync_out["reports"][0];
    assert_eq!(
        sync_report["state"], "synced",
        "unexpected sync report: {sync_out}"
    );
    assert!(
        sync_report["upload"]["uploaded"].as_u64().unwrap_or(0) > 0,
        "expected blobs uploaded: {sync_out}"
    );

    // 5. Audit presence AND positive Blossom ownership via POST /list/:pubkey/check.
    let check_out = run_idrive(&drive_cfg, &["backups", "check", "--target", &server_url])?;
    let check_report = &check_out["reports"][0];
    assert_eq!(
        check_report["state"], "verified",
        "unexpected check report: {check_out}"
    );
    let sampled = check_report["check"]["sampled_hashes"]
        .as_u64()
        .unwrap_or(0);
    assert!(sampled > 0, "expected sampled hashes: {check_out}");
    assert_eq!(check_report["check"]["ownership_checked"], sampled);
    assert_eq!(check_report["check"]["ownership_confirmed"], sampled);
    assert_eq!(check_report["check"]["ownership_unconfirmed"], 0);

    // 6. Inspect live lease status & renew grant for an additional term.
    let status_out = run_idrive(
        &drive_cfg,
        &["backups", "lease", "status", "--server", &server_url],
    )?;
    let remote_grants = status_out["grants_by_server"][&server_url]
        .as_array()
        .expect("remote grants array");
    assert_eq!(remote_grants.len(), 1);
    assert_eq!(remote_grants[0]["grant_id"], grant_id);
    assert_eq!(remote_grants[0]["state"], "active");
    assert!(remote_grants[0]["used_bytes"].as_u64().unwrap_or(0) > 0);

    let renewed = run_idrive(
        &drive_cfg,
        &[
            "backups",
            "lease",
            "renew",
            &server_url,
            "--grant-id",
            &grant_id,
            "--plan",
            "starter",
            "--mint",
            mint.url(),
            "--max-fee-sat",
            "2",
        ],
    )?;
    assert_eq!(renewed["grant"]["grant_id"], grant_id);
    assert!(renewed["grant"]["expires_at"].as_u64().unwrap_or(0) > initial_expiry);

    // 7. Independent cold restore from completely fresh empty config dir (zero local cache).
    let restored = run_idrive(
        &fresh_restore_cfg,
        &[
            "backups",
            "restore",
            &server_url,
            "--root-cid",
            &root_cid,
            "--dest",
            restored_dir.to_str().expect("utf8 restored_dir"),
        ],
    )?;
    assert_eq!(restored["files_restored"], 2);
    assert_eq!(
        std::fs::read(restored_dir.join("notes/hello.txt"))?,
        note_bytes
    );
    assert_eq!(
        std::fs::read(restored_dir.join("photos/sample.bin"))?,
        bin_bytes
    );

    // 8. Verify Cashu purpose separation on Drive's wallet & htree's wallet.
    let drive_cashu = DurableCashuHelperClient::new(&helper_bin, &drive_cfg);
    let drive_summary = drive_cashu.purpose_summary().await?;
    assert_eq!(drive_summary["sent"]["storage-lease"]["amount_sat"], 14);
    assert!(drive_summary["sent"].get("retrieval").is_none());

    let provider_summary = provider_cashu.purpose_summary().await?;
    assert_eq!(
        provider_summary["received"]["storage-lease"]["amount_sat"],
        14
    );
    assert!(provider_summary["received"].get("retrieval").is_none());

    let _ = stop.send(());
    server_task.await??;
    Ok(())
}
