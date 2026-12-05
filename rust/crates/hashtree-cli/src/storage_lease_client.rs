//! Durable buyer-side HTTP client for fixed-term prepaid storage leases.
//!
//! Keeps its own purchase WAL under `<data_dir>/storage-leases/purchases.wal`
//! (completely separate from `<data_dir>/paid-retrieval/`) and tags every Cashu
//! send with `purpose = "storage-lease"` and `request_id = "lease:<purchase_id>"`
//! so retrieval balances and lease debits are strictly distinguishable.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use base64::Engine;
use hashtree_buckets::{GrantStatus, PurchaseOutcome, StorageQuote};
use hashtree_core::sha256;
use hashtree_paid_retrieval::{DurableCashuClient, DurableSendError};
use nostr::{EventBuilder, Keys, Kind, Tag, TagKind, Timestamp};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::server::blossom::BLOSSOM_AUTH_KIND;
use crate::server::storage_leases::{
    PurchaseHttpRequest, QuoteHttpRequest, StorageTermsResponse,
};

const PURCHASE_WAL_HEADER: &str = "HTREE-LEASE-CLIENT-WAL-V1";
pub const STORAGE_LEASES_DIR: &str = "storage-leases";
const PURCHASE_WAL_FILE: &str = "purchases.wal";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalPurchaseStatus {
    PendingSend,
    TokenPrepared,
    Activated,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalPurchaseRecord {
    pub purchase_id: String,
    pub server_url: String,
    pub quote_id: String,
    pub plan_id: String,
    pub mint_url: String,
    pub price_sat: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renew_grant_id: Option<String>,
    pub status: LocalPurchaseStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default)]
    pub send_fee_sat: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_until: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GrantsResponse {
    grants: Vec<GrantStatus>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

fn wal_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STORAGE_LEASES_DIR).join(PURCHASE_WAL_FILE)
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

pub fn load_local_purchases(data_dir: &Path) -> Result<BTreeMap<String, LocalPurchaseRecord>> {
    let path = wal_path(data_dir);
    let mut out = BTreeMap::new();
    if !path.exists() {
        return Ok(out);
    }
    let file = File::open(&path).context("failed to open lease client WAL")?;
    let mut lines = BufReader::new(file).lines();
    let Some(first) = lines.next() else {
        return Ok(out);
    };
    if first?.trim() != PURCHASE_WAL_HEADER {
        bail!("corrupt storage-leases client WAL header");
    }
    for line_res in lines {
        let Ok(line) = line_res else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((checksum, payload)) = trimmed.split_once('\t') else {
            break;
        };
        if checksum != hex::encode(sha256(payload.as_bytes())) {
            break;
        }
        let Ok(rec) = serde_json::from_str::<LocalPurchaseRecord>(payload) else {
            break;
        };
        out.insert(rec.purchase_id.clone(), rec);
    }
    Ok(out)
}

fn persist_purchase(data_dir: &Path, rec: &LocalPurchaseRecord) -> Result<()> {
    let dir = data_dir.join(STORAGE_LEASES_DIR);
    fs::create_dir_all(&dir).context("failed to create storage-leases state dir")?;
    secure_permissions(&dir, true);
    let path = wal_path(data_dir);
    let needs_header = !path.exists() || fs::metadata(&path).map(|m| m.len()).unwrap_or(0) == 0;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .context("failed to open lease client WAL")?;
    secure_permissions(&path, false);
    if needs_header {
        writeln!(file, "{PURCHASE_WAL_HEADER}")?;
    }
    let payload = serde_json::to_string(rec)?;
    let checksum = hex::encode(sha256(payload.as_bytes()));
    writeln!(file, "{checksum}\t{payload}")?;
    file.sync_data().context("failed to sync lease client WAL")?;
    Ok(())
}

pub fn signed_lease_auth(keys: &Keys, action: &str) -> Result<String> {
    let expires = Timestamp::now().as_secs() + 300;
    let event = EventBuilder::new(Kind::Custom(BLOSSOM_AUTH_KIND), "")
        .tags([
            Tag::custom(TagKind::Custom("t".into()), [action]),
            Tag::custom(TagKind::Custom("expiration".into()), [expires.to_string()]),
        ])
        .sign_with_keys(keys)?;
    Ok(format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event)?)
    ))
}

pub struct StorageLeaseClient {
    http: reqwest::Client,
    data_dir: PathBuf,
}

