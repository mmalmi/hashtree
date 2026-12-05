use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hashtree_core::sha256;

use crate::{
    BucketConfig, BucketError, BucketManager, BucketRole, GrantState, LeaseOfferConfig,
    LeasePaymentReceiver, LeasePlan, LeaseReceiveError, ManualClock, PhysicalStoreConfig,
    PurchaseRequest, QuoteRequest, ReadAudience, ReadEndpoint, RestoreTerms, DEFAULT_BUCKET_HOSTED,
    DEFAULT_BUCKET_OWN, DEFAULT_STORE_ID,
};

struct StubLeaseReceiver {
    tokens: Mutex<HashMap<String, (String, u64, bool)>>,
    received_log: Mutex<HashMap<String, u64>>,
    calls: AtomicUsize,
    fail_unavailable_once: Mutex<bool>,
}

impl StubLeaseReceiver {
    fn new() -> Self {
        Self {
            tokens: Mutex::new(HashMap::new()),
            received_log: Mutex::new(HashMap::new()),
            calls: AtomicUsize::new(0),
            fail_unavailable_once: Mutex::new(false),
        }
    }

    fn issue(&self, token: &str, mint: &str, sat: u64) {
        self.tokens
            .lock()
            .unwrap()
            .insert(token.to_string(), (mint.to_string(), sat, false));
    }

    fn mark_already_redeemed(&self, token: &str, sat: u64) {
        if let Some(entry) = self.tokens.lock().unwrap().get_mut(token) {
            entry.2 = true;
        }
        self.received_log
            .lock()
            .unwrap()
            .insert(token.to_string(), sat);
    }

    fn fail_next_with_unavailable(&self) {
        *self.fail_unavailable_once.lock().unwrap() = true;
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl LeasePaymentReceiver for StubLeaseReceiver {
    async fn receive(
        &self,
        mint_url: &str,
        token: &str,
    ) -> std::result::Result<u64, LeaseReceiveError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        {
            let mut flag = self.fail_unavailable_once.lock().unwrap();
            if *flag {
                *flag = false;
                return Err(LeaseReceiveError::Unavailable("mint timeout".into()));
            }
        }
        let mut tokens = self.tokens.lock().unwrap();
        let Some((expected_mint, sat, spent)) = tokens.get_mut(token) else {
            return Err(LeaseReceiveError::Rejected("unknown token".into()));
        };
        if expected_mint != mint_url {
            return Err(LeaseReceiveError::Rejected("wrong mint".into()));
        }
        if *spent {
            return Err(LeaseReceiveError::Rejected("token already spent".into()));
        }
        *spent = true;
        let sat = *sat;
        self.received_log
            .lock()
            .unwrap()
            .insert(token.to_string(), sat);
        Ok(sat)
    }

    async fn already_received(
        &self,
        _mint_url: &str,
        token: &str,
    ) -> std::result::Result<Option<u64>, LeaseReceiveError> {
        Ok(self.received_log.lock().unwrap().get(token).copied())
    }
}

fn test_offer(mint: &str, quota_bytes: u64, price_sat: u64) -> LeaseOfferConfig {
    LeaseOfferConfig {
        provider_id: "node-1".into(),
        accepted_mints: vec![mint.into()],
        quote_ttl_secs: 300,
        plans: vec![LeasePlan {
            plan_id: "plan-1".into(),
            label: "Starter".into(),
            bucket: DEFAULT_BUCKET_HOSTED.into(),
            quota_bytes,
            term_secs: 7 * 24 * 3600,
            price_sat,
            restore_terms: RestoreTerms {
                included_restore_bytes: None,
                egress_msat_per_mib: 0,
                grace_secs: 24 * 3600,
            },
        }],
    }
}

#[test]
fn two_uploaders_share_hash_with_independent_logical_quotas_and_zero_byte_retries() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(1_700_000_000));
    let manager = BucketManager::open_with_clock(
        dir.path(),
        vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 20_000)],
        BucketConfig::default_buckets(),
        clock,
    )
    .unwrap();

    let alice = [0x11u8; 32];
    let bob = [0x22u8; 32];
    let g_alice = manager
        .issue_operator_grant(
            Some("op-alice".into()),
            DEFAULT_BUCKET_HOSTED,
            alice,
            10_000,
            None,
            RestoreTerms::default(),
            None,
        )
        .unwrap();
    let g_bob = manager
        .issue_operator_grant(
            Some("op-bob".into()),
            DEFAULT_BUCKET_HOSTED,
            bob,
            10_000,
            None,
            RestoreTerms::default(),
            None,
        )
        .unwrap();

    let shared_hash = sha256(b"identical encrypted ciphertext");
    let size = 6_000;

    let res_a = manager
        .reserve_upload(alice, shared_hash, size, None, true)
        .unwrap();
    let commit_a = manager.commit_upload(res_a).unwrap();
    assert!(commit_a.newly_claimed);
    assert_eq!(commit_a.logical_used_bytes, size);

    // Retry by Alice costs zero additional logical bytes even when 6_000 + 6_000 > 10_000.
    let retry_a = manager
        .reserve_upload(alice, shared_hash, size, None, true)
        .unwrap();
    assert!(retry_a.already_claimed());
    let commit_retry_a = manager.commit_upload(retry_a).unwrap();
    assert!(!commit_retry_a.newly_claimed);
    assert_eq!(commit_retry_a.logical_used_bytes, size);

    // Bob claims the exact same ciphertext hash on the same physical store.
    let res_b = manager
        .reserve_upload(bob, shared_hash, size, None, true)
        .unwrap();
    let commit_b = manager.commit_upload(res_b).unwrap();
    assert!(commit_b.newly_claimed);
    assert_eq!(commit_b.logical_used_bytes, size);
    assert_eq!(manager.claim_count_for_hash(&shared_hash), 2);

    // Alice deletes her claim: Alice frees logical quota, Bob keeps claim and full logical usage.
    let released = manager
        .release_owner_claim(alice, shared_hash, None)
        .unwrap();
    assert_eq!(released.released_grants, vec![g_alice.grant_id.clone()]);
    assert_eq!(released.remaining_claims_on_hash, 1);
    assert!(!manager.has_owner_claim(&alice, &shared_hash));
    assert!(manager.has_owner_claim(&bob, &shared_hash));
    assert_eq!(manager.get_grant(&g_alice.grant_id).unwrap().used_bytes, 0);
    assert_eq!(manager.get_grant(&g_bob.grant_id).unwrap().used_bytes, size);
}

