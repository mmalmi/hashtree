//! End-to-end crash-recovery and least-privilege tests for the durable Cashu
//! wallet boundary against a real SQLite-backed CDK `LocalMint` and the real
//! compiled `htree-cashu` helper binary.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cashu_service::simulation::{IssuerMode, LocalMint, PaymentNetwork, VirtualClock};
use cashu_service::{
    create_topup_quote, load_mint_balance, load_wallet_overview, receive_payment_token,
    revoke_pending_payment, send_payment_token, CashuMintBalance, CashuReceivedPayment,
    CashuSentPayment,
};
use hashtree_buckets::{
    BucketConfig, BucketManager, PhysicalStoreConfig, ReadEndpoint, DEFAULT_BUCKET_OWN,
    DEFAULT_STORE_ID,
};
use hashtree_core::{sha256, BlobReply, BlobRequest, BlobRoute, Hash, StoreError};
use hashtree_paid_retrieval::{
    is_transient_cashu_error, validate_cashu_token_mint, AccountState, ClientPolicy, ContentHash,
    DurableCashuClient, DurableCashuReceiver, DurableCashuWallet, DurableSendError, ErrorCode,
    FileAccountStore, FileLedgerStore, PaidBlobProvider, PaidBlobRoute, PaidBlobTransport, Payment,
    PaymentIntent, PaymentReceiver, ProviderConfig, ReceiveError, Reply, Request, RetrievalWallet,
    METHOD_CASHU,
};

use crate::cashu_helper::DurableCashuHelperClient;
use crate::storage_buckets::BucketScopedRoute;

pub(crate) fn try_find_htree_cashu_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "htree-cashu.exe"
    } else {
        "htree-cashu"
    };
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(5) {
            let candidate = ancestor.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
            let debug_candidate = ancestor.join("debug").join(bin_name);
            if debug_candidate.is_file() {
                return Some(debug_candidate);
            }
        }
    }
    if let Ok(path) = std::env::var("CASHU_SERVICE_HELPER") {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub(crate) fn find_htree_cashu_binary() -> PathBuf {
    try_find_htree_cashu_binary().unwrap_or_else(|| {
        panic!(
            "expected compiled htree-cashu binary (run `cargo build -p hashtree-cashu-cli` first)"
        )
    })
}

#[derive(Default)]
struct InProcessWalletState {
    sends: BTreeMap<String, (String, CashuSentPayment)>,
    received: BTreeMap<(String, String), (String, u64)>,
}

/// In-process `DurableCashuClient` fallback used ONLY when `target/debug/htree-cashu`
/// has not been compiled yet (e.g. `scripts/release-gate.sh --lane rust`, which runs
/// `--exclude hashtree-cashu-cli`). Whenever `htree-cashu` is built, tests run the
/// real compiled subprocess binary.
#[derive(Clone)]
pub(crate) struct InProcessDurableCashuClient {
    data_dir: PathBuf,
    state: Arc<Mutex<InProcessWalletState>>,
}

impl InProcessDurableCashuClient {
    fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            state: Arc::new(Mutex::new(InProcessWalletState::default())),
        }
    }

    fn purpose_summary(&self) -> serde_json::Value {
        let state = self.state.lock().unwrap();
        let mut sent = serde_json::Map::new();
        for (purpose, payment) in state.sends.values() {
            let entry = sent.entry(purpose.clone()).or_insert_with(
                || serde_json::json!({ "count": 0u64, "amount_sat": 0u64, "fee_sat": 0u64 }),
            );
            entry["count"] = serde_json::json!(entry["count"].as_u64().unwrap_or(0) + 1);
            entry["amount_sat"] =
                serde_json::json!(entry["amount_sat"].as_u64().unwrap_or(0) + payment.amount_sat);
            entry["fee_sat"] =
                serde_json::json!(entry["fee_sat"].as_u64().unwrap_or(0) + payment.send_fee_sat);
        }
        let mut received = serde_json::Map::new();
        for (purpose, amount) in state.received.values() {
            let entry = received
                .entry(purpose.clone())
                .or_insert_with(|| serde_json::json!({ "count": 0u64, "amount_sat": 0u64 }));
            entry["count"] = serde_json::json!(entry["count"].as_u64().unwrap_or(0) + 1);
            entry["amount_sat"] =
                serde_json::json!(entry["amount_sat"].as_u64().unwrap_or(0) + *amount);
        }
        serde_json::json!({ "sent": sent, "received": received })
    }
}