impl StorageLeaseClient {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("build storage lease HTTP client"),
            data_dir: data_dir.into(),
        }
    }

    pub async fn fetch_terms(&self, server_url: &str) -> Result<StorageTermsResponse> {
        let base = normalize_url(server_url);
        let resp = self
            .http
            .get(format!("{base}/storage/terms"))
            .send()
            .await
            .context("failed to query /storage/terms")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("GET /storage/terms failed ({status}): {text}");
        }
        serde_json::from_str(&text).context("invalid /storage/terms JSON")
    }

    pub async fn request_quote(
        &self,
        server_url: &str,
        keys: &Keys,
        plan_id: &str,
        renew_grant_id: Option<String>,
    ) -> Result<StorageQuote> {
        let base = normalize_url(server_url);
        let auth = signed_lease_auth(keys, "lease-quote")?;
        let resp = self
            .http
            .post(format!("{base}/storage/quote"))
            .header("Authorization", auth)
            .json(&QuoteHttpRequest {
                plan_id: plan_id.to_string(),
                renew_grant_id,
            })
            .send()
            .await
            .context("failed to POST /storage/quote")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("POST /storage/quote failed ({status}): {text}");
        }
        serde_json::from_str(&text).context("invalid /storage/quote JSON")
    }

    /// Quote, durably prepare a purpose-tagged Cashu token, and settle a lease
    /// purchase with a single stable `purchase_id`.
    #[allow(clippy::too_many_arguments)]
    pub async fn buy_or_renew<C: DurableCashuClient>(
        &self,
        server_url: &str,
        keys: &Keys,
        cashu: &C,
        plan_id: &str,
        renew_grant_id: Option<String>,
        preferred_mint: Option<&str>,
        max_fee_sat: u64,
        explicit_purchase_id: Option<String>,
    ) -> Result<PurchaseOutcome> {
        let quote = self
            .request_quote(server_url, keys, plan_id, renew_grant_id.clone())
            .await?;
        let mint_url = select_mint(&quote.accepted_mints, preferred_mint)?;
        let purchase_id =
            explicit_purchase_id.unwrap_or_else(|| format!("lease-{}", Uuid::new_v4()));
        self.settle_quote_with_purchase_id(
            server_url,
            keys,
            cashu,
            plan_id,
            &quote,
            &mint_url,
            max_fee_sat,
            &purchase_id,
        )
        .await
    }

    /// Crash-safe settlement of an already-issued quote under a fixed `purchase_id`.
    /// Safe to call again after a crash or lost HTTP reply: reuses the exact
    /// persisted or wallet-recovered token (`one purchase_id -> one debit`).
    #[allow(clippy::too_many_arguments)]
    pub async fn settle_quote_with_purchase_id<C: DurableCashuClient>(
        &self,
        server_url: &str,
        keys: &Keys,
        cashu: &C,
        plan_id: &str,
        quote: &StorageQuote,
        mint_url: &str,
        max_fee_sat: u64,
        purchase_id: &str,
    ) -> Result<PurchaseOutcome> {
        let base = normalize_url(server_url);
        let wallet_req_id = format!("lease:{purchase_id}");
        let existing = load_local_purchases(&self.data_dir)?
            .remove(purchase_id);

        let mut record = match existing {
            Some(rec) => rec,
            None => {
                let rec = LocalPurchaseRecord {
                    purchase_id: purchase_id.to_string(),
                    server_url: base.clone(),
                    quote_id: quote.quote_id.clone(),
                    plan_id: plan_id.to_string(),
                    mint_url: mint_url.to_string(),
                    price_sat: quote.price_sat,
                    renew_grant_id: quote.renew_grant_id.clone(),
                    status: LocalPurchaseStatus::PendingSend,
                    token: None,
                    operation_id: None,
                    send_fee_sat: 0,
                    grant_id: None,
                    expires_at: None,
                    grace_until: None,
                    last_error: None,
                    updated_at: now_unix(),
                };
                persist_purchase(&self.data_dir, &rec)?;
                rec
            }
        };

        let token = match record.token.clone() {
            Some(tok) => tok,
            None => {
                let sent = match cashu.recover_send(&wallet_req_id).await {
                    Ok(Some(recovered)) => recovered,
                    Ok(None) => cashu
                        .send_request(
                            &wallet_req_id,
                            &record.mint_url,
                            record.price_sat,
                            max_fee_sat,
                            "storage-lease",
                        )
                        .await
                        .map_err(|err: DurableSendError| anyhow::anyhow!("{err}"))?,
                    Err(err) => bail!("failed to recover wallet send: {err}"),
                };
                record.status = LocalPurchaseStatus::TokenPrepared;
                record.token = Some(sent.token.clone());
                record.operation_id = Some(sent.operation_id);
                record.send_fee_sat = sent.send_fee_sat;
                record.updated_at = now_unix();
                persist_purchase(&self.data_dir, &record)?;
                sent.token
            }
        };

        self.submit_prepared_purchase(&base, keys, cashu, &mut record, &token)
            .await
    }

    /// Retry submitting a previously persisted purchase record by `purchase_id`.
    pub async fn retry_purchase<C: DurableCashuClient>(
        &self,
        keys: &Keys,
        cashu: &C,
        purchase_id: &str,
    ) -> Result<PurchaseOutcome> {
        let mut record = load_local_purchases(&self.data_dir)?
            .remove(purchase_id)
            .ok_or_else(|| anyhow::anyhow!("no local lease purchase found for {purchase_id}"))?;
        let wallet_req_id = format!("lease:{purchase_id}");
        let token = match record.token.clone() {
            Some(tok) => tok,
            None => {
                let recovered = cashu
                    .recover_send(&wallet_req_id)
                    .await
                    .map_err(|err| anyhow::anyhow!("{err}"))?
                    .ok_or_else(|| {
                        anyhow::anyhow!("no prepared token found in wallet for {purchase_id}")
                    })?;
                record.status = LocalPurchaseStatus::TokenPrepared;
                record.token = Some(recovered.token.clone());
                record.operation_id = Some(recovered.operation_id);
                record.send_fee_sat = recovered.send_fee_sat;
                record.updated_at = now_unix();
                persist_purchase(&self.data_dir, &record)?;
                recovered.token
            }
        };
        let base = record.server_url.clone();
        self.submit_prepared_purchase(&base, keys, cashu, &mut record, &token)
            .await
    }

    async fn submit_prepared_purchase<C: DurableCashuClient>(
        &self,
        base: &str,
        keys: &Keys,
        cashu: &C,
        record: &mut LocalPurchaseRecord,
        token: &str,
    ) -> Result<PurchaseOutcome> {
        let auth = signed_lease_auth(keys, "lease-purchase")?;
        let resp = self
            .http
            .post(format!("{base}/storage/purchase"))
            .header("Authorization", auth)
            .json(&PurchaseHttpRequest {
                purchase_id: record.purchase_id.clone(),
                quote_id: record.quote_id.clone(),
                mint_url: record.mint_url.clone(),
                token: token.to_string(),
            })
            .send()
            .await
            .context("failed to POST /storage/purchase")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();

        if status.is_success() {
            let receipt: PurchaseOutcome =
                serde_json::from_str(&text).context("invalid /storage/purchase JSON")?;
            record.status = LocalPurchaseStatus::Activated;
            record.grant_id = Some(receipt.grant.grant_id.clone());
            record.expires_at = receipt.grant.expires_at;
            record.grace_until = receipt.grant.effective_grace_until();
            record.last_error = None;
            record.updated_at = now_unix();
            persist_purchase(&self.data_dir, record)?;
            return Ok(receipt);
        }

        // Transient 5xx keeps the prepared token intact for safe idempotent retry.
        if status.is_server_error() && status != reqwest::StatusCode::INSUFFICIENT_STORAGE {
            record.last_error = Some(format!("{status}: {text}"));
            record.updated_at = now_unix();
            persist_purchase(&self.data_dir, record)?;
            bail!("POST /storage/purchase temporarily failed ({status}); safe to retry: {text}");
        }

        // Permanent pre-redemption refusal (e.g., 400/402/410/507): attempt reclaim of
        // the unredeemed token back to the buyer's Cashu wallet.
        if let Some(op_id) = record.operation_id.as_deref() {
            let _ = cashu.revoke_payment(&record.mint_url, op_id).await;
        }
        record.status = LocalPurchaseStatus::Failed;
        record.last_error = Some(format!("{status}: {text}"));
        record.updated_at = now_unix();
        persist_purchase(&self.data_dir, record)?;
        bail!("POST /storage/purchase rejected ({status}): {text}")
    }

    pub async fn fetch_grants(&self, server_url: &str, keys: &Keys) -> Result<Vec<GrantStatus>> {
        let base = normalize_url(server_url);
        let auth = signed_lease_auth(keys, "lease-status")?;
        let resp = self
            .http
            .get(format!("{base}/storage/grants"))
            .header("Authorization", auth)
            .send()
            .await
            .context("failed to GET /storage/grants")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("GET /storage/grants failed ({status}): {text}");
        }
        let parsed: GrantsResponse =
            serde_json::from_str(&text).context("invalid /storage/grants JSON")?;
        Ok(parsed.grants)
    }
}

fn select_mint(accepted: &[String], preferred: Option<&str>) -> Result<String> {
    if let Some(pref) = preferred {
        let norm_pref = normalize_url(pref);
        if let Some(found) = accepted.iter().find(|m| normalize_url(m) == norm_pref) {
            return Ok(found.clone());
        }
        bail!("preferred mint {pref} is not accepted by storage provider");
    }
    accepted
        .first()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("storage provider advertises no accepted mints"))
}