#[test]
fn concurrent_reservations_prevent_over_quota_races_and_drop_releases_room() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(1_700_000_000));
    let manager = BucketManager::open_with_clock(
        dir.path(),
        vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 50_000)],
        BucketConfig::default_buckets(),
        clock,
    )
    .unwrap();

    let alice = [0x33u8; 32];
    manager
        .issue_operator_grant(
            Some("op-a".into()),
            DEFAULT_BUCKET_HOSTED,
            alice,
            10_000,
            None,
            RestoreTerms::default(),
            None,
        )
        .unwrap();

    let h1 = sha256(b"blob-1");
    let h2 = sha256(b"blob-2");

    // Reserve 6_000 bytes for h1; concurrent 5_000-byte reservation for h2 must fail.
    let r1 = manager
        .reserve_upload(alice, h1, 6_000, None, true)
        .unwrap();
    let err = manager
        .reserve_upload(alice, h2, 5_000, None, true)
        .err()
        .expect("must exceed quota while r1 is in flight");
    assert!(matches!(
        err,
        BucketError::QuotaExceeded {
            required: 11_000,
            quota: 10_000
        }
    ));

    // Concurrent reservation for the exact same hash h1 shares the 6_000-byte reservation.
    let r1_dup = manager
        .reserve_upload(alice, h1, 6_000, None, true)
        .unwrap();
    assert_eq!(manager.get_grant("op-a").unwrap().reserved_bytes, 6_000);

    // Dropping both releases all reserved room so h2 now fits.
    drop(r1);
    assert_eq!(manager.get_grant("op-a").unwrap().reserved_bytes, 6_000);
    drop(r1_dup);
    assert_eq!(manager.get_grant("op-a").unwrap().reserved_bytes, 0);

    let r2 = manager
        .reserve_upload(alice, h2, 5_000, None, true)
        .unwrap();
    manager.commit_upload(r2).unwrap();
    assert_eq!(manager.get_grant("op-a").unwrap().used_bytes, 5_000);
}

