use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use async_trait::async_trait;
pub use cashu_service::{
    base_helper_args, helper_binary_name, helper_binary_path, run_helper_status, CashuHelperClient,
    CashuMintBalance, CashuPaymentClient, CashuReceivedPayment, CashuSentPayment, CARGO_HELPER_ENV,
    CASHU_HELPER_ENV,
};
use hashtree_buckets::{LeasePaymentReceiver, LeaseReceiveError};
use hashtree_core::sha256;
use hashtree_paid_retrieval::{
    validate_cashu_token_mint, DurableCashuClient, DurableSendError, ReceiveError,
};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command as TokioCommand;

/// Subprocess client for the durable request-keyed and receive-reconciling
/// commands exposed by `htree-cashu internal ...`.
#[derive(Debug, Clone)]
pub struct DurableCashuHelperClient {
    helper_path: PathBuf,
    data_dir: PathBuf,
}

impl DurableCashuHelperClient {
    pub fn discover(data_dir: impl Into<PathBuf>) -> Result<Self> {
        let data_dir = data_dir.into();
        let inner = CashuHelperClient::discover(&data_dir)?;
        Ok(Self {
            helper_path: inner.helper_path().to_path_buf(),
            data_dir,
        })
    }

    pub fn new(helper_path: impl Into<PathBuf>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            helper_path: helper_path.into(),
            data_dir: data_dir.into(),
        }
    }

    pub fn helper_path(&self) -> &Path {
        &self.helper_path
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub async fn purpose_summary(&self) -> Result<Value> {
        self.run_json(
            &[
                OsString::from("internal"),
                OsString::from("purpose-summary"),
            ],
            None,
        )
        .await
    }

    async fn run_json(&self, extra_args: &[OsString], stdin: Option<&str>) -> Result<Value> {
        let mut cmd = TokioCommand::new(&self.helper_path);
        cmd.args(base_helper_args(&self.data_dir));
        cmd.args(extra_args);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        if stdin.is_some() {
            cmd.stdin(std::process::Stdio::piped());
        }

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "Failed to launch Cashu helper at {}",
                self.helper_path.display()
            )
        })?;

        if let Some(input) = stdin {
            let mut child_stdin = child
                .stdin
                .take()
                .context("Cashu helper stdin unavailable")?;
            child_stdin
                .write_all(input.as_bytes())
                .await
                .context("Failed writing Cashu helper stdin")?;
            child_stdin
                .shutdown()
                .await
                .context("Failed to close Cashu helper stdin")?;
        }

        let output = child
            .wait_with_output()
            .await
            .context("Failed waiting for Cashu helper")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "Cashu helper exited with {}: {}",
                output.status,
                stderr.trim()
            );
        }
        serde_json::from_slice(&output.stdout).context("Invalid JSON from Cashu helper")
    }
}

fn parse_sent_payment(value: &Value) -> Result<CashuSentPayment, DurableSendError> {
    let mint_url = value["mint_url"]
        .as_str()
        .ok_or_else(|| DurableSendError::Unavailable("missing mint_url in helper reply".into()))?
        .to_string();
    let unit = value["unit"].as_str().unwrap_or("sat").to_string();
    let amount_sat = value["amount_sat"].as_u64().ok_or_else(|| {
        DurableSendError::Unavailable("missing amount_sat in helper reply".into())
    })?;
    let send_fee_sat = value["send_fee_sat"].as_u64().unwrap_or(0);
    let operation_id = value["operation_id"]
        .as_str()
        .ok_or_else(|| {
            DurableSendError::Unavailable("missing operation_id in helper reply".into())
        })?
        .to_string();
    let token = value["token"]
        .as_str()
        .ok_or_else(|| DurableSendError::Unavailable("missing token in helper reply".into()))?
        .to_string();
    Ok(CashuSentPayment {
        mint_url,
        unit,
        amount_sat,
        send_fee_sat,
        operation_id,
        token,
    })
}