fn norm_mint(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

#[async_trait]
impl DurableCashuClient for InProcessDurableCashuClient {
    async fn send_request(
        &self,
        request_id: &str,
        mint_url: &str,
        amount_sat: u64,
        max_fee_sat: u64,
        purpose: &str,
    ) -> Result<CashuSentPayment, DurableSendError> {
        if let Some((_, existing)) = self.state.lock().unwrap().sends.get(request_id).cloned() {
            return Ok(existing);
        }
        let sent = send_payment_token(&self.data_dir, mint_url, amount_sat)
            .await
            .map_err(|err| {
                let msg = format!("{err:#}");
                let lower = msg.to_ascii_lowercase();
                if lower.contains("insufficient") || lower.contains("not enough") {
                    DurableSendError::InsufficientFunds
                } else if is_transient_cashu_error(&msg) {
                    DurableSendError::Unavailable(msg)
                } else {
                    DurableSendError::Rejected(msg)
                }
            })?;
        if sent.send_fee_sat > max_fee_sat {
            let _ =
                revoke_pending_payment(&self.data_dir, &sent.mint_url, &sent.operation_id).await;
            return Err(DurableSendError::FeeExceeded {
                send_fee_sat: sent.send_fee_sat,
                max_fee_sat,
            });
        }
        self.state
            .lock()
            .unwrap()
            .sends
            .insert(request_id.to_string(), (purpose.to_string(), sent.clone()));
        Ok(sent)
    }

    async fn recover_send(
        &self,
        request_id: &str,
    ) -> Result<Option<CashuSentPayment>, DurableSendError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .sends
            .get(request_id)
            .map(|(_, p)| p.clone()))
    }

    async fn revoke_payment(&self, mint_url: &str, operation_id: &str) -> Result<(), String> {
        revoke_pending_payment(&self.data_dir, mint_url, operation_id)
            .await
            .map(|_| ())
            .map_err(|err| format!("{err:#}"))
    }

    async fn mint_balance(&self, mint_url: &str) -> Result<CashuMintBalance, String> {
        load_mint_balance(&self.data_dir, mint_url)
            .await
            .map_err(|err| format!("{err:#}"))
    }

    async fn receive_reconcile(
        &self,
        mint_url: &str,
        token: &str,
        purpose: &str,
    ) -> Result<CashuReceivedPayment, ReceiveError> {
        validate_cashu_token_mint(mint_url, token)?;
        let key = (norm_mint(mint_url), hex::encode(sha256(token.as_bytes())));
        if let Some((_, amount)) = self.state.lock().unwrap().received.get(&key).cloned() {
            return Ok(CashuReceivedPayment {
                mint_url: mint_url.to_string(),
                unit: "sat".to_string(),
                amount_sat: amount,
            });
        }
        match receive_payment_token(&self.data_dir, token).await {
            Ok(received) => {
                self.state
                    .lock()
                    .unwrap()
                    .received
                    .insert(key, (purpose.to_string(), received.amount_sat));
                Ok(received)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if is_transient_cashu_error(&msg) {
                    Err(ReceiveError::Unavailable(msg))
                } else {
                    Err(ReceiveError::Rejected(msg))
                }
            }
        }
    }

    async fn lookup_received(
        &self,
        mint_url: &str,
        token_hash_hex: &str,
    ) -> Result<Option<u64>, ReceiveError> {
        let key = (norm_mint(mint_url), token_hash_hex.to_ascii_lowercase());
        Ok(self
            .state
            .lock()
            .unwrap()
            .received
            .get(&key)
            .map(|(_, a)| *a))
    }
}

#[derive(Clone)]
pub(crate) enum TestDurableCashuClient {
    Helper(DurableCashuHelperClient),
    InProcess(InProcessDurableCashuClient),
}

impl TestDurableCashuClient {
    pub(crate) fn for_dir(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        if let Some(bin) = try_find_htree_cashu_binary() {
            Self::Helper(DurableCashuHelperClient::new(bin, data_dir))
        } else if std::env::var("REQUIRE_HTREE_CASHU_BIN").is_ok() {
            panic!(
                "REQUIRE_HTREE_CASHU_BIN is set but compiled htree-cashu binary was not found (current_exe={:?}, CASHU_SERVICE_HELPER={:?})",
                std::env::current_exe(),
                std::env::var("CASHU_SERVICE_HELPER")
            );
        } else {
            Self::InProcess(InProcessDurableCashuClient::new(data_dir))
        }
    }

