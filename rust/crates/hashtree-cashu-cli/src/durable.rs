//! Durable, request-keyed Cashu send/receive reconciliation layer for `htree-cashu`.
//!
//! Keeps an fsynced, SHA-256 checksummed append-only WAL under `<data_dir>/cashu/`
//! guarded by an exclusive advisory lock so:
//! - Retrying `send-request` with the same `request_id` after an IPC or parent crash
//!   returns the exact previously generated token (1 debit, never 2).
//! - `recover-send --request-id` recovers a sent token after a crash before parent commit.
//! - `max_fee_sat` is strictly enforced; if the mint fee exceeds `max_fee_sat`, the
//!   unredeemed token is immediately revoked and a structured `fee_exceeded` reply is returned.
//! - `receive-reconcile` records every received `(mint_url, sha256(token)) -> amount_sat`
//!   before returning, returns `already_received` on replay after a crash, and classifies
//!   transient mint/network errors as `unavailable` vs permanent rejections as `rejected`.
//! - Retrieval debits (`retrieval`) and storage-lease debits (`storage-lease`) are tagged
//!   with distinct purposes so accounting never conflates them.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cashu_service::{
    load_mint_balance, receive_payment_token, revoke_pending_payment, send_payment_token,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const WAL_HEADER: &str = "HTREE-CASHU-WAL-V1";
const WAL_FILE_NAME: &str = "durable-wallet.wal";
const LOCK_FILE_NAME: &str = "durable-wallet.lock";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentRecord {
    pub request_id: String,
    pub purpose: String,
    pub mint_url: String,
    pub unit: String,
    pub amount_sat: u64,
    pub send_fee_sat: u64,
    pub operation_id: String,
    pub token: String,
    pub created_at_unix: u64,
    #[serde(default)]
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceivedRecord {
    pub token_hash: String,
    pub mint_url: String,
    pub unit: String,
    pub amount_sat: u64,
    pub purpose: String,
    pub received_at_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WalEntry {
    Sent(SentRecord),
    SendRevoked {
        request_id: String,
        revoked_at_unix: u64,
    },
    Received(ReceivedRecord),
}

#[derive(Debug, Default)]
struct WalState {
    sent_by_request: BTreeMap<String, SentRecord>,
    received_by_mint_hash: BTreeMap<(String, String), ReceivedRecord>,
}

pub fn normalize_mint(mint_url: &str) -> String {
    mint_url.trim().trim_end_matches('/').to_string()
}

pub fn token_hash_hex(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.trim().as_bytes());
    hex::encode(hasher.finalize())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn wallet_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("cashu")
}

fn wal_path(data_dir: &Path) -> PathBuf {
    wallet_dir(data_dir).join(WAL_FILE_NAME)
}

fn lock_path(data_dir: &Path) -> PathBuf {
    wallet_dir(data_dir).join(LOCK_FILE_NAME)
}

fn secure_permissions(path: &Path, is_dir: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if is_dir { 0o700 } else { 0o600 };
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, is_dir);
    }
}

struct WalletLock(File);

impl WalletLock {
    fn acquire(data_dir: &Path) -> Result<Self> {
        let dir = wallet_dir(data_dir);
        fs::create_dir_all(&dir).context("failed to create cashu durable wallet directory")?;
        secure_permissions(&dir, true);
        let path = lock_path(data_dir);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .context("failed to open cashu durable wallet lock")?;
        secure_permissions(&path, false);
        file.lock().context("failed to lock cashu durable wallet")?;
        Ok(Self(file))
    }
}