#[async_trait]
impl DurableCashuClient for DurableCashuHelperClient {
    async fn send_request(
        &self,
        request_id: &str,
        mint_url: &str,
        amount_sat: u64,
        max_fee_sat: u64,
        purpose: &str,
    ) -> Result<CashuSentPayment, DurableSendError> {
        let args = vec![
            OsString::from("internal"),
            OsString::from("send-request"),
            OsString::from("--request-id"),
            OsString::from(request_id),
            OsString::from("--mint"),
            OsString::from(mint_url),
            OsString::from("--amount-sat"),
            OsString::from(amount_sat.to_string()),
            OsString::from("--max-fee-sat"),
            OsString::from(max_fee_sat.to_string()),
            OsString::from("--purpose"),
            OsString::from(purpose),
        ];
        let reply = self
            .run_json(&args, None)
            .await
            .map_err(|err| DurableSendError::Unavailable(err.to_string()))?;
        match reply["status"].as_str().unwrap_or("") {
            "ok" => parse_sent_payment(&reply),
            "insufficient_funds" => Err(DurableSendError::InsufficientFunds),
            "fee_exceeded" => Err(DurableSendError::FeeExceeded {
                send_fee_sat: reply["send_fee_sat"].as_u64().unwrap_or(u64::MAX),
                max_fee_sat: reply["max_fee_sat"].as_u64().unwrap_or(max_fee_sat),
            }),
            "unavailable" => Err(DurableSendError::Unavailable(
                reply["error"]
                    .as_str()
                    .unwrap_or("cashu helper unavailable")
                    .to_string(),
            )),
            _ => Err(DurableSendError::Rejected(
                reply["error"]
                    .as_str()
                    .unwrap_or("cashu send rejected")
                    .to_string(),
            )),
        }
    }

    async fn recover_send(
        &self,
        request_id: &str,
    ) -> Result<Option<CashuSentPayment>, DurableSendError> {
        let args = vec![
            OsString::from("internal"),
            OsString::from("recover-send"),
            OsString::from("--request-id"),
            OsString::from(request_id),
        ];
        let reply = self
            .run_json(&args, None)
            .await
            .map_err(|err| DurableSendError::Unavailable(err.to_string()))?;
        match reply["status"].as_str().unwrap_or("") {
            "found" => Ok(Some(parse_sent_payment(&reply)?)),
            "not_found" => Ok(None),
            other => Err(DurableSendError::Unavailable(format!(
                "unexpected recover-send status: {other}"
            ))),
        }
    }