    pub(crate) async fn purpose_summary(&self) -> anyhow::Result<serde_json::Value> {
        match self {
            Self::Helper(h) => h.purpose_summary().await,
            Self::InProcess(ip) => Ok(ip.purpose_summary()),
        }
    }
}

#[async_trait]
impl DurableCashuClient for TestDurableCashuClient {
    async fn send_request(
        &self,
        request_id: &str,
        mint_url: &str,
        amount_sat: u64,
        max_fee_sat: u64,
        purpose: &str,
    ) -> Result<CashuSentPayment, DurableSendError> {
        match self {
            Self::Helper(h) => {
                h.send_request(request_id, mint_url, amount_sat, max_fee_sat, purpose)
                    .await
            }
            Self::InProcess(ip) => {
                ip.send_request(request_id, mint_url, amount_sat, max_fee_sat, purpose)
                    .await
            }
        }
    }

    async fn recover_send(
        &self,
        request_id: &str,
    ) -> Result<Option<CashuSentPayment>, DurableSendError> {
        match self {
            Self::Helper(h) => h.recover_send(request_id).await,
            Self::InProcess(ip) => ip.recover_send(request_id).await,
        }
    }

    async fn revoke_payment(&self, mint_url: &str, operation_id: &str) -> Result<(), String> {
        match self {
            Self::Helper(h) => h.revoke_payment(mint_url, operation_id).await,
            Self::InProcess(ip) => ip.revoke_payment(mint_url, operation_id).await,
        }
    }

    async fn mint_balance(&self, mint_url: &str) -> Result<CashuMintBalance, String> {
        match self {
            Self::Helper(h) => h.mint_balance(mint_url).await,
            Self::InProcess(ip) => ip.mint_balance(mint_url).await,
        }
    }

    async fn receive_reconcile(
        &self,
        mint_url: &str,
        token: &str,
        purpose: &str,
    ) -> Result<CashuReceivedPayment, ReceiveError> {
        match self {
            Self::Helper(h) => h.receive_reconcile(mint_url, token, purpose).await,
            Self::InProcess(ip) => ip.receive_reconcile(mint_url, token, purpose).await,
        }
    }

    async fn lookup_received(
        &self,
        mint_url: &str,
        token_hash_hex: &str,
    ) -> Result<Option<u64>, ReceiveError> {
        match self {
            Self::Helper(h) => h.lookup_received(mint_url, token_hash_hex).await,
            Self::InProcess(ip) => ip.lookup_received(mint_url, token_hash_hex).await,
        }
    }
}

pub(crate) async fn fund_local_wallet(
    data_dir: &Path,
    mint: &LocalMint,
    network: &PaymentNetwork,
    amount_sat: u64,
) {
    let quote = create_topup_quote(data_dir, mint.url(), amount_sat)
        .await
        .unwrap();
    network
        .orchestrator_funding()
        .settle_external(&quote.payment_request)
        .unwrap();
    let _ = load_wallet_overview(data_dir, true).await.unwrap();
}

struct CountingRoute {
    hash: Hash,
    body: Vec<u8>,
    reads: Arc<AtomicUsize>,
}

#[async_trait]
impl BlobRoute for CountingRoute {
    async fn route(&self, request: BlobRequest) -> Result<BlobReply, StoreError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if request.hash == self.hash {
            Ok(BlobReply::Data(self.body.clone()))
        } else {
            Ok(BlobReply::NoResult)
        }
    }
}

struct DirectTransport(PaidBlobProvider);

#[async_trait]
impl PaidBlobTransport for DirectTransport {
    async fn exchange(&self, request: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        Ok(self.0.handle(Some("peer-buyer"), &request).await)
    }