impl Drop for WalletLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn load_wal(data_dir: &Path) -> Result<WalState> {
    let path = wal_path(data_dir);
    let mut state = WalState::default();
    if !path.exists() {
        return Ok(state);
    }
    let file = File::open(&path).context("failed to open cashu durable WAL")?;
    let reader = BufReader::new(file);
    let mut lines = reader.lines();
    let Some(first) = lines.next() else {
        return Ok(state);
    };
    let header = first.context("failed to read cashu durable WAL header")?;
    if header.trim() != WAL_HEADER {
        anyhow::bail!("unexpected cashu durable WAL header: {header}");
    }
    for line_res in lines {
        let line = match line_res {
            Ok(line) => line,
            Err(_) => break, // truncated tail on crash
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((checksum, payload)) = trimmed.split_once('\t') else {
            break;
        };
        if checksum != sha256_hex(payload.as_bytes()) {
            break;
        }
        let Ok(entry) = serde_json::from_str::<WalEntry>(payload) else {
            break;
        };
        apply_entry(&mut state, entry);
    }
    Ok(state)
}

fn apply_entry(state: &mut WalState, entry: WalEntry) {
    match entry {
        WalEntry::Sent(record) => {
            state
                .sent_by_request
                .insert(record.request_id.clone(), record);
        }
        WalEntry::SendRevoked { request_id, .. } => {
            if let Some(rec) = state.sent_by_request.get_mut(&request_id) {
                rec.revoked = true;
            }
        }
        WalEntry::Received(record) => {
            let key = (normalize_mint(&record.mint_url), record.token_hash.clone());
            state.received_by_mint_hash.insert(key, record);
        }
    }
}

fn append_wal(data_dir: &Path, entry: &WalEntry) -> Result<()> {
    let path = wal_path(data_dir);
    let needs_header = !path.exists() || fs::metadata(&path).map(|m| m.len()).unwrap_or(0) == 0;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .context("failed to open cashu durable WAL for append")?;
    secure_permissions(&path, false);
    if needs_header {
        writeln!(file, "{WAL_HEADER}")?;
    }
    let payload = serde_json::to_string(entry)?;
    let checksum = sha256_hex(payload.as_bytes());
    writeln!(file, "{checksum}\t{payload}")?;
    file.sync_data()
        .context("failed to sync cashu durable WAL")?;
    Ok(())
}

/// Classify a wallet/mint error message as transient (`Unavailable`) vs permanent (`Rejected`).
pub fn is_transient_mint_error(err_text: &str) -> bool {
    let lower = err_text.to_ascii_lowercase();
    // Explicit permanent token/proof rejections take precedence.
    let permanent_markers = [
        "already spent",
        "token already",
        "proof already",
        "failed to parse cashu token",
        "must contain exactly one mint",
        "unsupported cashu token unit",
        "invalid token",
        "invalid proof",
        "keyset",
        "bad signature",
        "invalid signature",
        "unknown mint",
        "insufficient",
    ];
    if permanent_markers.iter().any(|m| lower.contains(m)) {
        return false;
    }
    let transient_markers = [
        "timed out",
        "timeout",
        "connection refused",
        "connection reset",
        "connection closed",
        "connect error",
        "error sending request",
        "dns",
        "network",
        "unreachable",
        "temporarily unavailable",
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        "too many requests",
        "rate limit",
        "500",
        "502",
        "503",
        "504",
        "429",
        "database is locked",
        "sqlite_busy",
        "hyper",
        "reqwest",
        "broken pipe",
        "eof",
    ];
    transient_markers.iter().any(|m| lower.contains(m))
}

fn format_error_chain(err: &anyhow::Error) -> String {
    err.chain()
        .map(|cause| cause.to_string())
        .collect::<Vec<_>>()
        .join(": ")
}

/// Request-keyed Cashu send with exact `max_fee_sat` enforcement and WAL persistence.
pub async fn send_request(
    data_dir: &Path,
    request_id: &str,
    mint_url: &str,
    amount_sat: u64,
    max_fee_sat: u64,
    purpose: &str,
) -> Result<Value> {
    let _lock = WalletLock::acquire(data_dir)?;
    let norm_mint = normalize_mint(mint_url);
    let state = load_wal(data_dir)?;

    if let Some(existing) = state.sent_by_request.get(request_id) {
        if !existing.revoked {
            if normalize_mint(&existing.mint_url) != norm_mint || existing.amount_sat != amount_sat
            {
                return Ok(json!({
                    "status": "rejected",
                    "error": "request_id already used for a different mint or amount",
                }));
            }
            return Ok(json!({
                "status": "ok",
                "replayed": true,
                "request_id": existing.request_id,
                "purpose": existing.purpose,
                "mint_url": existing.mint_url,
                "unit": existing.unit,
                "amount_sat": existing.amount_sat,
                "send_fee_sat": existing.send_fee_sat,
                "operation_id": existing.operation_id,
                "token": existing.token,
            }));
        }
    }

    if amount_sat == 0 {
        return Ok(json!({
            "status": "rejected",
            "error": "amount_sat must be greater than zero",
        }));
    }

    let balance = match load_mint_balance(data_dir, &norm_mint).await {
        Ok(b) => b,
        Err(err) => {
            let msg = format_error_chain(&err);
            let status = if is_transient_mint_error(&msg) {
                "unavailable"
            } else {
                "rejected"
            };
            return Ok(json!({ "status": status, "error": msg }));
        }
    };
    if balance.balance_sat < amount_sat {
        return Ok(json!({
            "status": "insufficient_funds",
            "balance_sat": balance.balance_sat,
            "required_sat": amount_sat,
        }));
    }

    let sent = match send_payment_token(data_dir, &norm_mint, amount_sat).await {
        Ok(sent) => sent,
        Err(err) => {
            let msg = format_error_chain(&err);
            let lower = msg.to_ascii_lowercase();
            let status = if lower.contains("insufficient") {
                "insufficient_funds"
            } else if is_transient_mint_error(&msg) {
                "unavailable"
            } else {
                "rejected"
            };
            return Ok(json!({ "status": status, "error": msg }));
        }
    };

    if sent.send_fee_sat > max_fee_sat {
        let revoked = revoke_pending_payment(data_dir, &sent.mint_url, &sent.operation_id)
            .await
            .is_ok();
        return Ok(json!({
            "status": "fee_exceeded",
            "send_fee_sat": sent.send_fee_sat,
            "max_fee_sat": max_fee_sat,
            "revoked": revoked,
            "error": format!(
                "mint send fee {} sat exceeds max_fee_sat {}",
                sent.send_fee_sat, max_fee_sat
            ),
        }));
    }

    let record = SentRecord {
        request_id: request_id.to_string(),
        purpose: purpose.to_string(),
        mint_url: sent.mint_url.clone(),
        unit: sent.unit.clone(),
        amount_sat: sent.amount_sat,
        send_fee_sat: sent.send_fee_sat,
        operation_id: sent.operation_id.clone(),
        token: sent.token.clone(),
        created_at_unix: now_unix(),
        revoked: false,
    };
    append_wal(data_dir, &WalEntry::Sent(record.clone()))?;

    Ok(json!({
        "status": "ok",
        "replayed": false,
        "request_id": record.request_id,
        "purpose": record.purpose,
        "mint_url": record.mint_url,
        "unit": record.unit,
        "amount_sat": record.amount_sat,
        "send_fee_sat": record.send_fee_sat,
        "operation_id": record.operation_id,
        "token": record.token,
    }))
}

pub fn recover_send(data_dir: &Path, request_id: &str) -> Result<Value> {
    let _lock = WalletLock::acquire(data_dir)?;
    let state = load_wal(data_dir)?;
    match state.sent_by_request.get(request_id) {
        Some(record) if !record.revoked => Ok(json!({
            "status": "found",
            "request_id": record.request_id,
            "purpose": record.purpose,
            "mint_url": record.mint_url,
            "unit": record.unit,
            "amount_sat": record.amount_sat,
            "send_fee_sat": record.send_fee_sat,
            "operation_id": record.operation_id,
            "token": record.token,
        })),
        _ => Ok(json!({ "status": "not_found" })),
    }
}

pub async fn revoke_request(data_dir: &Path, request_id: &str) -> Result<Value> {
    let _lock = WalletLock::acquire(data_dir)?;
    let state = load_wal(data_dir)?;
    let Some(record) = state.sent_by_request.get(request_id).cloned() else {
        return Ok(json!({ "status": "not_found" }));
    };
    if record.revoked {
        return Ok(json!({ "status": "already_revoked", "revoked_sat": 0 }));
    }
    let revoked_sat =
        revoke_pending_payment(data_dir, &record.mint_url, &record.operation_id).await?;
    append_wal(
        data_dir,
        &WalEntry::SendRevoked {
            request_id: request_id.to_string(),
            revoked_at_unix: now_unix(),
        },
    )?;
    Ok(json!({
        "status": "ok",
        "revoked_sat": revoked_sat,
    }))
}

/// Durable receive with mint/unit validation, WAL fingerprint deduplication,
/// and strict `unavailable` vs `rejected` error classification.
pub async fn receive_reconcile(
    data_dir: &Path,
    expected_mint: &str,
    token: &str,
    purpose: &str,
) -> Result<Value> {
    let _lock = WalletLock::acquire(data_dir)?;
    let trimmed = token.trim();
    let norm_mint = normalize_mint(expected_mint);
    let token_hash = token_hash_hex(trimmed);
    let state = load_wal(data_dir)?;

    if let Some(existing) = state
        .received_by_mint_hash
        .get(&(norm_mint.clone(), token_hash.clone()))
    {
        return Ok(json!({
            "status": "already_received",
            "mint_url": existing.mint_url,
            "unit": existing.unit,
            "amount_sat": existing.amount_sat,
            "token_hash": existing.token_hash,
            "purpose": existing.purpose,
        }));
    }

    match receive_payment_token(data_dir, trimmed).await {
        Ok(received) => {
            if received.unit != "sat" || normalize_mint(&received.mint_url) != norm_mint {
                return Ok(json!({
                    "status": "rejected",
                    "error": format!(
                        "received token mint/unit mismatch: got {} ({}), expected {} (sat)",
                        received.mint_url, received.unit, norm_mint
                    ),
                }));
            }
            let record = ReceivedRecord {
                token_hash: token_hash.clone(),
                mint_url: normalize_mint(&received.mint_url),
                unit: received.unit.clone(),
                amount_sat: received.amount_sat,
                purpose: purpose.to_string(),
                received_at_unix: now_unix(),
            };
            append_wal(data_dir, &WalEntry::Received(record.clone()))?;
            Ok(json!({
                "status": "ok",
                "mint_url": record.mint_url,
                "unit": record.unit,
                "amount_sat": record.amount_sat,
                "token_hash": record.token_hash,
                "purpose": record.purpose,
            }))
        }
        Err(err) => {
            let msg = format_error_chain(&err);
            let status = if is_transient_mint_error(&msg) {
                "unavailable"
            } else {
                "rejected"
            };
            Ok(json!({
                "status": status,
                "error": msg,
            }))
        }
    }
}

pub fn lookup_received(data_dir: &Path, expected_mint: &str, token_hash: &str) -> Result<Value> {
    let _lock = WalletLock::acquire(data_dir)?;
    let norm_mint = normalize_mint(expected_mint);
    let state = load_wal(data_dir)?;
    match state
        .received_by_mint_hash
        .get(&(norm_mint, token_hash.trim().to_ascii_lowercase()))
    {
        Some(record) => Ok(json!({
            "status": "found",
            "mint_url": record.mint_url,
            "unit": record.unit,
            "amount_sat": record.amount_sat,
            "token_hash": record.token_hash,
            "purpose": record.purpose,
        })),
        None => Ok(json!({ "status": "not_found" })),
    }
}

/// Summarize wallet spends and receipts grouped by purpose (`retrieval` vs `storage-lease`).
pub fn purpose_summary(data_dir: &Path) -> Result<Value> {
    let _lock = WalletLock::acquire(data_dir)?;
    let state = load_wal(data_dir)?;
    let mut sent_by_purpose: BTreeMap<String, (u64, u64, usize)> = BTreeMap::new();
    for rec in state.sent_by_request.values() {
        if rec.revoked {
            continue;
        }
        let entry = sent_by_purpose.entry(rec.purpose.clone()).or_default();
        entry.0 = entry.0.saturating_add(rec.amount_sat);
        entry.1 = entry.1.saturating_add(rec.send_fee_sat);
        entry.2 += 1;
    }
    let mut received_by_purpose: BTreeMap<String, (u64, usize)> = BTreeMap::new();
    for rec in state.received_by_mint_hash.values() {
        let entry = received_by_purpose.entry(rec.purpose.clone()).or_default();
        entry.0 = entry.0.saturating_add(rec.amount_sat);
        entry.1 += 1;
    }
    let sent_map: serde_json::Map<String, Value> = sent_by_purpose
        .into_iter()
        .map(|(purpose, (amount_sat, fee_sat, count))| {
            (
                purpose,
                json!({ "amount_sat": amount_sat, "fee_sat": fee_sat, "count": count }),
            )
        })
        .collect();
    let recv_map: serde_json::Map<String, Value> = received_by_purpose
        .into_iter()
        .map(|(purpose, (amount_sat, count))| {
            (purpose, json!({ "amount_sat": amount_sat, "count": count }))
        })
        .collect();
    Ok(json!({
        "sent": sent_map,
        "received": recv_map,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cashu_service::simulation::{IssuerMode, LocalMint, PaymentNetwork, VirtualClock};
    use cashu_service::{create_topup_quote, load_wallet_overview};
    use std::sync::Arc;

    async fn fund_wallet(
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_mint_durable_send_recovery_receive_reconcile_and_purpose_isolation() {
        let temp = tempfile::tempdir().unwrap();
        let buyer_dir = temp.path().join("buyer");
        let seller_dir = temp.path().join("seller");

        let clock = Arc::new(VirtualClock::new(1_700_000_000));
        let network = PaymentNetwork::new(77, 0, clock);
        let mint = LocalMint::start(
            temp.path(),
            network.clone(),
            "durable-test",
            IssuerMode::Withdrawable,
        )
        .await
        .unwrap();
        fund_wallet(&buyer_dir, &mint, &network, 64).await;

        // 1. Send with request_id for storage-lease.
        let first = send_request(
            &buyer_dir,
            "lease-purchase-1",
            mint.url(),
            16,
            1,
            "storage-lease",
        )
        .await
        .unwrap();
        assert_eq!(first["status"], "ok");
        assert_eq!(first["replayed"], false);
        let token = first["token"].as_str().unwrap().to_string();

        // 2. Retry exact same request_id (simulating crash after wallet commit before buyer write):
        //    must replay the EXACT token and NOT debit a second time!
        let replay = send_request(
            &buyer_dir,
            "lease-purchase-1",
            mint.url(),
            16,
            1,
            "storage-lease",
        )
        .await
        .unwrap();
        assert_eq!(replay["status"], "ok");
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["token"].as_str().unwrap(), token);
        assert_eq!(
            load_mint_balance(&buyer_dir, mint.url())
                .await
                .unwrap()
                .balance_sat,
            48
        );

        // 3. recover_send finds the persisted token; conflicting amount on same request_id is rejected.
        let recovered = recover_send(&buyer_dir, "lease-purchase-1").unwrap();
        assert_eq!(recovered["status"], "found");
        assert_eq!(recovered["token"].as_str().unwrap(), token);
        let conflict = send_request(
            &buyer_dir,
            "lease-purchase-1",
            mint.url(),
            32,
            1,
            "storage-lease",
        )
        .await
        .unwrap();
        assert_eq!(conflict["status"], "rejected");

        // 4. Seller redeems via receive_reconcile; replay after crash returns already_received
        //    and lookup_received returns found with exact amount_sat.
        let recv1 = receive_reconcile(&seller_dir, mint.url(), &token, "storage-lease")
            .await
            .unwrap();
        assert_eq!(recv1["status"], "ok");
        assert_eq!(recv1["amount_sat"], 16);

        let recv_replay = receive_reconcile(&seller_dir, mint.url(), &token, "storage-lease")
            .await
            .unwrap();
        assert_eq!(recv_replay["status"], "already_received");
        assert_eq!(recv_replay["amount_sat"], 16);

        let lookup = lookup_received(&seller_dir, mint.url(), &token_hash_hex(&token)).unwrap();
        assert_eq!(lookup["status"], "found");
        assert_eq!(lookup["amount_sat"], 16);

        // 5. Retrieval spend uses separate purpose ("retrieval") and is distinguishable in purpose_summary.
        let retrieval_send = send_request(
            &buyer_dir,
            "retrieval-pay-1",
            mint.url(),
            4,
            1,
            "retrieval",
        )
        .await
        .unwrap();
        assert_eq!(retrieval_send["status"], "ok");
        let summary = purpose_summary(&buyer_dir).unwrap();
        assert_eq!(summary["sent"]["storage-lease"]["amount_sat"], 16);
        assert_eq!(summary["sent"]["retrieval"]["amount_sat"], 4);

        // 6. Transient error (unreachable mint URL) classifies as "unavailable", NOT "rejected".
        assert!(is_transient_mint_error(
            "Failed to receive Cashu payment token: error sending request for url (http://127.0.0.1:1/): connection refused"
        ));
        assert!(!is_transient_mint_error(
            "Failed to receive Cashu payment token: Token already spent"
        ));
    }
}