    async fn revoke_payment(&self, mint_url: &str, operation_id: &str) -> Result<(), String> {
        let args = vec![
            OsString::from("internal"),
            OsString::from("revoke"),
            OsString::from("--mint"),
            OsString::from(mint_url),
            OsString::from("--operation-id"),
            OsString::from(operation_id),
        ];
        self.run_json(&args, None)
            .await
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    async fn mint_balance(&self, mint_url: &str) -> Result<CashuMintBalance, String> {
        let args = vec![
            OsString::from("internal"),
            OsString::from("balance"),
            OsString::from("--mint"),
            OsString::from(mint_url),
        ];
        let reply = self
            .run_json(&args, None)
            .await
            .map_err(|err| err.to_string())?;
        serde_json::from_value(reply).map_err(|err| err.to_string())
    }

    async fn receive_reconcile(
        &self,
        mint_url: &str,
        token: &str,
        purpose: &str,
    ) -> Result<CashuReceivedPayment, ReceiveError> {
        let args = vec![
            OsString::from("internal"),
            OsString::from("receive-reconcile"),
            OsString::from("--mint"),
            OsString::from(mint_url),
            OsString::from("--token-stdin"),
            OsString::from("--purpose"),
            OsString::from(purpose),
        ];
        let reply = self
            .run_json(&args, Some(token))
            .await
            .map_err(|err| ReceiveError::Unavailable(err.to_string()))?;
        match reply["status"].as_str().unwrap_or("") {
            "ok" | "already_received" => {
                let mint_url = reply["mint_url"]
                    .as_str()
                    .ok_or_else(|| ReceiveError::Unavailable("missing mint_url".into()))?
                    .to_string();
                let unit = reply["unit"].as_str().unwrap_or("sat").to_string();
                let amount_sat = reply["amount_sat"]
                    .as_u64()
                    .ok_or_else(|| ReceiveError::Unavailable("missing amount_sat".into()))?;
                Ok(CashuReceivedPayment {
                    mint_url,
                    unit,
                    amount_sat,
                })
            }
            "unavailable" => Err(ReceiveError::Unavailable(
                reply["error"]
                    .as_str()
                    .unwrap_or("mint temporarily unavailable")
                    .to_string(),
            )),
            _ => Err(ReceiveError::Rejected(
                reply["error"]
                    .as_str()
                    .unwrap_or("payment token was rejected")
                    .to_string(),
            )),
        }
    }

    async fn lookup_received(
        &self,
        mint_url: &str,
        token_hash_hex: &str,
    ) -> Result<Option<u64>, ReceiveError> {
        let args = vec![
            OsString::from("internal"),
            OsString::from("lookup-received"),
            OsString::from("--mint"),
            OsString::from(mint_url),
            OsString::from("--token-hash"),
            OsString::from(token_hash_hex),
        ];
        let reply = self
            .run_json(&args, None)
            .await
            .map_err(|err| ReceiveError::Unavailable(err.to_string()))?;
        match reply["status"].as_str().unwrap_or("") {
            "found" => Ok(Some(reply["amount_sat"].as_u64().ok_or_else(|| {
                ReceiveError::Unavailable("missing amount_sat".into())
            })?)),
            "not_found" => Ok(None),
            other => Err(ReceiveError::Unavailable(format!(
                "unexpected lookup-received status: {other}"
            ))),
        }
    }
}

/// Storage-lease payment receiver backed by `DurableCashuClient` with explicit
/// `storage-lease` purpose separation from paid retrieval.
pub struct CashuLeaseReceiver<C = DurableCashuHelperClient> {
    client: C,
}

impl<C> CashuLeaseReceiver<C> {
    pub fn new(client: C) -> Self {
        Self { client }
    }
}

#[async_trait]
impl<C: DurableCashuClient> LeasePaymentReceiver for CashuLeaseReceiver<C> {
    async fn receive(&self, mint_url: &str, token: &str) -> Result<u64, LeaseReceiveError> {
        validate_cashu_token_mint(token, mint_url).map_err(|err| match err {
            ReceiveError::Rejected(msg) => LeaseReceiveError::Rejected(msg),
            ReceiveError::Unavailable(msg) => LeaseReceiveError::Unavailable(msg),
        })?;
        let received = self
            .client
            .receive_reconcile(mint_url, token, "storage-lease")
            .await
            .map_err(|err| match err {
                ReceiveError::Rejected(msg) => LeaseReceiveError::Rejected(msg),
                ReceiveError::Unavailable(msg) => LeaseReceiveError::Unavailable(msg),
            })?;
        if received.unit != "sat"
            || received.mint_url.trim().trim_end_matches('/')
                != mint_url.trim().trim_end_matches('/')
        {
            return Err(LeaseReceiveError::Rejected(
                "token belongs to another mint or unit".into(),
            ));
        }
        Ok(received.amount_sat)
    }