#[test]
fn expiry_during_downtime_honors_grace_and_preserves_other_grant_and_private_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let t0 = 1_700_000_000u64;
    let clock = Arc::new(ManualClock::new(t0));
    let alice = [0x44u8; 32];
    let bob = [0x55u8; 32];
    let shared_hash = sha256(b"shared-backup");
    let alice_only = sha256(b"alice-only");
    let private_own = sha256(b"operator-private-blob");

    {
        let manager = BucketManager::open_with_clock(
            dir.path(),
            vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 100_000)],
            BucketConfig::default_buckets(),
            clock.clone(),
        )
        .unwrap();

        manager
            .issue_operator_grant(
                Some("op-alice".into()),
                DEFAULT_BUCKET_HOSTED,
                alice,
                20_000,
                Some(t0 + 100),
                RestoreTerms {
                    grace_secs: 50,
                    ..RestoreTerms::default()
                },
                None,
            )
            .unwrap();
        manager
            .issue_operator_grant(
                Some("op-bob".into()),
                DEFAULT_BUCKET_HOSTED,
                bob,
                20_000,
                Some(t0 + 1_000),
                RestoreTerms {
                    grace_secs: 50,
                    ..RestoreTerms::default()
                },
                None,
            )
            .unwrap();

        for (owner, hash, size) in [
            (alice, shared_hash, 4_000),
            (alice, alice_only, 3_000),
            (bob, shared_hash, 4_000),
        ] {
            let res = manager
                .reserve_upload(owner, hash, size, None, true)
                .unwrap();
            manager.commit_upload(res).unwrap();
        }
        manager
            .record_private_blob(DEFAULT_BUCKET_OWN, private_own, 2_000)
            .unwrap();
    }

    // Node is stopped while Alice enters grace (t0 + 120 in [100, 150)).
    clock.set(t0 + 120);
    {
        let manager = BucketManager::open_with_clock(
            dir.path(),
            vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 100_000)],
            BucketConfig::default_buckets(),
            clock.clone(),
        )
        .unwrap();

        assert_eq!(
            manager.get_grant("op-alice").unwrap().state,
            GrantState::Grace
        );
        // New uploads are closed during grace, while claims and restore remain active.
        assert!(matches!(
            manager.reserve_upload(alice, sha256(b"new-during-grace"), 100, None, true),
            Err(BucketError::GrantInGrace)
        ));
        assert!(manager.grant_allows_restore("op-alice"));
        assert!(manager.allows_read(&alice_only, Some(alice), ReadEndpoint::Blossom));
        // Private own blob is never readable on public or paid-retrieval endpoints.
        assert!(!manager.allows_read(&private_own, None, ReadEndpoint::PublicHttp));
        assert!(!manager.allows_read(&private_own, None, ReadEndpoint::PaidRetrieval));
        assert!(manager.allows_read(&private_own, None, ReadEndpoint::LocalOwner));

        // Sweep during grace must NOT purge Alice's claims.
        let sweep = manager.sweep_expired().unwrap();
        assert!(sweep.expired_grant_ids.is_empty());
        assert!(manager.has_owner_claim(&alice, &alice_only));
    }

    // Node is stopped past Alice's grace window (t0 + 160 >= 150).
    clock.set(t0 + 160);
    {
        let manager = BucketManager::open_with_clock(
            dir.path(),
            vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 100_000)],
            BucketConfig::default_buckets(),
            clock.clone(),
        )
        .unwrap();

        let sweep = manager.sweep_expired().unwrap();
        assert_eq!(sweep.expired_grant_ids, vec!["op-alice".to_string()]);
        assert!(sweep
            .unclaimed_hashes
            .contains(&(DEFAULT_STORE_ID.into(), alice_only)));
        // Shared hash is still claimed by Bob -> MUST NOT appear in unclaimed_hashes!
        assert!(!sweep
            .unclaimed_hashes
            .iter()
            .any(|(_, hash)| *hash == shared_hash));
        assert!(manager.has_owner_claim(&bob, &shared_hash));
        assert!(!manager.has_owner_claim(&alice, &shared_hash));
        assert_eq!(
            manager.get_grant("op-alice").unwrap().state,
            GrantState::Purged
        );
    }
}