    fn authenticates_peer(&self) -> bool {
        true
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn durable_cashu_boundary_recovers_buyer_and_seller_crashes_on_local_mint() {
    let temp = tempfile::tempdir().unwrap();
    let buyer_dir = temp.path().join("buyer");
    let seller_dir = temp.path().join("seller");

    let clock = Arc::new(VirtualClock::new(1_700_000_000));
    let network = PaymentNetwork::new(91, 0, clock);
    let mint = LocalMint::start(
        temp.path(),
        network.clone(),
        "retrieval-crash-mint",
        IssuerMode::Withdrawable,
    )
    .await
    .unwrap();
    fund_local_wallet(&buyer_dir, &mint, &network, 64).await;

    let buyer_helper = TestDurableCashuClient::for_dir(&buyer_dir);
    let seller_helper = TestDurableCashuClient::for_dir(&seller_dir);
    let buyer_wallet = Arc::new(DurableCashuWallet::new(
        buyer_helper.clone(),
        vec![mint.url().to_string()],
    ));
    let seller_receiver = Arc::new(DurableCashuReceiver::new(seller_helper.clone()));

    let public_body = vec![0xAB; 4096];
    let public_hash = sha256(&public_body);
    let private_body = vec![0xCD; 2048];
    let private_hash = sha256(&private_body);

    let buckets = Arc::new(
        BucketManager::open(
            temp.path().join("buckets"),
            vec![PhysicalStoreConfig::new(DEFAULT_STORE_ID, 1024 * 1024)],
            BucketConfig::default_buckets(),
        )
        .unwrap(),
    );
    buckets
        .record_private_blob(DEFAULT_BUCKET_OWN, private_hash, private_body.len() as u64)
        .unwrap();

    let reads = Arc::new(AtomicUsize::new(0));
    let base_route: Arc<dyn BlobRoute> = Arc::new(CountingRoute {
        hash: public_hash,
        body: public_body.clone(),
        reads: reads.clone(),
    });
    let scoped_route: Arc<dyn BlobRoute> = Arc::new(BucketScopedRoute::new(
        base_route,
        buckets.clone(),
        ReadEndpoint::PaidRetrieval,
        None,
    ));

    let mut provider_config = ProviderConfig::new(
        crate::paid_retrieval::DEFAULT_TARIFF,
        vec![mint.url().to_string()],
    );
    provider_config.grace_msat = 0;
    provider_config.min_topup_sat = 1;
    let ledger_dir = temp.path().join("seller-ledger");
    std::fs::create_dir_all(&ledger_dir).unwrap();
    let ledger = Arc::new(FileLedgerStore::open(&ledger_dir).unwrap());
    let probe_buckets = buckets.clone();
    let probe_pub = public_hash;
    let probe_priv = private_hash;
    let provider = PaidBlobProvider::open(
        scoped_route.clone(),
        seller_receiver.clone(),
        provider_config.clone(),
        ledger,
    )
    .unwrap()
    .with_size_probe(Arc::new(move |h| {
        if !probe_buckets.allows_read(h, None, ReadEndpoint::PaidRetrieval) {
            return None;
        }
        if *h == probe_pub {
            Some(4096)
        } else if *h == probe_priv {
            Some(2048)
        } else {
            None
        }
    }));

    // 1. Private "own" blob returns NoResult with ZERO body reads!
    let priv_req = Request::Get {
        hash: ContentHash::Sha256(private_hash),
        account: None,
        max_msat: 100_000,
        htl: 1,
        payment: None,
    };
    let priv_reply = Reply::decode(
        &provider
            .handle(Some("peer-buyer"), &priv_req.encode())
            .await,
    )
    .unwrap();
    assert!(matches!(priv_reply, Reply::NoResult { .. }));
    assert_eq!(reads.load(Ordering::SeqCst), 0);

    // 2. Unfunded probe for public blob returns Quote from size_probe with ZERO body reads!
    let pub_req = Request::Get {
        hash: ContentHash::Sha256(public_hash),
        account: None,
        max_msat: 100_000,
        htl: 1,
        payment: None,
    };
    let quote_reply =
        Reply::decode(&provider.handle(Some("peer-buyer"), &pub_req.encode()).await).unwrap();
    assert!(matches!(quote_reply, Reply::Quote(_)));
    assert_eq!(reads.load(Ordering::SeqCst), 0);

    // 3. Simulate crash on BUYER after wallet committed a send token, before PaidBuyer saved PendingPayment:
    //    Write only `intent` to AccountState, run wallet.pay(payment_id) directly, then restart PaidBuyer!
    let payment_id = [0x42u8; 16];
    let pay_req = hashtree_paid_retrieval::PaymentRequest {
        provider: "seller".into(),
        mints: vec![mint.url().to_string()],
        amount_sat: 8,
        max_fee_sat: 1,
        lock: None,
        payment_id,
    };
    let pre_crash_payment = buyer_wallet.pay(&pay_req).await.unwrap();
    assert_eq!(
        load_mint_balance(&buyer_dir, mint.url())
            .await
            .unwrap()
            .balance_sat,
        56
    );
    // Recover by payment_id must find the exact token without spending again.
    let recovered = buyer_wallet.recover(&payment_id).await.unwrap().unwrap();
    assert_eq!(recovered.token, pre_crash_payment.token);

    // Restart PaidBlobRoute with persisted intent only (simulating crash between wallet send and account save).
    let account_path = temp.path().join("buyer-account");
    let mut crashed_state = AccountState::new();
    crashed_state.intent = Some(PaymentIntent {
        id: payment_id,
        amount_sat: 8,
        mints: vec![mint.url().to_string()],
    });
    let account_store = Arc::new(FileAccountStore::new(&account_path));
    let transport = Arc::new(DirectTransport(provider.clone()));
    let policy = ClientPolicy {
        mints: vec![mint.url().to_string()],
        topup_sat: 8,
        max_prepaid_msat: 16_000,
        ..ClientPolicy::default()
    };
    let route = PaidBlobRoute::with_store(
        "seller",
        transport,
        buyer_wallet.clone(),
        policy,
        crashed_state,
        account_store,
    );

    // Fetching the blob recovers the pre-crash token, sends it once, and gets the blob!
    let got = route
        .route(BlobRequest {
            hash: public_hash,
            htl: 1,
        })
        .await
        .unwrap();
    match got {
        BlobReply::Data(bytes) => assert_eq!(bytes, public_body),
        other => panic!("expected Data after crash recovery, got {other:?}"),
    }
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    // Only ONE 8-sat spend ever happened from the buyer's wallet!
    assert_eq!(
        load_mint_balance(&buyer_dir, mint.url())
            .await
            .unwrap()
            .balance_sat,
        56
    );
    assert_eq!(
        load_mint_balance(&seller_dir, mint.url())
            .await
            .unwrap()
            .balance_sat,
        8
    );

    // 4. Simulate crash on SELLER after mint redemption, before seller ledger recorded Credited:
    //    Send a second 4-sat token, redeem it directly into seller_receiver, then replay Pay to a fresh provider!
    let payment_id_2 = [0x99u8; 16];
    let tok2 = buyer_wallet
        .pay(&hashtree_paid_retrieval::PaymentRequest {
            provider: "seller".into(),
            mints: vec![mint.url().to_string()],
            amount_sat: 4,
            max_fee_sat: 1,
            lock: None,
            payment_id: payment_id_2,
        })
        .await
        .unwrap();
    // Mint redeems & records in seller's durable WAL, simulating crash before provider ledger commits!
    let redeemed_sat = seller_receiver
        .receive(mint.url(), &tok2.token)
        .await
        .unwrap();
    assert_eq!(redeemed_sat, 4);
    assert_eq!(
        seller_receiver
            .already_received(mint.url(), &tok2.token)
            .await
            .unwrap(),
        Some(4)
    );

    // Provider receives Pay for the already-redeemed token; receive_reconcile returns `already_received`
    // so the buyer receives Paid { credited_msat: 4000 } cleanly (zero lost sats)!
    let pay_msg = Request::Pay {
        account: None,
        payment: Payment {
            id: payment_id_2,
            method: METHOD_CASHU.to_string(),
            mint: mint.url().to_string(),
            token: tok2.token.clone(),
        },
    };
    let pay_reply =
        Reply::decode(&provider.handle(Some("peer-buyer"), &pay_msg.encode()).await).unwrap();
    match pay_reply {
        Reply::Paid { credited_msat, .. } => assert_eq!(credited_msat, 4_000),
        other => panic!("expected Paid on seller crash recovery, got {other:?}"),
    }

    // 5. Transient mint error (unreachable loopback port) must produce ErrorCode::Retry, NOT Invalid!
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let dead_mint = format!("http://{dead_addr}");
    let raw_v3 = format!(r#"{{"token":[{{"mint":"{dead_mint}","proofs":[]}}],"unit":"sat"}}"#);
    use base64::Engine;
    let fake_dead_token = format!(
        "cashuA{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw_v3.as_bytes())
    );
    let dead_provider = PaidBlobProvider::new(
        scoped_route,
        seller_receiver.clone(),
        ProviderConfig::new(
            crate::paid_retrieval::DEFAULT_TARIFF,
            vec![dead_mint.clone()],
        ),
    );
    let dead_pay = Request::Pay {
        account: None,
        payment: Payment {
            id: [0x77u8; 16],
            method: METHOD_CASHU.to_string(),
            mint: dead_mint,
            token: fake_dead_token,
        },
    };
    let dead_reply = Reply::decode(
        &dead_provider
            .handle(Some("peer-buyer"), &dead_pay.encode())
            .await,
    )
    .unwrap();
    match dead_reply {
        Reply::Error {
            code: ErrorCode::Retry,
            ..
        } => {}
        other => panic!("expected ErrorCode::Retry for unreachable mint, got {other:?}"),
    }
}