    async fn already_received(
        &self,
        mint_url: &str,
        token: &str,
    ) -> Result<Option<u64>, LeaseReceiveError> {
        validate_cashu_token_mint(token, mint_url).map_err(|err| match err {
            ReceiveError::Rejected(msg) => LeaseReceiveError::Rejected(msg),
            ReceiveError::Unavailable(msg) => LeaseReceiveError::Unavailable(msg),
        })?;
        let token_hash = hex::encode(sha256(token.trim().as_bytes()));
        self.client
            .lookup_received(mint_url, &token_hash)
            .await
            .map_err(|err| match err {
                ReceiveError::Rejected(msg) => LeaseReceiveError::Rejected(msg),
                ReceiveError::Unavailable(msg) => LeaseReceiveError::Unavailable(msg),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_env_lock;
    use serde_json::json;
    use std::env;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    #[test]
    fn test_helper_binary_path_prefers_env_override() {
        let _guard = test_env_lock().blocking_lock();
        let temp_dir = tempfile::tempdir().unwrap();
        let override_path = temp_dir.path().join("custom-helper");
        std::fs::write(&override_path, b"").unwrap();

        env::set_var(CASHU_HELPER_ENV, &override_path);
        env::remove_var(CARGO_HELPER_ENV);

        let resolved = helper_binary_path(Path::new("/tmp/htree")).unwrap();
        assert_eq!(resolved, override_path);

        env::remove_var(CASHU_HELPER_ENV);
    }

    #[test]
    fn test_helper_binary_path_falls_back_to_sibling_binary() {
        let _guard = test_env_lock().blocking_lock();
        env::remove_var(CASHU_HELPER_ENV);
        env::remove_var(CARGO_HELPER_ENV);

        let temp_dir = tempfile::tempdir().unwrap();
        let current_exe = temp_dir.path().join("htree");
        std::fs::write(&current_exe, b"").unwrap();
        let sibling = temp_dir.path().join(helper_binary_name());
        std::fs::write(&sibling, b"").unwrap();

        let resolved = helper_binary_path(&current_exe).unwrap();
        assert_eq!(resolved, sibling);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_cashu_helper_client_send_and_receive_json() {
        let _guard = test_env_lock().lock().await;
        env::remove_var(CARGO_HELPER_ENV);

        let temp_dir = tempfile::tempdir().unwrap();
        let helper_path = temp_dir.path().join("htree-cashu-stub");
        let script = format!(
            "#!/bin/sh\nif [ \"$3\" = \"internal\" ] && [ \"$4\" = \"send\" ]; then\n  printf '%s' '{}'\nelif [ \"$3\" = \"internal\" ] && [ \"$4\" = \"receive\" ]; then\n  cat >/dev/null\n  printf '%s' '{}'\nelse\n  printf '%s' '{}'\nfi\n",
            json!({
                "mint_url": "https://mint.example",
                "unit": "sat",
                "amount_sat": 3,
                "send_fee_sat": 1,
                "operation_id": "op-123",
                "token": "cashuBtoken"
            }),
            json!({
                "mint_url": "https://mint.example",
                "unit": "sat",
                "amount_sat": 3
            }),
            json!({"ok": true}),
        );
        std::fs::write(&helper_path, script).unwrap();
        let mut perms = std::fs::metadata(&helper_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&helper_path, perms).unwrap();

        env::set_var(CASHU_HELPER_ENV, &helper_path);
        let client = CashuHelperClient::discover(temp_dir.path()).unwrap();

        let sent = client
            .send_payment("https://mint.example", 3)
            .await
            .unwrap();
        assert_eq!(sent.amount_sat, 3);
        assert_eq!(sent.send_fee_sat, 1);
        assert_eq!(sent.operation_id, "op-123");

        let received = client.receive_payment("cashuBtoken").await.unwrap();
        assert_eq!(received.amount_sat, 3);
        assert_eq!(received.mint_url, "https://mint.example");

        client
            .revoke_payment("https://mint.example", "op-123")
            .await
            .unwrap();

        env::remove_var(CASHU_HELPER_ENV);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_cashu_helper_client_queries_mint_balance_json() {
        let _guard = test_env_lock().lock().await;
        env::remove_var(CARGO_HELPER_ENV);

        let temp_dir = tempfile::tempdir().unwrap();
        let helper_path = temp_dir.path().join("htree-cashu-stub");
        let script = format!(
            "#!/bin/sh\nif [ \"$3\" = \"internal\" ] && [ \"$4\" = \"balance\" ]; then\n  printf '%s' '{}'\nelse\n  printf '%s' '{}'\nfi\n",
            json!({
                "mint_url": "https://mint.example",
                "unit": "sat",
                "balance_sat": 21
            }),
            json!({"ok": true}),
        );
        std::fs::write(&helper_path, script).unwrap();
        let mut perms = std::fs::metadata(&helper_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&helper_path, perms).unwrap();

        env::set_var(CASHU_HELPER_ENV, &helper_path);
        let client = CashuHelperClient::discover(temp_dir.path()).unwrap();
        let balance = client.mint_balance("https://mint.example").await.unwrap();
        assert_eq!(balance.mint_url, "https://mint.example");
        assert_eq!(balance.unit, "sat");
        assert_eq!(balance.balance_sat, 21);

        env::remove_var(CASHU_HELPER_ENV);
    }
}