#[test]
fn owner_only_and_private_read_audiences_enforce_least_privilege() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(1_700_000_000));
    let buckets = vec![
        BucketConfig {
            name: "own".into(),
            store_id: DEFAULT_STORE_ID.into(),
            role: BucketRole::Own,
            max_size_bytes: None,
            read_audience: ReadAudience::Private,
            require_encrypted: false,
            mirror_targets: vec![],
        },
        BucketConfig {
            name: "private-hosted".into(),
            store_id: DEFAULT_STORE_ID.into(),
            role: BucketRole::Hosted,
            max_size_bytes: None,
            read_audience: ReadAudience::OwnerOnly,
            require_encrypted: true,
            mirror_targets: vec![],
        },
    ];
    let manager = BucketManager::open_with_clock(
        dir.path(),
        vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 100_000)],
        buckets,
        clock,
    )
    .unwrap();

    let alice = [0x61u8; 32];
    let bob = [0x62u8; 32];
    manager
        .issue_operator_grant(
            Some("op-priv-a".into()),
            "private-hosted",
            alice,
            10_000,
            None,
            RestoreTerms::default(),
            None,
        )
        .unwrap();

    let h_alice = sha256(b"alice-secret-cipher");
    // Unencrypted upload refused because require_encrypted = true.
    assert!(matches!(
        manager.reserve_upload(alice, h_alice, 1_000, Some("private-hosted"), false),
        Err(BucketError::EncryptionRequired)
    ));
    let res = manager
        .reserve_upload(alice, h_alice, 1_000, Some("private-hosted"), true)
        .unwrap();
    manager.commit_upload(res).unwrap();

    assert!(manager.allows_read(&h_alice, Some(alice), ReadEndpoint::Blossom));
    assert!(!manager.allows_read(&h_alice, Some(bob), ReadEndpoint::Blossom));
    assert!(!manager.allows_read(&h_alice, None, ReadEndpoint::PublicHttp));
    assert!(!manager.allows_read(&h_alice, None, ReadEndpoint::PaidRetrieval));
    assert!(manager.allows_read(&h_alice, None, ReadEndpoint::LocalOwner));
}

#[tokio::test]
async fn lease_purchase_reserves_capacity_recovers_after_crash_and_replays_one_debit() {
    let dir = tempfile::tempdir().unwrap();
    let t0 = 1_700_000_000u64;
    let clock = Arc::new(ManualClock::new(t0));
    let mint = "https://mint.test";
    let offer = test_offer(mint, 10_000, 25);
    let receiver = StubLeaseReceiver::new();
    let alice = [0x71u8; 32];
    let bob = [0x72u8; 32];
    let charlie = [0x73u8; 32];

    // Physical capacity = 25_000 with 5_000 reserved for non-hosted -> 20_000 sellable!
    let stores =
        vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 25_000).with_reserved_non_hosted(5_000)];

    // 1. Alice quotes 10_000, Bob quotes 10_000 -> Charlie's 10_000 quote fails BEFORE funds!
    let q_alice;
    let q_bob;
    {
        let manager = BucketManager::open_with_clock(
            dir.path(),
            stores.clone(),
            BucketConfig::default_buckets(),
            clock.clone(),
        )
        .unwrap();

        q_alice = manager
            .create_lease_quote(
                &QuoteRequest {
                    plan_id: "plan-1".into(),
                    owner_pubkey: alice,
                    renew_grant_id: None,
                },
                &offer,
            )
            .unwrap();
        q_bob = manager
            .create_lease_quote(
                &QuoteRequest {
                    plan_id: "plan-1".into(),
                    owner_pubkey: bob,
                    renew_grant_id: None,
                },
                &offer,
            )
            .unwrap();
        let err = manager
            .create_lease_quote(
                &QuoteRequest {
                    plan_id: "plan-1".into(),
                    owner_pubkey: charlie,
                    renew_grant_id: None,
                },
                &offer,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            BucketError::PhysicalCapacityExceeded {
                required: 10_000,
                available: 0
            }
        ));
        assert_eq!(receiver.call_count(), 0);

        // 2. Simulate crash AFTER mint redemption BEFORE grant activation for Alice.
        receiver.issue("tok-alice-1", mint, 25);
        receiver.fail_next_with_unavailable();
        let req_alice = PurchaseRequest {
            purchase_id: "purch-alice-1".into(),
            quote_id: q_alice.quote_id.clone(),
            owner_pubkey: alice,
            mint_url: mint.into(),
            token: "tok-alice-1".into(),
        };
        // Transient mint error leaves PendingSettlement open.
        assert!(matches!(
            manager.settle_lease_purchase(&req_alice, &receiver).await,
            Err(BucketError::PaymentUnavailable(_))
        ));
        // Next attempt redeems, then crashes right before activation!
        let crash = manager
            .settle_lease_purchase_with_hook(&req_alice, &receiver, || {
                Err(BucketError::Journal(
                    "simulated crash before activation".into(),
                ))
            })
            .await;
        assert!(crash.is_err());
        assert_eq!(receiver.call_count(), 2);
        assert!(manager.list_grants(Some(alice)).is_empty());
    }

    // 3. Reopen manager after crash: retry same purchase_id activates the grant WITHOUT calling mint again!
    let manager = BucketManager::open_with_clock(
        dir.path(),
        stores.clone(),
        BucketConfig::default_buckets(),
        clock.clone(),
    )
    .unwrap();
    let req_alice = PurchaseRequest {
        purchase_id: "purch-alice-1".into(),
        quote_id: q_alice.quote_id.clone(),
        owner_pubkey: alice,
        mint_url: mint.into(),
        token: "tok-alice-1".into(),
    };
    let activated = manager
        .settle_lease_purchase(&req_alice, &receiver)
        .await
        .unwrap();
    assert!(!activated.replayed);
    assert_eq!(activated.grant.grant_id, "lease-purch-alice-1");
    assert_eq!(activated.paid_sat, 25);
    assert_eq!(
        receiver.call_count(),
        2,
        "must not ask mint again after Redeemed"
    );

    // 4. Replay after lost reply returns exact same grant & expiry with zero extra debit.
    let replayed = manager
        .settle_lease_purchase(&req_alice, &receiver)
        .await
        .unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.grant.grant_id, activated.grant.grant_id);
    assert_eq!(replayed.grant.expires_at, activated.grant.expires_at);
    assert_eq!(receiver.call_count(), 2);

    // 5. Token replay under a different purchase_id is rejected.
    let replay_attack = PurchaseRequest {
        purchase_id: "purch-bob-replay".into(),
        quote_id: q_bob.quote_id.clone(),
        owner_pubkey: bob,
        mint_url: mint.into(),
        token: "tok-alice-1".into(),
    };
    assert!(matches!(
        manager
            .settle_lease_purchase(&replay_attack, &receiver)
            .await,
        Err(BucketError::TokenReplay)
    ));

    // 6. Simulate crash AFTER mint redeemed BEFORE Redeemed record was written (Bob).
    receiver.issue("tok-bob-1", mint, 25);
    let req_bob = PurchaseRequest {
        purchase_id: "purch-bob-1".into(),
        quote_id: q_bob.quote_id.clone(),
        owner_pubkey: bob,
        mint_url: mint.into(),
        token: "tok-bob-1".into(),
    };
    receiver.fail_next_with_unavailable();
    assert!(matches!(
        manager.settle_lease_purchase(&req_bob, &receiver).await,
        Err(BucketError::PaymentUnavailable(_))
    ));
    // Mint actually consumed the token into our wallet before we died.
    receiver.mark_already_redeemed("tok-bob-1", 25);
    let bob_activated = manager
        .settle_lease_purchase(&req_bob, &receiver)
        .await
        .unwrap();
    assert_eq!(bob_activated.grant.grant_id, "lease-purch-bob-1");

    // 7. Renewal requires a new quote and extends expires_at without consuming extra physical capacity.
    clock.advance(3 * 24 * 3600);
    let renew_quote = manager
        .create_lease_quote(
            &QuoteRequest {
                plan_id: "plan-1".into(),
                owner_pubkey: alice,
                renew_grant_id: Some(activated.grant.grant_id.clone()),
            },
            &offer,
        )
        .unwrap();
    assert_eq!(renew_quote.reserved_capacity_bytes, 0);
    receiver.issue("tok-alice-renew", mint, 25);
    let renewed = manager
        .settle_lease_purchase(
            &PurchaseRequest {
                purchase_id: "purch-alice-renew".into(),
                quote_id: renew_quote.quote_id,
                owner_pubkey: alice,
                mint_url: mint.into(),
                token: "tok-alice-renew".into(),
            },
            &receiver,
        )
        .await
        .unwrap();
    assert_eq!(renewed.grant.grant_id, activated.grant.grant_id);
    assert_eq!(
        renewed.grant.expires_at.unwrap(),
        activated.grant.expires_at.unwrap() + 7 * 24 * 3600
    );
}

#[test]
fn journal_recovers_truncated_tail_record_without_losing_prior_state() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(1_700_000_000));
    let alice = [0x88u8; 32];
    {
        let manager = BucketManager::open_with_clock(
            dir.path(),
            vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 50_000)],
            BucketConfig::default_buckets(),
            clock.clone(),
        )
        .unwrap();
        manager
            .issue_operator_grant(
                Some("op-keep".into()),
                DEFAULT_BUCKET_HOSTED,
                alice,
                10_000,
                None,
                RestoreTerms::default(),
                None,
            )
            .unwrap();
    }

    // Append a torn/unterminated tail line simulating power loss mid-write.
    let mut file = OpenOptions::new()
        .append(true)
        .open(dir.path().join("journal.log"))
        .unwrap();
    file.write_all(b"deadbeef12345678 {\"op\":\"grant-upsert\",\"truncated")
        .unwrap();
    file.sync_all().unwrap();
    drop(file);

    let reopened = BucketManager::open_with_clock(
        dir.path(),
        vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 50_000)],
        BucketConfig::default_buckets(),
        clock,
    )
    .unwrap();
    assert!(reopened.get_grant("op-keep").is_some());
}
